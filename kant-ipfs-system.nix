# system-manager module for the kant-ipfs service.
#
#   nix build .#systemConfigs.kant-ipfs
#
# or import it into the host config that already owns the other units:
#
#   modules = [ ... (pastebin-src + "/kant-ipfs-system.nix") ];
#
# ExecStart is the nix-built package (flake package `kant-ipfs`), so the unit
# and the flake output are one store path. The hand-written
# /etc/systemd/system/kant-ipfs.service ran /usr/local/bin/kant-ipfs, a
# hand-copied binary; this module replaces that path (CRQ-2026-12-20-001).
{ config, lib, pkgs, pastebin-src, ... }:

let
  system = pkgs.stdenv.hostPlatform.system;
  kant-ipfs = pastebin-src.packages.${system}.kant-ipfs;
in
{
  config.systemd.services.kant-ipfs = {
    enable = true;
    description = "kant-ipfs — our Rust IPFS server (bitswap + Kademlia DHT + HTTP gateway; no kubo)";
    after = [ "network-online.target" ];
    wants = [ "network-online.target" ];
    wantedBy = [ "system-manager.target" ];
    serviceConfig = {
      Type = "simple";
      User = "mdupont";
      Group = "mdupont";
      # One string: systemd splits ExecStart on spaces, and the relay and
      # external multiaddrs carry no spaces of their own.
      ExecStart = "${kant-ipfs}/bin/kant-ipfs run" +
        " --repo /mnt/data3/kant/ipfs-server/repo" +
        " --key /mnt/data3/kant/ipfs-server/identity.key" +
        " --api 127.0.0.1:8094" +
        " --tcp /ip4/0.0.0.0/tcp/4002" +
        " --quic /ip4/0.0.0.0/udp/4002/quic-v1" +
        " --relay /ip4/127.0.0.1/tcp/4101/p2p/12D3KooWEVAsyuVJw9Jv61AT2vMeGL7srKrKw3k7MPSFoY6cYdwN" +
        " --relay /ip4/74.15.54.226/tcp/4001/p2p/12D3KooWLghRj2oKZE3aa9WggQ65wxyaooAriDQi4rzTsKpLoPLb" +
        " --external /ip4/74.15.54.226/tcp/4001/p2p/12D3KooWLghRj2oKZE3aa9WggQ65wxyaooAriDQi4rzTsKpLoPLb/p2p-circuit/p2p/12D3KooWEXenN8RCQqrJecsMFYcLeSwN5uoRKMmKTseeyqsV5L4z" +
        " --external /dns4/ipfs-public.jmikedupont2.workers.dev/tcp/443/https";
      Restart = "always";
      RestartSec = 5;
      StandardOutput = "journal";
      StandardError = "journal";
    };
  };
}
