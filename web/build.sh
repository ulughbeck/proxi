#!/bin/sh
# Builds the dashboard: the browser module, the page, its stylesheet and the loader.
#
#   web/dist/                  (ignored by git) the files as they are served, each also as .gz and .br,
#                              and manifest.json with one line per file: path, sha256 and sizes
#   web/assets/generated.blood `assets.built()`, the same files in base64 for the admin package to embed
#
# The module's path holds the first 8 hex digits of its SHA-256, so a browser may keep it for good;
# the page names that path. Needs blood, zig (mise pins 0.17.1), a C compiler, gzip and shasum.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/.." && pwd)
dist=$here/dist
[ $# -eq 0 ] || { echo "usage: web/build.sh" >&2; exit 2; }

# The mise shim only answers inside a project that pins zig, so each candidate is tried.
found=""
for candidate in "${ZIG:-}" "$(command -v zig || true)" "$HOME/.local/share/mise/installs/zig/0.17.1/zig"; do
    if [ -n "$candidate" ] && "$candidate" version >/dev/null 2>&1; then found=$candidate; break; fi
done
[ -n "$found" ] || { echo "web/build.sh: zig not found; install zig 0.17.1 with mise or set ZIG" >&2; exit 1; }
ZIG=$found
export ZIG
heavy=$(command -v heavy || true)
# Built from pinned sources, so a machine needs none of its own. It is made again only when its script changed.
"$root/net/native/brotli.sh"
brotli=$root/net/vendor/bin/brotli

rm -rf "$dist"
mkdir -p "$dist"
# A failed build keeps the old output, so the directory is emptied first. The module is built for size:
# it draws a page a few times a second at most, and 189 KB of brotli loads faster than 270 KB.
(cd "$root" && BLOOD_CC="$here/zigbin/clang" BLOOD_WASM_LD="$here/zigbin/wasm-ld" \
    $heavy blood build web.wasm.root -o "$dist/dash.wasm" --emit cdylib --target wasm32-unknown-unknown --opt z)

sha() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }
size() { wc -c < "$1" | tr -d ' '; }
b64() { base64 < "$1" | tr -d '\n'; }

module="dash.$(sha "$dist/dash.wasm" | cut -c1-8).wasm"
mv "$dist/dash.wasm" "$dist/$module"
cp "$here/site/style.css" "$dist/style.css"
cp "$here/site/loader.js" "$dist/index.js"
sed "s|data-module=\"/dash.wasm\"|data-module=\"/$module\"|" "$here/site/index.html" > "$dist/index.html"
grep -q "data-module=\"/$module\"" "$dist/index.html" || { echo "web/build.sh: the page does not name its module" >&2; exit 1; }

manifest=$dist/manifest.json
generated=$here/assets/generated.blood
printf '{\n  "assets": [' > "$manifest"
printf '/// Written by the web build (web/build.sh). Do not edit.\nnamespace assets\n\npub fn built() -> Vec<Packed> {\n    [\n' > "$generated.new"
first=1
for entry in "index.html|/|text/html; charset=utf-8|false" "style.css|/style.css|text/css; charset=utf-8|false" \
    "index.js|/index.js|text/javascript; charset=utf-8|false" "$module|/$module|application/wasm|true"; do
    file=${entry%%|*}; rest=${entry#*|}
    path=${rest%%|*}; rest=${rest#*|}
    type=${rest%%|*}; hashed=${rest#*|}
    gzip -9 -n -c "$dist/$file" > "$dist/$file.gz"
    "$brotli" -q 11 -c "$dist/$file" > "$dist/$file.br"
    hash=$(sha "$dist/$file")
    [ $first = 1 ] || printf ',' >> "$manifest"
    first=0
    printf '\n    {"path": "%s", "sha256": "%s", "file": "%s", "content_type": "%s", "hashed": %s, "bytes": %s, "gzip": %s, "brotli": %s}' \
        "$path" "$hash" "$file" "$type" "$hashed" "$(size "$dist/$file")" "$(size "$dist/$file.gz")" "$(size "$dist/$file.br")" >> "$manifest"
    {
        printf '        Packed {\n            path: "%s"\n            mime: "%s"\n            hash: "%s"\n            hashed: %s\n' "$path" "$type" "$hash" "$hashed"
        printf '            plain: "%s"\n' "$(b64 "$dist/$file")"
        printf '            gzip: "%s"\n' "$(b64 "$dist/$file.gz")"
        printf '            brotli: "%s"\n        },\n' "$(b64 "$dist/$file.br")"
    } >> "$generated.new"
done
printf '\n  ]\n}\n' >> "$manifest"
printf '    ]\n}\n' >> "$generated.new"
mv "$generated.new" "$generated"
cat "$manifest"
