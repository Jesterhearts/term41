#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

executable="$scratch/version=1%2 with space/term41"
mkdir -p "$(dirname "$executable")"
export TERM41_LAUNCH_MARKER="$scratch/launched"
cat > "$executable" <<'EOF'
#!/bin/sh
printf '%s\n' "$0" > "$TERM41_LAUNCH_MARKER"
EOF
chmod +x "$executable"

export XDG_DATA_HOME="$scratch/data"
installer="$root/scripts/install_desktop_assets.sh"
sh "$installer" --exec-path "$executable"
for id in com.jesterhearts.term41 term41; do
    gio launch "$XDG_DATA_HOME/applications/$id.desktop"
    for _attempt in 1 2 3 4 5; do
        if [ -s "$TERM41_LAUNCH_MARKER" ]; then
            break
        fi
        sleep 1
    done
    test "$(cat "$TERM41_LAUNCH_MARKER")" = "$executable"
    rm "$TERM41_LAUNCH_MARKER"
done

svg=icons/hicolor/scalable/apps/term41.svg
png=icons/hicolor/128x128/apps/term41.png
printf 'previous SVG\n' > "$XDG_DATA_HOME/$svg"
printf 'previous PNG\n' > "$XDG_DATA_HOME/$png"
for file in "applications/com.jesterhearts.term41.desktop" "applications/term41.desktop" "$svg" "$png"; do
    cp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
done

mkdir "$scratch/bin"
export TERM41_REAL_INSTALL
TERM41_REAL_INSTALL=$(command -v install)
cat > "$scratch/bin/install" <<'EOF'
#!/usr/bin/env sh
for arg do
    case "$arg" in
        */resources/icon.png) exit 1 ;;
    esac
done
exec "$TERM41_REAL_INSTALL" "$@"
EOF
chmod +x "$scratch/bin/install"
if PATH="$scratch/bin:$PATH" sh "$installer" --exec '/bin/true'; then
    echo 'The installer accepted a failed second icon copy' >&2
    exit 1
fi
for file in "applications/com.jesterhearts.term41.desktop" "applications/term41.desktop" "$svg" "$png"; do
    cmp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
done

mkdir "$scratch/rename-bin"
export TERM41_REAL_MV
TERM41_REAL_MV=$(command -v mv)
cat > "$scratch/rename-bin/mv" <<'EOF'
#!/usr/bin/env sh
case "${3-}:${4-}" in
    */icon:*/128x128/apps/term41.png) exit 1 ;;
esac
exec "$TERM41_REAL_MV" "$@"
EOF
chmod +x "$scratch/rename-bin/mv"
if PATH="$scratch/rename-bin:$PATH" sh "$installer" --exec '/bin/true'; then
    echo 'The installer accepted a failed second icon replacement' >&2
    exit 1
fi
for file in "applications/com.jesterhearts.term41.desktop" "applications/term41.desktop" "$svg" "$png"; do
    cmp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
done

for data in "$XDG_DATA_HOME" "$scratch/fresh"; do
    if sh "$installer" --data-home "$data" --exec '/bin/true %Z'; then
        echo 'The installer accepted an invalid field code' >&2
        exit 1
    fi
done
for file in "applications/com.jesterhearts.term41.desktop" "applications/term41.desktop" "$svg" "$png"; do
    cmp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
    test ! -e "$scratch/fresh/$file"
done

export TERM41_RENAME_READY="$scratch/rename-ready" TERM41_RENAME_RELEASE="$scratch/rename-release"
mkfifo "$TERM41_RENAME_READY" "$TERM41_RENAME_RELEASE"
cat > "$scratch/rename-bin/mv" <<'EOF'
#!/usr/bin/env sh
case "${3-}:${4-}" in
    */term41.desktop:*/applications/term41.desktop)
        printf 'ready\n' > "$TERM41_RENAME_READY"
        read -r _ < "$TERM41_RENAME_RELEASE"
        exit 1
        ;;
esac
exec "$TERM41_REAL_MV" "$@"
EOF
PATH="$scratch/rename-bin:$PATH" timeout 10 sh "$installer" --exec '/bin/false' &
failed_install=$!
timeout 5 cat "$TERM41_RENAME_READY"
if flock -n "$XDG_DATA_HOME" true; then
    echo 'The paused installer does not own the transaction lock' >&2
    exit 1
fi
timeout 10 sh "$installer" --exec '/bin/true' &
successful_install=$!
printf 'release\n' > "$TERM41_RENAME_RELEASE"
if wait "$failed_install"; then
    echo 'The paused installer accepted a failed final rename' >&2
    exit 1
fi
wait "$successful_install"
for id in com.jesterhearts.term41 term41; do
    grep -Fx 'Exec=/bin/true' "$XDG_DATA_HOME/applications/$id.desktop"
done
