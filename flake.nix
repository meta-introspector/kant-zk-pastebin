{
  description = "ZOS tiles: one source → pipelight → chroot NixOS nix → nora → cloudflare ipfs wasm nora site → demo site → tile server → zos plugin";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.09";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        lib = pkgs.lib;

        # ---- tiles: every tile as a nix package, one canonical lib dir ----
        tiles = import ./tiles.nix { inherit pkgs; };

        # ---- nora static site: packages running client-side as WASM ----
        node = pkgs.nodejs;
        noraSite = pkgs.stdenv.mkDerivation {
          pname = "zos-nora-static-site";
          version = "1.0.0";
          src = ./nora-site;
          nativeBuildInputs = [ node ];
          buildPhase = ''
            export HOME=$TMPDIR
            ${node}/bin/node scripts/build-site.js
          '';
          installPhase = ''
            mkdir -p $out/share/zos-nora-site
            cp -r dist/. $out/share/zos-nora-site/
          '';
        };

        # ---- door-wasm compiled to wasm32-unknown-unknown ----
        lld = pkgs.llvmPackages_19.lld;
        doorWasm = pkgs.stdenv.mkDerivation {
          pname = "door-wasm-wasm32";
          version = "0.1.0";
          src = ./tiles/door-wasm;
          nativeBuildInputs = [ pkgs.cargo pkgs.rustc lld ];
          buildPhase = ''
            export CARGO_HOME=$TMPDIR/cargo-home
            mkdir -p .cargo
            cat > .cargo/config.toml <<EOF
            [target.wasm32-unknown-unknown]
            linker = "${lld}/bin/lld"
            EOF
            cargo build --target wasm32-unknown-unknown --release --offline
          '';
          installPhase = ''
            mkdir -p $out/lib
            cp target/wasm32-unknown-unknown/release/door_wasm.wasm $out/lib/
          '';
        };

        # ---- pastebin-tiles: all tile .so in one env.sh'd package (ISO layer) ----
        pastebinTiles = pkgs.runCommand "pastebin-tiles" { } ''
          mkdir -p $out/share/pastebin-tiles/lib $out/bin
          cp -r ${tiles.tiles-all}/lib/. $out/share/pastebin-tiles/lib/
          cat > $out/share/pastebin-tiles/env.sh <<EOF
          export TILES_DIR="${tiles.tiles-all}/lib"
          export TILE_CHROOTS="${tiles.environment.TILE_CHROOTS}"
          EOF
          cat > $out/bin/pastebin-tiles-env <<EOF
          #!/usr/bin/env bash
          source ${"\${out}"}/share/pastebin-tiles/env.sh
          EOF
          chmod +x $out/bin/pastebin-tiles-env
        '';
      in
      {
        packages = {
          # one tile .so per tile, all in one canonical lib dir
          tiles-all = tiles.tiles-all;
          # per-tile chroots
          tiles-chroots = tiles.tiles-chroots;
          # all tiles + env.sh, the ISO layer
          pastebin-tiles = pastebinTiles;
          # nora static site (client-side WASM packages over IPFS/Cloudflare)
          nora-site = noraSite;
          # door-wasm as a wasm32 module
          door-wasm = doorWasm;
          default = pastebinTiles;
        };

        apps = {
          # zos plugins iso — rebuild the ZOS ISO with the tile layer
          iso = {
            type = "app";
            program = toString (pkgs.writeShellScript "zos-plugins-iso" ''
              exec zos plugins iso --store /mnt/data3/nixroot/nix
            '');
          };
          # build + publish everything: git → nora → cloudflare → nix store
          publish = {
            type = "app";
            program = toString (pkgs.writeShellScript "zos-tiles-publish" ''
              set -e
              ${pkgs.git}/bin/git push origin HEAD
              bash ${./scripts/publish-tiles.sh} all
            '');
          };
          # serve the nora static site locally for testing
          serve = {
            type = "app";
            program = toString (pkgs.writeShellScript "zos-nora-serve" ''
              cd ${noraSite}/share/zos-nora-site
              exec ${pkgs.python3}/bin/python3 -m http.server 8787
            '');
          };
        };

        devShells.default = pkgs.mkShell {
          packages = [ pkgs.cargo pkgs.rustc lld pkgs.nodejs pkgs.git pkgs.nixpkgs-fmt ];
        };
      });
}
