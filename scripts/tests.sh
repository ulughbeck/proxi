#!/usr/bin/env bash
# Runs the build and deploy scripts with stand-ins for every program that compiles, connects or restarts anything, in
# temporary folders. Written for the bash 3.2 that macOS ships.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
work=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/proxi-scripts.XXXXXX")" && pwd -P)
trap 'rm -rf "$work"' EXIT
log=$work/log
failures=0
# check WHAT COMMAND..: counts a command that fails.
check() {
    local what=$1
    shift
    if "$@"; then echo "ok    $what"; else echo "WRONG $what"; failures=$((failures + 1)); fi
}
stand_in() { cat >"$1"; chmod +x "$1"; }
calls() { grep -c "^$1" "$log" || true; }
is() { [ "$1" = "$2" ] || { echo "      got '$1', not '$2'"; return 1; }; }

# ---------------------------------------------------------------- the C libraries: net/native/build.sh and scripts/build.sh
tree=$work/tree
bin=$work/bin
mkdir -p "$tree/net" "$tree/scripts" "$bin" "$work/btls/patches" "$work/btls/deps/boringssl"
cp -R net/native "$tree/net/native"
cp scripts/build.sh scripts/zig-clang "$tree/scripts/"
echo one >"$work/btls/patches/one.patch"
(cd "$work/btls/patches" && shasum -a 256 one.patch) >"$tree/net/native/patches.sha256"
# What the last script makes of the sources, which is all that reaches the program.
stand_in "$tree/net/native/abi.sh" <<'X'
#!/bin/bash
echo "abi $1" >>"$LOG"; cp native/abi.c "vendor/$1/lib/libpxabi.a"
X
stand_in "$bin/git" <<'X'
#!/bin/bash
case "$*" in
    *deps/boringssl\ rev-parse*) echo 427ec40cc8edc545253289232e885708c409e5ea ;;
    *rev-parse*) echo f384cdda1d5234816c02035a7b8ebd2de26617f2 ;;
    *archive*) echo unpack >>"$LOG"; mkdir "$LOG.src"; (cd "$LOG.src" && tar -cf - .); rmdir "$LOG.src" ;;
esac
X
stand_in "$bin/cmake" <<'X'
#!/bin/bash
case "$1" in
    --version) echo "cmake 1" ;;
    -S) [ -d "$4" ] || echo "cmake new" >>"$LOG"; mkdir -p "$4" ;;
    --build) echo ssl >"$2/libssl.a"; echo crypto >"$2/libcrypto.a" ;;
esac
X
stand_in "$bin/zig" <<<'#!/bin/bash
echo "${ZIG_NOW:-1}"'
stand_in "$bin/cc" <<<'#!/bin/bash
echo "cc 1"'
stand_in "$bin/blood" <<'X'
#!/bin/bash
echo "blood links $(cat net/vendor/lib/libpxabi.a)" >>"$LOG"
while [ $# -gt 0 ]; do [ "$1" = -o ] && echo made >"$2"; shift; done
X
build() { : >"$log"; (cd "$tree" && LOG=$log BTLS_SYS=$work/btls PATH=$bin:/usr/bin:/bin bash "$@" >"$work/out" 2>&1) || { cat "$work/out"; return 1; }; }

echo first >"$tree/net/native/abi.c"
build scripts/build.sh linux-x64
check "a new checkout builds its libraries" is "$(cat "$log")" "$(printf 'unpack\ncmake new\nabi x86_64\nblood links first')"
build scripts/build.sh linux-x64
check "nothing is built again for nothing" is "$(cat "$log")" "blood links first"
echo second >"$tree/net/native/abi.c"
touch -t 202001010000 "$tree/net/native/abi.c"
build scripts/build.sh linux-x64
check "a changed source is used, however old the file" is "$(cat "$log")" "$(printf 'abi x86_64\nblood links second')"
build scripts/build.sh linux-arm64
check "each target has libraries of its own" is "$(cat "$log")" "$(printf 'cmake new\nabi aarch64\nblood links second')"
echo two >"$work/btls/patches/two.patch"
(cd "$work/btls/patches" && shasum -a 256 one.patch two.patch) >"$tree/net/native/patches.sha256"
build scripts/build.sh linux-x64
check "a new patch builds BoringSSL from new sources" is "$(cat "$log")" "$(printf 'unpack\ncmake new\nabi x86_64\nblood links second')"
build scripts/build.sh linux-arm64
check "also for a target that was built before it" is "$(cat "$log")" "$(printf 'cmake new\nabi aarch64\nblood links second')"
ZIG_NOW=2 build scripts/build.sh linux-x64
check "a new compiler builds everything again" is "$(cat "$log")" "$(printf 'cmake new\nabi x86_64\nblood links second')"
build net/native/build.sh darwin
check "a Mac's libraries are installed for the manifest" is "$(cat "$tree/net/vendor/lib/libpxabi.a")" second
echo third >"$tree/net/native/abi.c"
build net/native/build.sh darwin
check "and replaced when a source changed" is "$(cat "$tree/net/vendor/lib/libpxabi.a")" third
build net/native/build.sh x86_64
build net/native/build.sh darwin
check "and when another target's were installed since" is "$(cat "$tree/net/vendor/lib.key" | cut -d' ' -f1)" darwin

# ---------------------------------------------------------------- scripts/deploy.sh
repo=$work/repo
bin=$work/tools
home=$work/home
mkdir -p "$repo/scripts" "$repo/web/dist" "$bin" "$home/.local/bin" "$home/.proxi"
cp scripts/deploy.sh "$repo/scripts/"
printf 'page' >"$repo/web/dist/index.html"
printf '{"assets": [\n    {"path": "/", "sha256": "%s", "file": "index.html"}\n]}\n' "$(shasum -a 256 <"$repo/web/dist/index.html" | cut -c1-64)" >"$repo/web/dist/manifest.json"
printf '[server]\nlisten = "127.0.0.1:7999"\n' >"$home/.proxi/config.toml"
stand_in "$repo/scripts/build.sh" <<'X'
#!/bin/bash
echo "build $1" >>"$LOG"
[ "${FAIL:-}" != "$1" ] || exit 1
mkdir -p "target/$1"; echo "$MADE" >"target/$1/proxi"
X
for name in launchctl systemctl scp rsync; do stand_in "$bin/$name" <<<"#!/bin/bash
echo \"$name \$*\" >>\"\$LOG\""; done
stand_in "$bin/curl" <<'X'
#!/bin/bash
for a; do url=$a; done
case $url in */healthz) [ -z "${SICK:-}" ] ;; *) cat web/dist/index.html ;; esac
X
stand_in "$bin/sleep" <<<'#!/bin/bash'
# A host that runs what it is sent in a home of its own, under this system.
stand_in "$bin/ssh" <<'X'
#!/bin/bash
while [ "${1#-}" != "$1" ]; do shift 2; done
host=$1; shift
echo "ssh $host" >>"$LOG"
case "$host $*" in
    dead*) exit 255 ;;
    odd*uname*) echo odd; echo "FreeBSD amd64" ;;
    *uname*) echo "$host"; echo "Linux x86_64" ;;
    *) cp target/linux-x64/proxi "$HOSTS/$host/.local/bin/proxi.new"; HOME=$HOSTS/$host bash -s ;;
esac
X
deploy() { : >"$log"; (cd "$repo" && env LOG="$log" HOSTS="$work/hosts" HOME="$home" PROXI_DEPLOY_HOSTS= PATH="$bin:/usr/bin:/bin:/usr/sbin" bash scripts/deploy.sh "$@" >"$work/out" 2>&1) || { [ -n "${BAD:-}" ] || sed 's/^/      /' "$work/out" >&2; return 1; }; }
here=$home/.local/bin/proxi
there=$work/hosts/lin/.local/bin/proxi
install_old() { rm -rf "$work/hosts" "$home"/.local/bin/*; mkdir -p "$(dirname "$there")"; mkdir -p "$work/hosts/lin/.proxi"; cp "$home/.proxi/config.toml" "$work/hosts/lin/.proxi/"; echo rust | tee "$here" "$there" >/dev/null; chmod +x "$here" "$there"; }

install_old
MADE=blood deploy lin
check "a deploy installs here and there, and keeps what it replaced" is "$(cat "$here" "$here.old" "$there" "$there.old" | tr '\n' ' ')" "blood rust blood rust "
MADE=blood deploy lin
check "the same binary again does not push that out" is "$(cat "$here.old" "$there.old" | tr '\n' ' ')" "rust rust "
MADE=newer deploy
check "a newer one does" is "$(cat "$here" "$here.old" | tr '\n' ' ')" "newer blood "
install_old
check "a build that fails changes nothing" is "$(BAD=1 MADE=blood FAIL=linux-x64 deploy lin || cat "$here" "$there" | tr '\n' ' ')" "rust rust "
check "nor does a host of an unknown kind" is "$(BAD=1 MADE=blood deploy lin odd || cat "$here" "$there" | tr '\n' ' ')" "rust rust "
check "a server that stays down is reported with the way back" is "$(BAD=1 MADE=blood SICK=1 deploy || grep -c "the binary before it is $here.old" "$work/out")" 1
check "a host that does not answer fails the deploy, after the others" is "$(BAD=1 MADE=blood deploy dead lin || cat "$there")" blood

[ $failures = 0 ] || { echo "$failures wrong"; exit 1; }
