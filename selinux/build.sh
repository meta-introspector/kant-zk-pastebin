#!/bin/sh
# Build and install the gh zone SELinux module.
#   ./build.sh          compile + package + semodule -i
#   ./build.sh --check  compile/package only, do not touch the store
set -eu
cd "$(dirname "$0")"

checkmodule -M -m -o gh_zone.mod gh_zone.te
semodule_package -o gh_zone.pp -m gh_zone.mod -f gh_zone.fc
echo "built: gh_zone.pp"

if [ "${1:-}" = "--check" ]; then
  exit 0
fi

sudo semodule -i gh_zone.pp
sudo semodule -l | grep -x gh_zone && echo "gh_zone loaded in the policy store"
echo "note: enforcement starts when SELinux is enabled (config already says"
echo "      SELINUX=permissive; runtime is currently Disabled → next boot)."
