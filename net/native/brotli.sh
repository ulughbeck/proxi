#!/usr/bin/env bash
# Builds the brotli command for this machine in vendor/bin, from the sources the gateway's own decoder is built from. The web
# build packs the dashboard with it, and the same version gives the same bytes everywhere.
set -euo pipefail
cd "$(dirname "$0")/.."
key=$(native/key.sh darwin brotli.sh fetch.sh)
if [[ -x vendor/bin/brotli && "$(cat vendor/bin/brotli.key 2>/dev/null)" == "$key" ]]; then exit; fi
archive=$(native/fetch.sh https://github.com/google/brotli/archive/refs/tags/v1.2.1.tar.gz \
    98d35d11a78dc453aebb7d10c3748f3f73ff78c8267c0dc697b8631f67bf7e8f)
mkdir -p vendor/brotli vendor/bin
tar -xzf "$archive" --strip-components 1 -C vendor/brotli brotli-1.2.1/c
cc -O2 -Ivendor/brotli/c/include vendor/brotli/c/{common,dec,enc,tools}/*.c -lm -o vendor/bin/brotli
echo "$key" > vendor/bin/brotli.key
