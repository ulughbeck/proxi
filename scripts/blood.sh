#!/usr/bin/env bash
# Moves to the newest Blood release. A Blood binary refuses a workspace pinned to an older one, so the pin in
# workspace.blood and the package versions in package.lock move with it. Without a network the installed Blood stays.
set -euo pipefail
cd "$(dirname "$0")/.."

mise upgrade --quiet blood || echo "could not look for a newer Blood; using the installed one" >&2
blood=$(mise where blood)/blood
version=$("$blood" --version | cut -d' ' -f2)
pin=$(sed -n 's/^ *toolchain: "\(.*\)"$/\1/p' workspace.blood)
[ "$version" = "$pin" ] && exit

echo "Blood $pin -> $version. If something no longer compiles, see: blood rewrite --to $version --from $pin"
# Written without `sed -i`, whose argument differs between macOS and Linux.
sed "s/^\( *toolchain: \)\".*\"$/\1\"$version\"/" workspace.blood >workspace.blood.new
mv workspace.blood.new workspace.blood
"$blood" pkg update
