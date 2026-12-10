#!/usr/bin/env bash
# Builds proxi once per platform and installs it on this machine and on each ssh host given as an argument or in
# PROXI_DEPLOY_HOSTS. Every machine must already run proxi as the `proxi` launchd or systemd user service, with its
# binary at ~/.local/bin/proxi and its home at ~/.proxi. Written for the bash 3.2 that macOS ships.
set -euo pipefail
cd "$(dirname "$0")/.."

hosts=("$@")
if [ $# -eq 0 ] && [ -n "${PROXI_DEPLOY_HOSTS:-}" ]; then
    read -ra hosts <<<"$PROXI_DEPLOY_HOSTS"
fi

# Linux builds go through zig against an old glibc, so one binary runs on every Linux host whichever machine built it.
target_for() {
    case "$1" in
        "Darwin arm64") echo aarch64-apple-darwin ;;
        "Linux x86_64") echo x86_64-unknown-linux-gnu.2.31 ;;
        "Linux aarch64") echo aarch64-unknown-linux-gnu.2.31 ;;
        *) echo "unsupported platform: $1" >&2; return 1 ;;
    esac
}

# Where the binary for a target lands. A Darwin build on a Mac is a plain release build, which `check` has warmed.
binary_for() {
    if [ "$1" = aarch64-apple-darwin ] && [ "$(uname -s)" = Darwin ]; then
        echo target/release/proxi
    else
        echo "target/${1%.2.*}/release/proxi"
    fi
}

# BoringSSL's build needs the Apple SDK for a Darwin target, so only a Mac can build one. Elsewhere, each Mac host
# builds its own binary from a copy of this tree.
here_builds() {
    [ "$1" != aarch64-apple-darwin ] || [ "$(uname -s)" = Darwin ]
}

# Puts a host's new binary at ~/.local/bin/proxi.new there, copied from this machine's build or built on the host.
ship() {
    if here_builds "$2"; then
        scp -q "$(binary_for "$2")" "$1:.local/bin/proxi.new"
        return
    fi
    echo "building on $1"
    rsync -a --delete --exclude /target --exclude /.proxi --exclude /.git --exclude /mise.local.toml ./ "$1:.cache/proxi-deploy/"
    # A non-interactive ssh shell may not have mise on its PATH.
    ssh "$1" 'export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
        cd .cache/proxi-deploy && mise trust -q && mise exec -- cargo build --release --locked &&
        install -m 755 target/release/proxi "$HOME/.local/bin/proxi.new"'
}

build() {
    echo "building $1"
    if [ "$1" = aarch64-apple-darwin ] && [ "$(uname -s)" = Darwin ]; then
        cargo build --release --locked
    else
        rustup target add "${1%.2.*}" >/dev/null 2>&1
        # boring-sys2 adds link search paths for crypto/ and ssl/ folders its BoringSSL build never creates, and zig's
        # linker warns about each one. Link errors still fail the build.
        RUSTFLAGS="-A linker_messages" cargo zigbuild --release --locked --target "$1"
    fi
}

local_name=$(hostname)
local_target=$(target_for "$(uname -sm)")

# Each reachable remote host and its target, in matching positions. A host that turns out to be this machine is left
# to the local install.
remote=()
remote_target=()
failed=()
for host in ${hosts[@]+"${hosts[@]}"}; do
    if ! probe=$(ssh -o BatchMode=yes -o ConnectTimeout=8 "$host" 'hostname; uname -sm' 2>&1); then
        echo "skipping $host: unreachable ($probe)" >&2
        failed+=("$host")
        continue
    fi
    [ "$(sed -n 1p <<<"$probe")" = "$local_name" ] && continue
    remote+=("$host")
    remote_target+=("$(target_for "$(sed -n 2p <<<"$probe")")")
done

install_here=false
[ -x "$HOME/.local/bin/proxi" ] && install_here=true

targets=()
$install_here && targets+=("$local_target")
targets+=(${remote_target[@]+"${remote_target[@]}"})
for target in $(printf '%s\n' ${targets[@]+"${targets[@]}"} | sort -u); do
    if here_builds "$target"; then build "$target"; fi
done

# Runs on each machine after ~/.local/bin/proxi.new arrives: swaps it in, restarts the service, waits for health, and
# prints the hashes of the web files the gateway serves.
install_script='
set -eu
bin=$HOME/.local/bin/proxi
mv -f "$bin.new" "$bin"
if [ "$(uname -s)" = Darwin ]; then
    launchctl kickstart -k "gui/$(id -u)/proxi"
else
    systemctl --user restart proxi
fi
port=$(sed -n "/^\[server\]/,/^\[/s/^listen *= *\"[^\"]*:\([0-9]*\)\".*/\1/p" "$HOME/.proxi/config.toml" 2>/dev/null)
base=http://127.0.0.1:${port:-7769}
for _ in $(seq 30); do
    curl -sf "$base/healthz" >/dev/null && break
    sleep 1
done
curl -sf "$base/healthz" >/dev/null || { echo "proxi did not become healthy at $base" >&2; exit 1; }
hash() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -c1-64; }
for path in / /index.js /style.css; do curl -sf "$base$path" | hash; done
'

hash() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -c1-64; }
expected=$(for file in web/index.html web/index.js web/style.css; do hash <"$file"; done)

finish() {
    if [ "$2" = "$expected" ]; then
        echo "$1: installed, healthy, web files match"
    else
        echo "$1: healthy, but the served web files differ from web/" >&2
        failed+=("$1")
    fi
}

if $install_here; then
    install -m 755 "$(binary_for "$local_target")" "$HOME/.local/bin/proxi.new"
    if served=$(bash -c "$install_script"); then
        finish "$local_name" "$served"
    else
        failed+=("$local_name")
    fi
fi

for i in ${remote[@]+"${!remote[@]}"}; do
    host=${remote[$i]}
    if ship "$host" "${remote_target[$i]}" && served=$(ssh "$host" "bash -s" <<<"$install_script"); then
        finish "$host" "$served"
    else
        echo "$host: install failed" >&2
        failed+=("$host")
    fi
done

if [ ${#failed[@]} -gt 0 ]; then
    echo "failed: ${failed[*]}" >&2
    exit 1
fi
