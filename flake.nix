{
  description = "Kant Pastebin - UUCP + zkTLS";

  # Every input is something a GitHub runner can fetch. This used to be a set
  # of `file:///mnt/data1/...` URLs, which resolve on exactly one machine and
  # nowhere else — that, plus the `?ref=omain` typo, is why the Nix Build check
  # has been red on this repository since the Oct 1 merges. docs/FLAKE_INPUTS.md
  # has the before/after table, the nora registry, and how to bump an input.
  #
  # Every input is pinned by rev rather than tracking a branch. A branch name
  # here means any upstream commit silently changes what this builds, which is
  # how `?ref=omain` went unnoticed for weeks; and `system-manager` in
  # particular carries a vendored `vendor/` directory that is what makes the
  # build work without crates.io (see ~/gitplan.org), so drifting off the
  # pinned commit is a regression, not an upgrade.
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/0954f7ee2f6bb3dc7d4e3d0d8bcb8fd4bde4cfc5";
    flake-utils.url = "github:numtide/flake-utils/11707dc2f618dd54ca8739b309ec4fc024de578b";
    # ipetkov's crane: this depends on unreleased work (cargoTomlConservative,
    # #1062) that is on no release branch.
    crane.url = "github:ipetkov/crane/8833b7dc3c7426ce1110ed6fed31b6f63d74f2dc";
    # 3dd7dbe is the commit that vendored system-manager's 107 crate deps.
    system-manager.url = "github:numtide/system-manager/3dd7dbe51bb2232b7b51295a022c627c99fe14fc";
  };

  outputs = { self, nixpkgs, flake-utils, system-manager, crane }:
    (flake-utils.lib.eachDefaultSystem (system:
      let
        lib = nixpkgs.lib;
        pkgs = import nixpkgs { inherit system; };

        craneLibOrig = crane.mkLib pkgs;
        # Crates come from nora, the local registry, over HTTPS. The `dl`
        # template has to be given explicitly: the index advertises
        # `.../api/v1/crates` with cargo's default `{crate}/{version}/...`
        # suffix appended, and that path 404s. The real layout ends in
        # `/download`, and a tarball fetched from it hashes to the `cksum` the
        # index publishes — so cargo can verify it and no fabricated
        # `.cargo-checksum.json` is needed.
        # Cargo.lock is committed with some crates sourced from the nora
        # registry at http://127.0.0.1:4000 — that is what `cargo` wrote on the
        # machine that produced the lock. crane has to be told how to fetch a
        # crate from a source it finds in the lock, or `vendorCargoDeps` aborts
        # with "not sure how to download crates from sparse+http://127.0.0.1:…"
        # before any build starts (that is the Nix Build check being red). The
        # index stays whatever the lock names; the download goes to nora over
        # HTTPS, which serves the same tarballs, so this resolves on any host
        # with a network and not only on the one running nora locally.
        craneLib = craneLibOrig.appendCrateRegistries [
          (craneLibOrig.registryFromDownloadUrl {
            indexUrl = "https://solana.solfunmeme.com/nora/cargo/index/";
            dl = "https://solana.solfunmeme.com/nora/cargo/api/v1/crates/{crate}/{version}/download";
            registryPrefix = "sparse+";
          })
          (craneLibOrig.registryFromDownloadUrl {
            indexUrl = "http://127.0.0.1:4000/cargo/index/";
            dl = "https://solana.solfunmeme.com/nora/cargo/api/v1/crates/{crate}/{version}/download";
            registryPrefix = "sparse+";
          })
        ];
        src = self;

        # No overrideVendorCargoPackage: it used to untar crates out of a local
        # nora path and write a `.cargo-checksum.json` with an empty file list,
        # which only worked because nothing could check it. Now that nora serves
        # the same tarballs over HTTPS, cargo fetches and verifies them itself.
        rawVendorDeps = craneLib.vendorCargoDeps { inherit src; };

        # Merge all vendor subdirs into one so cargo finds ALL packages
        # (crates-io + nora) in a single directory
        cargoVendorDir = pkgs.runCommand "unified-vendor-deps" {} ''
          mkdir -p "$out/registry"
          for d in ${rawVendorDeps}/*/; do
            cp -rn "$d"* "$out/registry/" 2>/dev/null || true
          done
          chmod -R u+w "$out/registry"
          cat > "$out/config.toml" << EOF
[source.unified]
directory = "$out/registry"
[source.crates-io]
registry = "https://github.com/rust-lang/crates.io-index"
replace-with = "unified"
[source.nora]
registry = "sparse+https://solana.solfunmeme.com/nora/cargo/index/"
replace-with = "unified"
# Cargo.toml names this registry by name (`registry = "nora"` on four
# dependencies), and cargo refuses to parse a manifest whose named registry is
# not declared: "registry index was not found in any configuration: `nora`".
# Outside the sandbox that table comes from the user's ~/.cargo/config.toml,
# which is exactly why a local `cargo build` succeeded while every Nix build
# failed at `cargo check` before compiling anything. Declaring it here makes
# the sandbox self-contained; the sources above still vendor from `unified`.
[registries.nora]
index = "sparse+https://solana.solfunmeme.com/nora/cargo/index/"
credential-provider = "cargo:token"
EOF
        '';

        commonArgs = {
          inherit src cargoVendorDir;
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ openssl ];
          doInstallCargoArtifacts = false;
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/bin"
            BIN=$(find target -name "kant-pastebin" -type f -executable | head -1)
            if [ -z "$BIN" ]; then
              BIN=$(find target -name "kant-pastebin*" -type f -executable | head -1)
            fi
            cp "$BIN" "$out/bin/kant-pastebin"
            CLI=$(find target -name "svg2tile-cli" -type f -executable | head -1)
            if [ -n "$CLI" ]; then
              cp "$CLI" "$out/bin/svg2tile-cli"
            fi
            # The fabric daemon is a second binary of the same crate; it ships
            # in the same output so `nix build .#agent-fabric` and the
            # system-manager module resolve to one store path with both.
            FAB=$(find target -name "agent-fabric" -type f -executable | head -1)
            if [ -z "$FAB" ]; then
              echo "agent-fabric was not built; src/bin/agent_fabric.rs is missing" >&2
              exit 1
            fi
            cp "$FAB" "$out/bin/agent-fabric"
            runHook postInstall
          '';
        };

        cargoArtifacts = craneLib.buildDepsOnly (commonArgs // {
          cargoExtraArgs = "--offline";
        });

        kant-pastebin = craneLib.cargoBuild (commonArgs // {
          inherit cargoArtifacts;
          cargoExtraArgs = "--offline";
          pnameSuffix = "";
          meta = with pkgs.lib; {
            description = "Kant Pastebin — UUCP + zkTLS with IPFS";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        });

        # The task-tile: a cdylib that renders a task list as an HTML tile via
        # the C-ABI (tile_render / tile_free_result / tile_ping). It is a
        # standalone package (own Cargo.toml / lock) under tiles/, so it gets
        # its own derivation with cargoRoot pointing at that subtree.
        taskTileVendorDeps = craneLib.vendorCargoDeps {
          src = ./tiles/task-tile;
          cargoLock = ./tiles/task-tile/Cargo.lock;
        };

        taskTileDeps = craneLib.buildDepsOnly {
          src = ./tiles/task-tile;
          cargoVendorDir = taskTileVendorDeps;
          cargoExtraArgs = "--offline";
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ openssl ];
          pname = "task-tile";
          version = "0.1.0";
        };

        task-tile = craneLib.cargoBuild ({
          src = ./tiles/task-tile;
          cargoVendorDir = taskTileVendorDeps;
          cargoArtifacts = taskTileDeps;
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ openssl ];
          doInstallCargoArtifacts = false;
          cargoExtraArgs = "--offline";
          pname = "task-tile";
          version = "0.1.0";
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/lib"
            find target -name "libtask_tile.so" -type f -exec cp {} "$out/lib/" \;
            runHook postInstall
          '';
          meta = with pkgs.lib; {
            description = "Task list tile — cdylib rendering tasks as HTML (filterable by requestor)";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        });

        # The tmux-capture-tile: a cdylib that renders tmux capture bundle
        # summaries (panes, jobs, disk, eBPF trace, legacy status) as HTML/JSON.
        # Standalone package under tiles/.
        tmuxCaptureTileVendorDeps = craneLib.vendorCargoDeps {
          src = ./tiles/tmux-capture-tile;
          cargoLock = ./tiles/tmux-capture-tile/Cargo.lock;
        };

        tmuxCaptureTileDeps = craneLib.buildDepsOnly {
          src = ./tiles/tmux-capture-tile;
          cargoVendorDir = tmuxCaptureTileVendorDeps;
          cargoExtraArgs = "--offline";
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ openssl ];
          pname = "tmux-capture-tile";
          version = "0.1.0";
        };

        tmux-capture-tile = craneLib.cargoBuild ({
          src = ./tiles/tmux-capture-tile;
          cargoVendorDir = tmuxCaptureTileVendorDeps;
          cargoArtifacts = tmuxCaptureTileDeps;
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ openssl ];
          doInstallCargoArtifacts = false;
          cargoExtraArgs = "--offline";
          pname = "tmux-capture-tile";
          version = "0.1.0";
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/lib"
            find target -name "libtmux_capture_tile.so" -type f -exec cp {} "$out/lib/" \;
            runHook postInstall
          '';
          meta = with pkgs.lib; {
            description = "TMUX capture tile — cdylib rendering capture bundle summaries as HTML/JSON";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        });

        # The gallery tile (cdylib): the /gallery page as a zos tile, built
        # from the same src/gallery_cards.rs the page and @gallery marker use.
        # Stage the standalone crate with that shared file beside lib.rs and
        # rewrite the out-of-crate #[path] so cargo sees Cargo.toml at its root.
        galleryTileSrc = pkgs.runCommand "gallery-tile-src" { } ''
          mkdir -p "$out/src"
          cp ${./tiles/gallery-tile/Cargo.toml} "$out/Cargo.toml"
          cp ${./tiles/gallery-tile/Cargo.lock} "$out/Cargo.lock"
          cp ${./tiles/gallery-tile/src/lib.rs} "$out/src/lib.rs"
          cp ${./src/gallery_cards.rs} "$out/src/gallery_cards.rs"
          substituteInPlace "$out/src/lib.rs" \
            --replace-fail '#[path = "../../../src/gallery_cards.rs"]' \
            '#[path = "gallery_cards.rs"]'
        '';

        galleryTileVendorDeps = craneLib.vendorCargoDeps {
          src = galleryTileSrc;
          cargoLock = ./tiles/gallery-tile/Cargo.lock;
        };

        galleryTileDeps = craneLib.buildDepsOnly {
          src = galleryTileSrc;
          cargoVendorDir = galleryTileVendorDeps;
          cargoExtraArgs = "--offline";
          strictDeps = true;
          doCheck = false;
          pname = "gallery-tile";
          version = "0.2.0";
        };

        gallery-tile = craneLib.cargoBuild ({
          src = galleryTileSrc;
          cargoVendorDir = galleryTileVendorDeps;
          cargoArtifacts = galleryTileDeps;
          strictDeps = true;
          doCheck = false;
          doInstallCargoArtifacts = false;
          cargoExtraArgs = "--offline";
          pname = "gallery-tile";
          version = "0.2.0";
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/lib"
            find target -name "libgallery.so" -type f -exec cp {} "$out/lib/" \;
            runHook postInstall
          '';
          meta = with pkgs.lib; {
            description = "Gallery tile — cdylib rendering the /gallery page from src/gallery_cards.rs";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        });

        # kant-ipfs: our own IPFS server (bitswap + Kademlia DHT + HTTP
        # gateway), a standalone crate under ipfs/kant-ipfs with its own
        # Cargo.lock and a vendored, patched rust-ipfs. Building it here makes
        # the systemd unit and the nora/IPFS package push name the same store
        # path instead of a hand-copied /usr/local/bin binary.
        #
        # The checkout holds a 1.6 GiB target/ directory and a saved repo
        # snapshot from the hand builds; neither belongs in the build source.
        kantIpfsSrc = lib.cleanSourceWith {
          src = ./ipfs/kant-ipfs;
          filter = path: type:
            let base = baseNameOf path;
            in base != "target" && base != "Cargo.lock.bak";
        };

        kantIpfsVendorDeps = craneLib.vendorCargoDeps {
          src = kantIpfsSrc;
          cargoLock = ./ipfs/kant-ipfs/Cargo.lock;
        };

        kantIpfsDeps = craneLib.buildDepsOnly {
          src = kantIpfsSrc;
          cargoVendorDir = kantIpfsVendorDeps;
          cargoExtraArgs = "--offline";
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config perl ];
          buildInputs = with pkgs; [ openssl ];
          pname = "kant-ipfs";
          pnameSuffix = "";
          version = "0.1.0";
        };

        kant-ipfs = craneLib.cargoBuild ({
          src = kantIpfsSrc;
          cargoVendorDir = kantIpfsVendorDeps;
          cargoArtifacts = kantIpfsDeps;
          strictDeps = true;
          doCheck = false;
          nativeBuildInputs = with pkgs; [ pkg-config perl ];
          buildInputs = with pkgs; [ openssl ];
          doInstallCargoArtifacts = false;
          cargoExtraArgs = "--offline";
          pname = "kant-ipfs";
          pnameSuffix = "";
          version = "0.1.0";
          installPhase = ''
            runHook preInstall
            mkdir -p "$out/bin"
            find target -name "kant-ipfs" -type f -executable -exec cp {} "$out/bin/kant-ipfs" \;
            runHook postInstall
          '';
          meta = with pkgs.lib; {
            description = "Kant's own IPFS server in Rust: bitswap + Kademlia DHT + HTTP gateway";
            license = licenses.mit;
            platforms = platforms.linux;
          };
        });
      in {
        packages = {
          inherit kant-pastebin;
          default = kant-pastebin;

          # The IPFS server binary, from ./ipfs/kant-ipfs (own Cargo.lock).
          kant-ipfs = kant-ipfs;

          # The task list tile (cdylib) for dynamic loading by TileExecutor.
          task-tile = task-tile;

          # The tmux capture tile (cdylib) for dynamic loading by TileExecutor.
          tmux-capture-tile = tmux-capture-tile;

          # The gallery tile (cdylib) carrying the eRDFa Pad gallery links.
          gallery-tile = gallery-tile;

          # Same derivation, both binaries: kant-pastebin and agent-fabric.
          # The fabric joins the pastebin, the relay, IPLD, Postgres, the GPU
          # and a Cloudflare Durable Object into one coordination unit; see
          # fabric-system.nix.
          agent-fabric = kant-pastebin;

          # The browser the GUI2Lean4 captures run against.
          #
          #   nix build .#chromium
          #   KANT_CHROMIUM=$(nix build .#chromium --print-out-paths)/bin/chromium \
          #     node scripts/fileshare-capture.mjs --headed
          #
          # Playwright's bundled download is only chrome-headless-shell, which
          # cannot open a window, so `--headed` needs a full browser from
          # somewhere else. nixpkgs' chromium is the obvious answer: pinned by
          # store hash, no snap refresh, no download at run time, and it works
          # in both modes. The capture script finds it by globbing the store for
          # `*-chromium-*`, so this is a convenience and a record of intent
          # rather than something the script depends on.
          #
          # Deliberately NOT a pinned `chrome-headless-shell`: it is smaller,
          # but it is the reason headed runs were failing, and a browser that
          # cannot open a window is the wrong thing to pin for a test that is
          # supposed to prove a page renders.
          chromium = pkgs.chromium;

          # The capture script plus the browser it should use, so the whole
          # thing can be run without asking where chromium came from:
          #   nix run .#fileshare-capture -- --headed
          fileshare-capture = pkgs.writeShellApplication {
            name = "fileshare-capture";
            runtimeInputs = [ pkgs.nodejs ];
            text = ''
              exec ${pkgs.nodejs}/bin/node ${self}/scripts/fileshare-capture.mjs \
                --base "''${KANT_BASE_URL:-https://solana.solfunmeme.com/p2p-relay}" \
                "$@"
            '';
          };
        };
        apps = {
          default = { type = "app"; program = "${kant-pastebin}/bin/kant-pastebin"; };
          agent-fabric = { type = "app"; program = "${kant-pastebin}/bin/agent-fabric"; };
          fileshare-capture = {
            type = "app";
            program = "${self.packages.${system}.fileshare-capture}/bin/fileshare-capture";
          };
        };
        devShells.default = pkgs.mkShell {
          buildInputs = with pkgs; [ rustc cargo rustfmt clippy openssl.dev pkg-config ];
          # Playwright is only ever used as a driver here, never as the browser:
          # its bundled download is the headless shell.
          shellHook = ''
            echo "chromium: $(command -v chromium || echo none)"
            echo "display:  ''${DISPLAY:-(none)}"
            export PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1
          '';
        };
      }
    )) // {
      systemConfigs.kant-pastebin-only = system-manager.lib.makeSystemConfig {
        modules = [ ./pastebin-system.nix { nixpkgs.hostPlatform = "x86_64-linux"; } ];
        specialArgs = { pastebin-src = self; };
      };

      # The kant-ipfs unit only: ExecStart is the nix-built package. Import
      # the module into the host config that owns the other units:
      #
      #   modules = [ ... (pastebin-src + "/kant-ipfs-system.nix") ];
      systemConfigs.kant-ipfs = system-manager.lib.makeSystemConfig {
        modules = [ ./kant-ipfs-system.nix { nixpkgs.hostPlatform = "x86_64-linux"; } ];
        specialArgs = { pastebin-src = self; };
      };

      # The coordination unit: agent-fabric plus the local Durable Object
      # board. It starts after the pastebin, the relay, the IPLD pool and
      # Postgres, and its gate refuses to run until all of them answer.
      #
      #   nix build .#systemConfigs.kant-fabric
      #
      # This config contains those two units and nothing else, so it is for
      # building and inspecting the unit — `system-manager switch` against it
      # alone would drop every other unit on the host. To deploy, import the
      # module into the config that already owns those services:
      #
      #   modules = [
      #     ...
      #     (pastebin-src + "/fabric-system.nix")
      #   ];
      systemConfigs.kant-fabric = system-manager.lib.makeSystemConfig {
        modules = [ ./fabric-system.nix { nixpkgs.hostPlatform = "x86_64-linux"; } ];
        specialArgs = { pastebin-src = self; };
      };
    };
}
