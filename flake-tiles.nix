{
  description = "Tiles flake: one source → pipelight → chroot nix → nora → cloudflare ipfs wasm nora site → demo site → tile server → zos plugin";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-25.09";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        lib = pkgs.lib;

        # tiles: one canonical lib dir with all .so files
        tiles = import ./tiles.nix { inherit pkgs; };

        # pastebin-tiles: canonical lib dir + env.sh
        pastebinTiles = import ./pastebin-tiles.nix { inherit pkgs; };

        # nora static site (client-side WASM packages)
        noraSite = import ./nora-site.nix { inherit pkgs; };

        # door-wasm compiled to wasm32
        lld = /nix/store/1g02802lpaj3xi1ndr8krmn309cwrzin-lld-23.1.7/bin/lld;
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

        main = 'zos selfhost zkperf iso';

        systemPackages = [ tiles.tiles-all tiles.tiles-chroots pastebinTiles noraSite doorWasm ];

        apps = {
          iso = {
            type = "app";
            program = "zos selfhost zkperf iso";
          };
          publish = {
            type = "app";
            program = "bash ${./scripts/publish-tiles.sh} all";
          };
          serve = {
            type = "app";
            program = "cd ${noraSite}/share/zos-nora-site && exec ${pkgs.python3}/bin/python3 -m http.server 8787";
          };
        };

        devShells.default = pkgs.mkShell {
          packages = [ pkgs.cargo pkgs.rustc lld pkgs.nodejs pkgs.git pkgs.nixpkgs-fmt ];
        };
      in
      {
        packages = {
          tiles-all = tiles.tiles-all;
          tiles-chroots = tiles.tiles-chroots;
          pastebin-tiles = pastebinTiles;
          door-wasm = doorWasm;
          default = pastebinTiles;
        };

        outputs = self;
      };