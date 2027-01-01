#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
python3 native/roots.py "$(native/fetch.sh https://static.crates.io/crates/webpki-root-certs/webpki-root-certs-1.0.9.crate \
    b96554aa2acc8ccdb7e1c9a58a7a68dd5d13bccc69cd124cb09406db612a1c9b "${WEBPKI_CRATE:-$(echo "$HOME"/.cargo/registry/cache/*/webpki-root-certs-1.0.9.crate)}")"
t=${1:-darwin}
d=vendor/$t
mkdir -p "$d/lib" "$d/include"
if [[ $t == darwin ]]; then
    cc=(cc -mmacosx-version-min=15.0)
    ar=(ar)
else
    cc=(zig cc -target "$t-linux-gnu.2.31")
    ar=(zig ar)
fi
native/codecs.sh "$t"
cp -RL vendor/brotli/c/include/brotli vendor/zstd/zstd{,_errors}.h "$d/include/"
# macOS has zlib itself, headers included.
[[ $t == darwin ]] || cp -RL vendor/zlib/z{lib,conf}.h "$d/include/"
"${cc[@]}" -O2 -fPIC -Ivendor/src/include -I"$d/include" -c native/abi.c -o "$d/abi.o"
"${ar[@]}" rcs "$d/lib/libpxabi.a" "$d/abi.o"
