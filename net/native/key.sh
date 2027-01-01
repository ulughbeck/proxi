#!/usr/bin/env bash
# Prints what the C libraries of a target are made from, as one hash: the scripts here, which pin every source, and the
# compilers, which mise pins or the system brings. `build.sh` keeps it beside what it built, so that no change is missed: a file
# that was copied from another machine can be older than the libraries it changes.
#   key.sh TARGET [FILE..]    only these files of this folder, for what depends on nothing else
set -euo pipefail
cd "$(dirname "$0")"
target=$1
shift
[[ $# -gt 0 ]] || set -- *
if [[ $target == darwin ]]; then compiler=$(cc --version); else compiler="zig $(zig version)"; fi
{ shasum -a 256 "$@"; echo "$target"; echo "$compiler"; cmake --version; } | shasum -a 256 | cut -c1-64
