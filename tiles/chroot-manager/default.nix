{ config, pkgs, lib, ... }:

# ZOS Tile Chroot Manager
#
# Builds minimal rootfs tarballs for running tiles with specific libc versions.
# Each chroot contains just enough to run a tile: libc, ld-linux, and the tile .so.
#
# Usage:
#   nix build .#chroot-glibc231
#   # Output: /nix/store/...-chroot.tar.gz
#
# To run a tile inside its chroot:
#   tar xzf /nix/store/...-chroot.tar.gz -C /tmp/chroot-test
#   chroot /tmp/chroot-test /bin/sh

self: super:

let
  # Each derivation is keyed by the glibc version string, which becomes
  # part of the Nix store hash. Tiles requiring different libc versions
  # get different chroots automatically.
  glibcVersion = "2.31";  # <-- change this per libc version

  rootfs = pkgs.buildRootfs {
    inherit pkgs;
    contents = [
      # Core
      pkgs.dummyUsers
      pkgs.dummyGroups
      pkgs.procps
      # Shell
      pkgs.bash
      pkgs.coreutils
      # Tiles need libc + ld-linux
      pkgs.glibc.bin
      # Shared libraries that tiles might depend on
      pkgs.glibc.lib
      pkgs.glibc.static
      # Z standard library (zos-circuit-tile uses zos_circuit_optimizer)
      # Build from source or use a pre-built nix derivation
      # pkgs.zos_circuit_lib  # hypothetical
      # System utilities for the tile
      pkgs.util-linux.mount
      pkgs.util-linux.umount
      # procfs and devtmpfs for the isolated mount namespace
      pkgs.procps.procinfo
      # Tile shared library - the actual tile .so is added here
      # after the Nix build, by the tile's own build system
    ] ++ [
      # All remaining packages from pkgs, filtered to avoid NixOS
      # services and kernel modules that don't belong in a tile chroot
      (pkgs.runCommand "tile-chroot-extra" { } ''
        ${lib.concatStringsSep "\n" (
          map (p: "${p}") (lib.filter (p: !lib.hasPrefix p [
            "nixos"
            "nixpkgs"
            "system-manager"
            "kellnr"
          ]) (lib.attrNames pkgs))
        )}
      )
    ];

    # Prevent any network access during build
    allowedReferences = [];
    meta.mainProgram = "bash";
  };

  # Package the rootfs as a tarball for extraction into a chroot directory
  chroot-tarball = pkgs.runCommand "chroot-${glibcVersion}.tar.gz" { } ''
    tar -czf "$out" -C "${rootfs}" .
  '';
in
{
  description = "ZOS Tile Chroot for glibc ${glibcVersion}";

  # The rootfs tarball
  packages.default = chroot-tarball;

  # Also export the rootfs path directly (for reference)
  packages.