{
  description = "sparql-query-tile: standalone cdylib tile for SPARQL query operations";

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
          pname = "sparql-query-tile";
          version = "0.1.0";

          src = pkgs.lib.cleanSource ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          installPhase = ''
            mkdir -p $out/lib
            find target -name "lib${pname}.so" -exec cp {} $out/lib/lib${pname}.so \;
            ls -la $out/lib/
          '';

          buildInputs = with pkgs; [ ];

          nativeBuildInputs = with pkgs; [ ];

          doCheck = false;
        };
      }
    );
}