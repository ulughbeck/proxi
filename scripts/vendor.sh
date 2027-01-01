#!/usr/bin/env bash
# Builds what this machine links and runs before Blood compiles anything: BoringSSL, the decompressors and the brotli command.
set -euo pipefail
cd "$(dirname "$0")/.."
case "$(uname -sm)" in
    "Darwin arm64") target=darwin ;;
    "Linux x86_64") target=x86_64 ;;
    "Linux aarch64") target=aarch64 ;;
    *) echo "unsupported platform: $(uname -sm)" >&2; exit 1 ;;
esac
net/native/build.sh "$target"
net/native/brotli.sh
