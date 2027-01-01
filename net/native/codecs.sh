#!/usr/bin/env bash
# Builds zstd, brotli and zlib as static libraries, so the binary needs nothing but glibc on Linux, where a system's
# libzstd can also require pthread symbols newer than glibc 2.31, and no Homebrew on a Mac.
set -euo pipefail
cd "$(dirname "$0")/.."
t=$1
if [[ $t == darwin ]]; then
    cc=(cc -mmacosx-version-min=15.0)
    ar=(ar)
else
    cc=(zig cc -target "$t-linux-gnu.2.31")
    ar=(zig ar)
fi
crate=${ZSTD_CRATE:-$(echo "$HOME"/.cargo/registry/cache/*/zstd-sys-2.2.0+zstd.1.6.0.crate)}

# unpack NAME FOLDERS URL SUM PATH..: the files of an archive, without its leading folders, in vendor/NAME.
unpack() {
    local name=$1 folders=$2 archive
    archive=$(native/fetch.sh "$3" "$4" "${HAVE:-}")
    # Files that only an older version has would be compiled along.
    if [[ "$(cat "vendor/$name/.from" 2>/dev/null)" != "$4" ]]; then rm -rf "vendor/$name"; fi
    local sum=$4
    shift 4
    mkdir -p "vendor/$name"
    tar -xzf "$archive" --strip-components "$folders" -C "vendor/$name" "$@"
    echo "$sum" > "vendor/$name/.from"
}

# build LIBRARY FLAGS FILE..: one static library.
build() {
    local lib=$1 flags=$2 out=vendor/$t/objects/$1
    shift 2
    rm -rf "$out"
    mkdir -p "$out" "vendor/$t/lib"
    for f in "$@"; do
        # shellcheck disable=SC2086
        "${cc[@]}" -O2 -fPIC $flags -c "$f" -o "$out/$(basename "$f").o"
    done
    rm -f "vendor/$t/lib/$lib.a" "vendor/$t/lib/$lib.so"
    "${ar[@]}" rcs "vendor/$t/lib/$lib.a" "$out"/*.o
}

HAVE=$crate unpack zstd 3 https://static.crates.io/crates/zstd-sys/zstd-sys-2.2.0%2Bzstd.1.6.0.crate \
    c3f4089cda6dda4dc43c43dd9f8964140064fd2f752f3da46c3a483c3c175160 zstd-sys-2.2.0+zstd.1.6.0/zstd/lib
unpack brotli 1 https://github.com/google/brotli/archive/refs/tags/v1.2.1.tar.gz \
    98d35d11a78dc453aebb7d10c3748f3f73ff78c8267c0dc697b8631f67bf7e8f brotli-1.2.1/c
unpack zlib 1 https://zlib.net/fossils/zlib-1.4.tar.gz \
    02dd159783677a749c04adbdd02b55b8a2bcc7e054f51b76b549199a916ad584 zlib-1.4

build libzstd '-DZSTD_DISABLE_ASM -DZSTD_LEGACY_SUPPORT=0' \
    vendor/zstd/common/{debug,entropy_common,error_private,fse_decompress,xxhash,zstd_common}.c vendor/zstd/decompress/*.c
build libbrotlicommon -Ivendor/brotli/c/include vendor/brotli/c/common/*.c
build libbrotlidec -Ivendor/brotli/c/include vendor/brotli/c/dec/*.c
# macOS has zlib itself.
[[ $t == darwin ]] || build libz -DHAVE_UNISTD_H vendor/zlib/{adler32,crc32,inffast,inflate,inftrees,zutil}.c
