#!/bin/sh
set -eu

[ "$(uname -s)" = Darwin ] || {
    echo "Run this installer on macOS." >&2
    exit 1
}
root=$(CDPATH='' cd "$(dirname "$0")/.." && pwd)
apps="$HOME/Applications"
app="$apps/term41.app"
register=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
check_ownership() {
    if [ ! -e "$app" ] && [ ! -L "$app" ]; then return; fi
    if [ -L "$app" ] || [ ! -f "$app/Contents/Resources/term41-installed" ]; then
        echo "Refusing to replace an unmanaged application: $app" >&2
        exit 1
    fi
}

if [ "${1:-}" = --uninstall ] && [ ! -d "$apps" ]; then exit 0; fi
mkdir -p "$apps"
lock="$apps/.term41-install.lock"
if ! mkdir "$lock"; then
    echo "Could not acquire the term41 installer lock: $lock" >&2
    exit 1
fi
stage=
needs_rollback=false
# shellcheck disable=SC2329 # Called by the EXIT trap.
cleanup() {
    trap '' HUP INT TERM
    if [ "$needs_rollback" = true ] && ! rollback; then
        echo "Could not complete rollback. Kept staging directory: $stage" >&2
    elif [ -n "$stage" ]; then
        rm -rf "$stage" || echo "Could not remove staging directory: $stage" >&2
    fi
    rmdir "$lock"
}
trap 'cleanup' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

check_ownership
if [ "${1:-}" = --uninstall ]; then
    if [ -d "$app" ]; then
        "$register" -u "$app"
        rm -rf "$app"
    fi
    exit 0
fi
bin=${1:-$(command -v term41 || true)}
[ -f "$bin" ] && [ -x "$bin" ] || {
    echo "Pass the path to the term41 executable." >&2
    exit 1
}
stage=$(mktemp -d "$apps/.term41.XXXXXXXX")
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

# Signing can take time, and the lock only covers cooperating installers.
check_ownership
needs_rollback=true
if [ -d "$app" ]; then mv "$app" "$backup"; fi
mv "$staged" "$app"
"$register" -f "$app"
needs_rollback=false
