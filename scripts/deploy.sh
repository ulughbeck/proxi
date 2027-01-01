#!/usr/bin/env bash
# Builds proxi once per platform and installs it on this machine and on each ssh host given as an argument or in
# PROXI_DEPLOY_HOSTS. Every machine must already run proxi as the `proxi` launchd or systemd user service, with its
# binary at ~/.local/bin/proxi and its home at ~/.proxi. The binary it replaces stays beside it as proxi.old. Written for the bash 3.2 that macOS ships.
set -euo pipefail
cd "$(dirname "$0")/.."

hosts=("$@")
if [ $# -eq 0 ] && [ -n "${PROXI_DEPLOY_HOSTS:-}" ]; then
    read -ra hosts <<<"$PROXI_DEPLOY_HOSTS"
fi

target_for() {
    case "$1" in
        "Darwin arm64") echo macos-arm64 ;;
        "Linux x86_64") echo linux-x64 ;;
        "Linux aarch64") echo linux-arm64 ;;
        *) echo "unsupported platform: $1" >&2; return 1 ;;
    esac
}

# BoringSSL's build needs the Apple SDK for a Darwin target, so only a Mac can build one. Elsewhere, each Mac host
# builds its own binary from a copy of this tree.
here_builds() {
    [ "$1" != macos-arm64 ] || [ "$(uname -s)" = Darwin ]
}

# Puts a host's new binary at ~/.local/bin/proxi.new there, copied from this machine's build or built on the host.
ship() {
    if here_builds "$2"; then
        scp -q "target/$2/proxi" "$1:.local/bin/proxi.new"
        return
    fi
    echo "building on $1"
    rsync -a --delete --exclude /target --exclude /.proxi --exclude /.blood --exclude /.git \
        --exclude /net/vendor --exclude /mise.local.toml ./ "$1:.cache/proxi-deploy/"
    # A non-interactive ssh shell may not have mise on its PATH.
    ssh "$1" 'export PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
        cd .cache/proxi-deploy && mise trust -q && mise run build &&
        install -m 755 target/macos-arm64/proxi "$HOME/.local/bin/proxi.new"'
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
    if here_builds "$target"; then
        echo "building $target"
        bash scripts/build.sh "$target" >/dev/null
    fi
done

# The dashboard's files as "hash path" lines, as the web build recorded them.
expected=$(sed -n 's/.*"path": "\([^"]*\)".*"sha256": "\([^"]*\)".*/\2 \1/p' web/dist/manifest.json)
paths=$(cut -d' ' -f2 <<<"$expected" | tr '\n' ' ')

# Runs on each machine after ~/.local/bin/proxi.new arrives: swaps it in, restarts the service, waits for health, and
# prints the hashes of the web files the gateway serves. The replaced binary stays as ~/.local/bin/proxi.old.
install_script="paths='$paths'"'
set -eu
bin=$HOME/.local/bin/proxi
# Installing the same binary again must not push out the one that worked before it.
if [ -e "$bin" ] && ! cmp -s "$bin.new" "$bin"; then ln -f "$bin" "$bin.old"; fi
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
curl -sf "$base/healthz" >/dev/null || { echo "proxi did not become healthy at $base; the binary before it is $bin.old" >&2; exit 1; }
hash() { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi | cut -c1-64; }
for path in $paths; do echo "$(curl -sf "$base$path" | hash) $path"; done
'

finish() {
    if [ "$2" = "$expected" ]; then
        echo "$1: installed, healthy, web files match"
    else
        echo "$1: healthy, but the served web files differ from web/dist" >&2
        failed+=("$1")
    fi
}

if $install_here; then
    install -m 755 "target/$local_target/proxi" "$HOME/.local/bin/proxi.new"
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
