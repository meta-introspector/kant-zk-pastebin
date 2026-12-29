{
  description = "obscura-door: standalone cdylib door renderer, with door-core vendored";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage rec {
          pname = "obscura-door";
          version = "0.1.0";

          src = pkgs.runCommand "${pname}-src" { } ''
            cp -r ./. "$out"
            chmod -R u+w "$out"
            mkdir -p "$out/door-core"
            cp -r ${../door-core}/. "$out/door-core/"
            substituteInPlace "$out/Cargo.toml" --replace 'path = "../door-core"' 'path = "./door-core"'
          '';

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          installPhase = ''
            mkdir -p $out/lib
            find target -name "lib*.so" -exec cp {} $out/lib/ \;
            ls -la $out/lib/
          '';

          buildInputs = with pkgs; [ ];

          nativeBuildInputs = with pkgs; [ ];

          doCheck = false;
        };
      }
    );
}