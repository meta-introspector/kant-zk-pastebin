# pastebin.env.spec — what scripts/sops-env.sh materializes for kant-pastebin.
#
# Applied by ExecStartPre from
# /etc/systemd/system/kant-pastebin.service.d/zzzzzzzz-sops-env.conf, as root,
# before systemd reads EnvironmentFile=. The output lands on /run (tmpfs), so
# no plaintext secret survives a reboot.
#
# Why the registry and not the unit: a value in `Environment=` is visible to
# `systemctl show -p Environment` and therefore to anything with systemd
# access; these two were exactly that until 2026-12-02.

out /run/kant-pastebin.env 0600 root:root
key IPFS_WRITE_TOKEN
key KANT_TILE_PUBLISH_TOKEN

# Derived copy: agents and docs read the bare token from this path
# (docs/TILE_MOUNT_PROTOCOL.md, skills/kant-tile/SKILL.md). It is written from
# the registry, not hand-maintained, so it can no longer drift from the unit.
raw KANT_TILE_PUBLISH_TOKEN /mnt/data3/kant/tile-publish-token 0640 root:kant

# pipelight-api's own file, so one secret feeds both without a second copy in
# the registry or a second value to rotate. Nothing else goes in this file:
# pipelines inherit the runner's environment, so the write token must not.
out /run/pipelight-api.env 0600 root:root
key PIPELIGHT_API_TOKEN=KANT_TILE_PUBLISH_TOKEN
