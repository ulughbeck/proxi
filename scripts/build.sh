#!/usr/bin/env bash
# Builds the release binary for this machine, or for a target given as macos-arm64, linux-x64 or linux-arm64, and prints
# where it is. Linux builds go through zig against an old glibc, so one binary runs on every Linux host whichever machine
# built it. Written for the bash 3.2 that macOS ships.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD

case "$(uname -sm)" in
    "Darwin arm64") here=macos-arm64 ;;
    "Linux x86_64") here=linux-x64 ;;
    "Linux aarch64") here=linux-arm64 ;;
    *) echo "unsupported platform: $(uname -sm)" >&2; exit 1 ;;
esac
target=${1:-$here}
out=$root/target/$target/proxi

# Blood would tune the code for this machine's processor, and another host may have an older one.
export BLOOD_CPU=generic
mkdir -p "$(dirname "$out")"
# A failed build keeps the old binary, which must not ship.
rm -f "$out"

case "$target" in
    macos-arm64)
        if [ "$here" != macos-arm64 ]; then echo "only a Mac can build $target" >&2; exit 1; fi
        net/native/build.sh darwin >&2
        blood build proxi.main -o "$out" >&2
        ;;
    linux-x64 | linux-arm64)
        arch=x86_64
        [ "$target" = linux-arm64 ] && arch=aarch64
        # It builds them only when something they are made from changed.
        NO_INSTALL=1 net/native/build.sh "$arch" >&2
        # The manifest names one folder for the C libraries, so each target builds in its own copy of the sources.
        tree=target/$target/tree
        mkdir -p "$tree"
        rsync -a --delete --exclude /.git --exclude /.proxi --exclude /.blood --exclude /target \
            --exclude /net/vendor ./ "$tree/"
        rm -rf "$tree/net/vendor"
        mkdir -p "$tree/net/vendor"
        cp -R "net/vendor/$arch/lib" "$tree/net/vendor/lib"
        # Blood wants a compiler named clang.
        cp scripts/zig-clang "target/$target/clang"
        (cd "$tree" && ZIG_ARCH=$arch BLOOD_CC=$root/target/$target/clang blood build proxi.main --target "$target" -o "$out" >&2)
        ;;
    *) echo "unknown target: $target" >&2; exit 2 ;;
esac
echo "$out"
