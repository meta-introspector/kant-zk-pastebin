# ZOS Tile Chroot Manager

Builds and manages minimal rootfs tarballs for running pastebin tiles
in isolated user/PID/mount namespaces. Each tile gets its own libc
version, filesystem, and execution context while sharing a single process.

## How it works

```
┌─────────────────────────────────────────┐
│         kant-pastebin process            │
│  ┌─────────┐ ┌─────────┐ ┌───────────┐ │
│  │ tile_A  │ │ tile_B  │ │ tile_C    │ │
│  │ (chroot)│ │ (native)│ │ (chroot)  │ │
│  └─────────┘ └─────────┘ └───────────┘ │
│         │         │         │          │
│    clone()   dlopen   clone()         │
│    +ns      (native)  +ns             │
│                                       │
└─────────────────────────────────────────┘
```

1. **Build chroots**: `nix build .#chroot-glibc231` produces a `.tar.gz`
2. **Extract**: `tar xzf /nix/store/...-chroot.tar.gz -C /chroots/glibc231`
3. **Configure**: Set `TILE_CHROOTS` env var with path mappings
4. **Run**: TileExecutor spawns isolated child processes

## Building chroots

```bash
# Build for glibc 2.31
nix build .#chroot-glibc231

# Build for glibc 2.35
# (edit default.nix to change glibcVersion, or override via flake)
nix build .#chroot-glibc235

# Build all (from the flake root)
nix build ./tiles/chroot-manager#chroot-glibc231
```

Each chroot is a minimal Linux rootfs containing:
- `bash` + `coreutils` (shell and basic commands)
- `glibc` (libc and ld-linux for the target version)
- `procps` (for /proc in isolated mount namespace)
- `util-linux` (mount/umount helpers)

## Tile configuration

Set the `TILE_CHROOTS` environment variable to map tiles to their chroots:

```bash
# Format: tile_name:layer:lib_path, where `layer` is the tile's own directory
# and lib_path is the library's path in the merged root.
# tile_name must match the crate name (e.g., zos-circuit-tile)
export TILE_CHROOTS="zos-circuit-tile:/srv/apps/zos:/lib/libzos.so"

# Read-only layers every tile inherits, most specific first (colon-separated)
export TILE_CHROOT_BASE="/srv/shared/root:/srv/shared/lib"

# If TILE_CHROOTS is empty or a tile is not listed, it runs natively
# (dlopen'd directly in the parent process without isolation)
```

The root a tile sees is an overlay of its own layer over `TILE_CHROOT_BASE`, so
one shared rootfs serves every tile and each one owns only its own files. See
`TILE_PLUGINS.md` §3 for what the child mounts and why.

The chroot path is the directory where the tarball was extracted.
The lib_path is the path to the tile's `.so` inside the chroot.

## Example: running zos-circuit-tile in isolation

```bash
# 1. Build the chroot
nix build .#chroot-glibc231

# 2. Extract to a known location
mkdir -p /chroots/glibc231
cd /chroots/glibc231
tar xzf /nix/store/...-chroot.tar.gz

# 3. Build the tile against this chroot
cd /path/to/pastebin
nix run .#shell -- \
  --command \
  cargo build --release --target-dir /tmp/zos-tile-target

# 4. Copy the .so into the chroot
cp /tmp/zos-tile-target/release/libzos_circuit_optimizer.so \
   /chroots/glibc231/lib/libzos.so

# 5. Set config
export TILE_CHROOTS="zos-circuit-tile:/chroots/glibc231:/lib/libzos.so"

# 6. Run the pastebin - tiles will be isolated automatically
```

## Architecture

- **TILE_CHROOTS** env var → `TileChrootConfig` (TOML-like, colon-separated)
- **TileConfig** → `TileExecutor` → `spawn_tile_execution()`
- Child process: `clone(CLONE_NEWUSER|CLONE_NEWPID|CLONE_NEWNS)` → chroot → dlopen → render → exit
- IPC: JSON over pipes (stdin/stdout) between parent and child
- Cleanup: child exit → waitpid → pipe close

## Troubleshooting

- **"spawn tile: clone: Operation not permitted"**: Ensure the kernel has
  user namespaces enabled (`/proc/sys/kernel/unprivileged_userns_clone = 1`)
  and the process has `CAP_SYS_ADMIN`.

- **"chroot: Operation not permitted"**: Ensure `CAP_SYS_CHROOT` is available.

- **"tile not alive"**: The .so doesn't export `tile_ping` returning 1.
  Check that the library was compiled with the expected C-ABI functions.

- **"dlopen failed: ... No such file or directory"**: The .so file or its
  dependencies (libc, libgcc, etc.) are missing from the chroot. Add them
  to `default.nix` contents or rebuild the chroot.
