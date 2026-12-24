#!/bin/sh
set -eu

[ "$(uname -s)" = Darwin ] || { echo "Run this installer on macOS." >&2; exit 1; }
root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
apps="$HOME/Applications"
app="$apps/term41.app"
register=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
if [ -e "$app" ] || [ -L "$app" ]; then
    if [ -L "$app" ] || [ ! -f "$app/Contents/Resources/term41-installed" ]; then
        echo "Refusing to replace an unmanaged application: $app" >&2
        exit 1
    fi
fi
if [ "${1:-}" = --uninstall ]; then
    if [ -d "$app" ]; then
        "$register" -u "$app"
        rm -rf "$app"
    fi
    exit 0
fi
bin=${1:-$(command -v term41 || true)}
[ -f "$bin" ] && [ -x "$bin" ] || { echo "Pass the path to the term41 executable." >&2; exit 1; }
mkdir -p "$apps"
stage=$(mktemp -d "$apps/.term41.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
contents="$stage/term41.app/Contents"
mkdir -p "$contents/MacOS" "$contents/Resources" "$stage/term41.iconset"
cp "$bin" "$contents/MacOS/term41"
xcrun swiftc "$root/scripts/macos_launcher.swift" -o "$contents/MacOS/launcher"
cp "$root/resources/Info.plist" "$contents/Info.plist"
for size in 16 32 128 256 512; do
    base="$stage/term41.iconset/icon_${size}x${size}"
    sips -z "$size" "$size" "$root/resources/icon.png" --out "$base.png" >/dev/null
    double=$((2 * size))
    sips -z "$double" "$double" "$root/resources/icon.png" --out "$base@2x.png" >/dev/null
done
iconutil -c icns "$stage/term41.iconset" -o "$contents/Resources/term41.icns"
touch "$contents/Resources/term41-installed"
# The terminal is a second executable. Sign it before sealing the outer app.
codesign --force --sign - "$contents/MacOS/term41"
codesign --force --sign - "$stage/term41.app"
codesign --verify --deep --strict "$stage/term41.app"
if [ -d "$app" ]; then mv "$app" "$stage/previous.app"; fi
if mv "$stage/term41.app" "$app" && "$register" -f "$app"; then
    exit 0
fi
# Keep the old copy available even if the rollback itself fails.
trap - EXIT
if [ -d "$app" ]; then mv "$app" "$stage/failed.app"; fi
if [ -d "$stage/previous.app" ]; then
    mv "$stage/previous.app" "$app"
    "$register" -f "$app"
fi
rm -rf "$stage"
exit 1
