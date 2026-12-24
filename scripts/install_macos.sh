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
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
staged="$stage/term41.app"
backup="$stage/previous.app"
contents="$staged/Contents"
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
codesign --force --sign - "$staged"
codesign --verify --deep --strict "$staged"

rollback() {
    trap '' HUP INT TERM
    # Use the paths to tell which renames took effect even if a signal arrived
    # before the shell could record their success.
    if [ ! -e "$staged" ] && [ -d "$app" ]; then
        mv "$app" "$staged" || return 1
    fi
    if [ -d "$backup" ]; then
        [ ! -e "$app" ] && [ ! -L "$app" ] || return 1
        mv "$backup" "$app" || return 1
        "$register" -f "$app" || return 1
    fi
}

# Install the rollback handler before any rename that could leave a backup.
trap 'if rollback; then
    rm -rf "$stage"
else
    echo "Could not complete rollback. Kept staging directory: $stage" >&2
fi' EXIT
if [ -d "$app" ]; then mv "$app" "$backup"; fi
mv "$staged" "$app"
"$register" -f "$app"
trap 'rm -rf "$stage"' EXIT
