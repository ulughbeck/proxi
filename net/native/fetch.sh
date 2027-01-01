#!/usr/bin/env bash
# Prints where a source archive is: the copy given, if that is the right one, or one downloaded to vendor/archives.
set -euo pipefail
url=$1 sum=$2 have=${3:-}
cd "$(dirname "$0")/.."
right() { [[ -f $1 ]] && printf '%s  %s\n' "$sum" "$1" | shasum -a 256 -c - >/dev/null 2>&1; }
file=vendor/archives/$(basename "$url")
if [[ -n $have ]] && right "$have"; then file=$have; fi
if ! right "$file"; then
    mkdir -p vendor/archives
    # A name of its own, since builds for several targets may fetch at once.
    part=$file.$$
    curl --fail --silent --show-error --location --retry 3 -o "$part" "$url"
    if ! right "$part"; then rm -f "$part"; echo "$url is not the pinned file" >&2; exit 1; fi
    mv "$part" "$file"
fi
printf '%s\n' "$file"
