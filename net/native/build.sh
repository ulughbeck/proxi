#!/usr/bin/env bash
# Reference: btls-sys f384cdda, its boringssl submodule and default patch sequence.
set -euo pipefail
cd "$(dirname "$0")/.."
base=$PWD
target=${1:-darwin}
case $target in darwin|x86_64|aarch64) ;; *) echo 'Usage: build.sh darwin|x86_64|aarch64' >&2; exit 2 ;; esac
work="$base/vendor/$target"
# Puts a target's libraries where the manifest looks for them.
install() {
  if [[ ${NO_INSTALL:-0} != 0 || "$(cat vendor/lib.key 2>/dev/null)" == "$target $key" && -f vendor/lib/libpxabi.a ]]; then return; fi
  mkdir -p vendor/lib
  for lib in z brotlidec brotlicommon zstd; do rm -f "vendor/lib/lib$lib.so" "vendor/lib/lib$lib.a"; done
  cp -f "$work"/lib/* vendor/lib/
  echo "$target $key" > vendor/lib.key
}
key=$(native/key.sh "$target")
if [[ "$(cat "$work/key" 2>/dev/null)" == "$key" && -f "$work/lib/libpxabi.a" ]]; then install; exit; fi
rm -f "$work/key"
src=${BTLS_SYS:-$(echo "$HOME"/.cargo/git/checkouts/btls-*/f384cdd/btls-sys)}
# A machine that never built the Rust proxi has no checkout of cargo's.
if [ ! -d "$src" ]; then
  src=$base/vendor/btls/btls-sys
  if [ ! -d "$src/deps/boringssl/.git" ] && [ ! -f "$src/deps/boringssl/.git" ]; then
    git init -q vendor/btls
    git -C vendor/btls fetch -q --depth 1 https://github.com/0x676e67/btls f384cdda1d5234816c02035a7b8ebd2de26617f2
    git -C vendor/btls checkout -q FETCH_HEAD
    git -C vendor/btls submodule update -q --init --depth 1 btls-sys/deps/boringssl
  fi
fi
test "$(git -C "$src" rev-parse HEAD)" = f384cdda1d5234816c02035a7b8ebd2de26617f2
test "$(git -C "$src/deps/boringssl" rev-parse HEAD)" = 427ec40cc8edc545253289232e885708c409e5ea
(cd "$src/patches" && shasum -a 256 -c "$base/native/patches.sha256")
# Patched sources are as old as their commit, which says nothing to a build that is newer, so new ones start every target over.
patched=$(shasum -a 256 native/build.sh native/patches.sha256 | shasum -a 256)
if [ "$(cat vendor/src/.patched 2>/dev/null)" != "$patched" ]; then
  rm -rf vendor/src vendor/{darwin,x86_64,aarch64}/{build,key}
  mkdir -p vendor/src
  git -C "$src/deps/boringssl" archive HEAD | tar -xf - -C vendor/src
  while read -r sum file; do (cd vendor/src && GIT_CEILING_DIRECTORIES="$base/vendor" git apply "$src/patches/$file"); done < native/patches.sha256
  echo "$patched" > vendor/src/.patched
fi
# Objects of another compiler do not count as built either.
tools=$(native/key.sh "$target" patches.sha256)
if [ "$(cat "$work/tools" 2>/dev/null)" != "$tools" ]; then rm -rf "$work/build"; fi
mkdir -p "$work/lib"
flags=()
case $target in
  darwin) export MACOSX_DEPLOYMENT_TARGET=15.0 ;;
  x86_64|aarch64)
    for pair in cc:cc cxx:c++ ar:ar ranlib:ranlib; do
      arg=''
      case $pair in cc:*|cxx:*) arg="-target $target-linux-gnu.2.31";; esac
      printf '#!/bin/sh\nexec zig %s %s "$@"\n' "${pair#*:}" "$arg" > "$work/${pair%:*}"
      chmod +x "$work/${pair%:*}"
    done
    flags=(-DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR="$target" -DCMAKE_C_COMPILER="$work/cc"
        -DCMAKE_CXX_COMPILER="$work/cxx" -DCMAKE_ASM_COMPILER="$work/cc" -DCMAKE_AR="$work/ar"
        -DCMAKE_RANLIB="$work/ranlib" -DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY
        -DCMAKE_C_FLAGS=-Wno-error -DCMAKE_CXX_FLAGS=-Wno-error)
    ;;
esac
cmake -S vendor/src -B "$work/build" -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=OFF -DBUILD_SHARED_LIBS=OFF "${flags[@]+"${flags[@]}"}"
cmake --build "$work/build" --target ssl --parallel 4
cp "$work"/build/lib{ssl,crypto}.a "$work/lib/"
native/abi.sh "$target"
echo "$tools" > "$work/tools"
echo "$key" > "$work/key"
install
