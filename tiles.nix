# tiles.nix — tiles as nix packages, one canonical lib dir, chroots per tile.
#
# Each tile is a cdylib crate producing <crate-name>.so under $out/lib/.
# A pastebin scans TILES_DIR for exactly one .so per tile name,
# groups by crate name (strip "lib"), and registers each as a PluginSlot.
#
# One canonical directory: point TILES_DIR at it; duplicate .so trees
# (cargo-target-*, /mnt/data1/kant/pastebin/tiles/*.so) stop being load-bearing.
#
# tile-chroots.<name> wraps a tile in a minimal rootfs (glibc + bash + ld-linux + tile .so)
# so the namespace executor chroots here and dlopen's the lib_path given in TILE_CHROOTS.
# Chroot = directory tree, not tarball.
#
# Usage (standalone):
#   nix build -f tiles.nix tiles-all          # every tile .so in one lib/
#   nix build -f tiles.nix tiles-chroots      # every tile chroot
#
# Wire the server (pastebin-system.nix):
#   TILES_DIR = "${tiles-all}/lib"
#   TILE_CHROOTS = lib.concatStringsSep "," (lib.mapAttrsToList
#     (name: ch: "${name}:${ch}:/lib/lib${name}.so") tiles-chroots;

{ pkgs ? import <nixpkgs> { } }:
let
  lib = pkgs.lib;
in
rec {
  # ---------------------------------------------------------------------------
  # buildTile: plain cdylib crate -> $out/lib/lib<crate>.so
  # ---------------------------------------------------------------------------
  buildTile = crateName: srcPath: pkgs.rustPlatform.buildRustPackage {
    pname = crateName;
    version = "0.1.0";
    src = srcPath;
    cargoLock.lockFile = srcPath + "/Cargo.lock";
    doCheck = false;
    installPhase = ''
      runHook preInstall
      mkdir -p "$out/lib"
      # cargoBuildHook passes --target x86_64-unknown-linux-gnu, so artifacts
      # land in target/<triple>/release/, not target/release/. Find the .so
      # wherever cargo put it instead of guessing one layout.
      so=$(find target -name 'lib${lib.replaceStrings ["-"] ["_"] crateName}.so' -print -quit)
      test -n "$so" || { echo "no cdylib output for ${crateName}" >&2; find target -name '*.so' >&2; exit 1; }
      cp "$so" "$out/lib/lib${crateName}.so"
      runHook postInstall
    '';
    meta = with lib; {
      description = "kant pastebin tile ${crateName}";
      license = licenses.mit;
    };
  };

  # A tile whose Cargo.toml declares `path = "../door-core"`: build from a
  # combined tree carrying door-core inside the crate root, patching the path
  # dep to "./door-core" so cargo resolves without leaving src.
  buildDoorTile = crateName: libStem: srcPath:
    pkgs.rustPlatform.buildRustPackage {
      pname = crateName;
      version = "0.1.0";
      src = pkgs.runCommand "${crateName}-src" { } ''
        cp -r ${srcPath} "$out"
        chmod -R u+w "$out"
        mkdir -p "$out/door-core"
        cp -r ${./tiles/door-core}/. "$out/door-core/"
        substituteInPlace "$out/Cargo.toml" --replace 'path = "../door-core"' 'path = "./door-core"'
      '';
      cargoLock.lockFile = srcPath + "/Cargo.lock";
      doCheck = false;
      installPhase = ''
        runHook preInstall
        mkdir -p "$out/lib"
        so=$(find target -name 'lib${libStem}.so' -print -quit)
        test -n "$so" || { echo "no cdylib output for ${crateName}" >&2; find target -name '*.so' >&2; exit 1; }
        cp "$so" "$out/lib/lib${crateName}.so"
        runHook postInstall
      '';
      meta = with lib; {
        description = "kant pastebin tile ${crateName}";
        license = licenses.mit;
      };
    };

  # ---------------------------------------------------------------------------
  # chroot rootfs for one tile: glibc, ld-linux, and the tile .so.
  # Executor chroots here and dlopen's the lib_path named in TILE_CHROOTS.
  # ---------------------------------------------------------------------------
  tileChroot = tileName: tilePkg:
    pkgs.runCommand "chroot-${tileName}" { } ''
      mkdir -p "$out"/{lib,etc,tmp,proc,sys,dev,var}
      cp -L ${pkgs.stdenv.cc.cc.lib}/lib/ld-*.so "$out/lib/" 2>/dev/null || true
      cp -rL ${pkgs.glibc}/lib/. "$out/lib/"
      rm -f "$out/lib/ld"*.so.* 2>/dev/null || true
      cp -L ${pkgs.stdenv.cc.cc.lib}/lib/ld-linux-x86-64.so.2 "$out/lib/" 2>/dev/null || true
      mkdir -p "$out/lib"
      cp ${tilePkg}/lib/lib${tileName}.so "$out/lib/lib${tileName}.so"
      echo "chroot-${tileName}" > "$out/etc/hostname"
      echo "tile chroot ${tileName}" > "$out/etc/os-release"
    '';

  tiles = {
    approval-graph-tile = buildTile "approval-graph-tile" ./tiles/approval-graph-tile;
    da51-orbifold-tile    = buildTile "da51-orbifold-tile" ./tiles/da51-orbifold-tile;
    ipld-query-tile       = buildTile "ipld-query-tile" ./tiles/ipld-query-tile;
    org-tile              = buildTile "org-tile" ./tiles/org-tile;
    sparql-query-tile     = buildTile "sparql-query-tile" ./tiles/sparql-query-tile;
    vaicu-task-tile       = buildTile "vaicu-task-tile" ./tiles/vaicu-task-tile;
    door-wasm             = buildDoorTile "door-wasm" "door_wasm" ./tiles/door-wasm;
    obscura-door          = buildDoorTile "obscura-door" "obscura_door" ./tiles/obscura-door;
    tiles-control        = buildTile "tiles-control" ./tiles/tiles-control;
  };

  tiles-all = pkgs.runCommand "kant-pastebin-tiles" {
    paths = lib.attrValues tiles;
  } ''
    mkdir -p "$out/lib"
    for p in $paths; do
      install -m 0644 "$p"/lib/*.so "$out/lib/"
    done
  '';

  tiles-chroots = lib.mapAttrs (name: pkg: tileChroot name pkg) tiles;

  # Systemd env wiring (pastebin-system.nix):
  environment = {
    BIND_ADDR = "127.0.0.1:8090";
    UUCP_SPOOL = "/mnt/data1/spool/uucp/pastebin";
    BASE_PATH = "/pastebin";
    BASE_URL = "https://solana.solfunmeme.com";
    NFT_DIR = "/mnt/data1/time-2026/03-march/13/nft_enriched";
    RUST_LOG = "info"; TILES_DIR = "${tiles-all}/lib";
    TILE_CHROOTS = lib.concatStringsSep "," (lib.mapAttrsToList (name: ch: "${name}:${ch}:/lib/lib${name}.so") tiles-chroots);
  };
}