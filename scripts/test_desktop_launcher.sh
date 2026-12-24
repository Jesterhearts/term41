#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/term41-desktop-test.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT

executable="$scratch/version=1%2 with space/term41"
mkdir -p "$(dirname "$executable")"
export TERM41_LAUNCH_MARKER="$scratch/launched"
cat > "$executable" <<'EOF'
#!/bin/sh
printf '%s\n' "$0" "$@" > "$TERM41_LAUNCH_MARKER"
EOF
chmod +x "$executable"

export XDG_DATA_HOME="$scratch/data"
installer="$root/scripts/install_desktop_assets.sh"
check_launchers() {
    executable_path=$1
    shift
    for id in com.jesterhearts.term41 term41; do
        gio launch "$XDG_DATA_HOME/applications/$id.desktop" "$@"
        for _attempt in 1 2 3 4 5; do
            if [ -s "$TERM41_LAUNCH_MARKER" ]; then
                break
            fi
            sleep 1
        done
        test "$(cat "$TERM41_LAUNCH_MARKER")" = "$(printf '%s\n' "$executable_path" --terminal-uri "$@")"
        rm "$TERM41_LAUNCH_MARKER"
    done
}

installer_path="$scratch/installer-path"
cargo_root="$scratch/custom install root=1%2"
cargo_home="$scratch/custom cargo home"
fixture_home="$scratch/home"
mkdir -p "$installer_path" "$cargo_root/bin" "$cargo_home/bin" "$fixture_home/.cargo/bin"
export HOME="$fixture_home"
export XDG_CONFIG_HOME="$scratch/config" XDG_CACHE_HOME="$scratch/cache"
for tool in awk cat chmod cp dirname install ln mkdir mktemp mv rm sha256sum sh; do
    ln -s "$(command -v "$tool")" "$installer_path/$tool"
done
export TERM41_REAL_FLOCK
TERM41_REAL_FLOCK=$(command -v flock)
cat > "$installer_path/flock" <<'EOF'
#!/bin/sh
[ "$1" = -x ] && [ -f "/proc/self/fd/$2" ] || exit 1
awk '$1 == "flags:" && $2 ~ /[12]$/ { writable = 1 } END { exit !writable }' \
    "/proc/self/fdinfo/$2" || exit 1
exec "$TERM41_REAL_FLOCK" "$@"
EOF
chmod +x "$installer_path/flock"
for bin in "$cargo_root/bin" "$cargo_home/bin" "$fixture_home/.cargo/bin"; do
    cp "$executable" "$bin/term41"
done

install_with_cargo_paths() {
    PATH="$installer_path" HOME="$fixture_home" CARGO_INSTALL_ROOT="$cargo_root" CARGO_HOME="$cargo_home" \
        sh "$installer" "$@"
}

install_with_cargo_paths
check_launchers "$cargo_root/bin/term41"

cp "$executable" "$installer_path/term41"
install_with_cargo_paths
for id in com.jesterhearts.term41 term41; do
    desktop="$XDG_DATA_HOME/applications/$id.desktop"
    grep -Fx "Exec=\"$installer_path/term41\" --terminal-uri %u" "$desktop"
    grep -Fx 'Categories=System;TerminalEmulator;' "$desktop"
    grep -Fx 'Keywords=terminal;shell;pty;' "$desktop"
    grep -Fx 'MimeType=x-scheme-handler/terminal;application/x-terminal-emulator;' "$desktop"
done
check_launchers "$installer_path/term41"
check_launchers "$installer_path/term41" 'terminal:///tmp/two%20words'

install_with_cargo_paths --exec 'true --literal-argument'
for id in com.jesterhearts.term41 term41; do
    grep -Fx 'Exec=true --literal-argument' "$XDG_DATA_HOME/applications/$id.desktop"
done
install_with_cargo_paths --exec-path "$executable"
check_launchers "$executable"
check_launchers "$executable" 'terminal:///tmp/two%20words'

bare_dir="$scratch/invocation directory"
bare_name=term41-off-path
mkdir "$bare_dir"
cp "$executable" "$bare_dir/$bare_name"
(
    cd "$bare_dir"
    install_with_cargo_paths --exec-path "$bare_name"
)
check_launchers "$bare_dir/$bare_name"

rm "$installer_path/term41" "$cargo_root/bin/term41"
mkdir "$cargo_root/bin/term41"
install_with_cargo_paths
check_launchers "$cargo_home/bin/term41"

chmod -x "$cargo_home/bin/term41"
install_with_cargo_paths
check_launchers "$fixture_home/.cargo/bin/term41"

fallback_repo="$scratch/fallback-repo"
mkdir -p "$fallback_repo/scripts"
ln -s "$root/resources" "$fallback_repo/resources"
ln -s "$installer" "$fallback_repo/scripts/install_desktop_assets.sh"
if PATH="$installer_path" HOME="$fallback_repo" CARGO_INSTALL_ROOT='' CARGO_HOME='' \
    sh "$fallback_repo/scripts/install_desktop_assets.sh" 2>"$scratch/missing-binary"; then
    echo 'The installer accepted a missing executable' >&2
    exit 1
fi
grep -F 'could not find term41' "$scratch/missing-binary"
check_launchers "$fixture_home/.cargo/bin/term41"

svg=icons/hicolor/scalable/apps/term41.svg
png=icons/hicolor/128x128/apps/term41.png
desktop=applications/com.jesterhearts.term41.desktop
legacy=applications/term41.desktop
ownership=.term41-desktop-assets.v1
lock_name=.term41-desktop-assets.lock
(
    unsafe_data="$scratch/unsafe-lock"
    mkdir "$unsafe_data"
    lock="$unsafe_data/$lock_name"
    target="$scratch/lock-target"
    reject_lock() {
        if install_with_cargo_paths --data-home "$unsafe_data" --exec '/bin/true'; then
            echo "The installer accepted an unsafe lock path: $lock" >&2
            exit 1
        fi
        test ! -e "$unsafe_data/applications"
        test ! -e "$unsafe_data/icons"
    }

    ln -s "$target" "$lock"
    reject_lock
    test -L "$lock"
    test ! -e "$target"
    printf 'untouched\n' > "$target"
    reject_lock
    test -L "$lock"
    grep -Fx 'untouched' "$target"
    rm "$lock"

    mkdir "$lock"
    reject_lock
    test -d "$lock"
    rmdir "$lock"

    mkfifo "$lock"
    reject_lock
    test -p "$lock"
)
(
    cd "$scratch"
    relative_data=relative-data
    fallback="$fixture_home/.local/share"

    XDG_DATA_HOME="$relative_data" install_with_cargo_paths --exec '/bin/true'
    test ! -e "$relative_data"
    for file in applications/com.jesterhearts.term41.desktop applications/term41.desktop "$svg" "$png"; do
        test -f "$fallback/$file"
    done

    if install_with_cargo_paths --data-home '' --uninstall; then
        echo 'The installer accepted an empty uninstall directory' >&2
        exit 1
    fi
    for file in applications/com.jesterhearts.term41.desktop applications/term41.desktop "$svg" "$png"; do
        test -f "$fallback/$file"
    done

    install_with_cargo_paths --data-home "$relative_data" --exec '/bin/true'
    fallback_lock="$fallback/$lock_name"
    lock_inode=$(stat -c '%d:%i' "$fallback_lock")
    printf 'keep lock contents\n' > "$fallback_lock"
    XDG_DATA_HOME="$relative_data" install_with_cargo_paths --uninstall
    test "$(stat -c '%d:%i' "$fallback_lock")" = "$lock_inode"
    grep -Fx 'keep lock contents' "$fallback_lock"
    for file in applications/com.jesterhearts.term41.desktop applications/term41.desktop "$svg" "$png"; do
        test ! -e "$fallback/$file"
        test -f "$relative_data/$file"
    done

    install_with_cargo_paths --data-home "$relative_data" --uninstall
    for file in applications/com.jesterhearts.term41.desktop applications/term41.desktop "$svg" "$png"; do
        test ! -e "$relative_data/$file"
    done
)
(
    plain_data="$scratch/newline-data"
    newline_data="$plain_data
"
    install_with_cargo_paths --data-home "$plain_data" --exec '/bin/true'
    XDG_DATA_HOME="$newline_data" install_with_cargo_paths --exec '/bin/true'
    for file in applications/com.jesterhearts.term41.desktop applications/term41.desktop "$svg" "$png"; do
        test -f "$newline_data/$file"
    done

    XDG_DATA_HOME="$newline_data" install_with_cargo_paths --uninstall
    for file in applications/com.jesterhearts.term41.desktop applications/term41.desktop "$svg" "$png"; do
        test ! -e "$newline_data/$file"
        test -f "$plain_data/$file"
    done
)
(
    # Old installers wrote these exact bytes without recording ownership.
    for conflict in "$desktop" "$legacy" "$svg" "$png"; do
        legacy_data="$scratch/legacy-data"
        mkdir -p "$legacy_data/$(dirname "$conflict")"
        cp "$XDG_DATA_HOME/$conflict" "$legacy_data/$conflict"
        if install_with_cargo_paths --data-home "$legacy_data" --exec '/bin/true' \
            2>"$scratch/legacy-conflict"; then
            echo "The installer replaced an untracked asset: $conflict" >&2
            exit 1
        fi
        grep -F "will not replace unowned or modified file: $legacy_data/$conflict" "$scratch/legacy-conflict"
        test ! -e "$legacy_data/$ownership"
        for file in "$desktop" "$legacy" "$svg" "$png"; do
            if [ "$file" != "$conflict" ]; then
                test ! -e "$legacy_data/$file"
            fi
        done
        install_with_cargo_paths --data-home "$legacy_data" --uninstall
        cmp "$XDG_DATA_HOME/$conflict" "$legacy_data/$conflict"
        rm "$legacy_data/$conflict"
    done
)
(
    modified_data="$scratch/modified-data"
    install_with_cargo_paths --data-home "$modified_data" --exec '/bin/true'
    printf '%s\n' 'X-Local-Edit=true' >> "$modified_data/$desktop"
    printf '%s\n' 'custom SVG' > "$modified_data/$svg"
    mv "$modified_data/$png" "$scratch/replacement.png"
    ln -s "$scratch/replacement.png" "$modified_data/$png"
    for file in "$desktop" "$legacy" "$svg" "$ownership"; do
        cp "$modified_data/$file" "$modified_data/$file.before"
    done
    if install_with_cargo_paths --data-home "$modified_data" --exec '/bin/false'; then
        echo 'The installer accepted a modified launcher' >&2
        exit 1
    fi
    for file in "$desktop" "$legacy" "$svg" "$ownership"; do
        cmp "$modified_data/$file" "$modified_data/$file.before"
    done
    rm "$modified_data/$desktop"
    if install_with_cargo_paths --data-home "$modified_data" --exec '/bin/false'; then
        echo 'The installer accepted a modified icon' >&2
        exit 1
    fi
    test ! -e "$modified_data/$desktop"
    rm "$modified_data/$svg"
    if install_with_cargo_paths --data-home "$modified_data" --exec '/bin/false'; then
        echo 'The installer accepted a replacement icon symlink' >&2
        exit 1
    fi
    test -L "$modified_data/$png"
    cp "$modified_data/$svg.before" "$modified_data/$svg"
    mv "$modified_data/$desktop.before" "$modified_data/$desktop"
    install_with_cargo_paths --data-home "$modified_data" --uninstall
    grep -Fx 'X-Local-Edit=true' "$modified_data/$desktop"
    cmp "$modified_data/$svg" "$modified_data/$svg.before"
    test -L "$modified_data/$png"
    cmp "$root/resources/icon.png" "$scratch/replacement.png"
    test ! -e "$modified_data/$legacy"
    test ! -e "$modified_data/$ownership"
)
(
    fifo_data="$scratch/fifo-asset"
    fifo="$fifo_data/$png"
    mkdir -p "$(dirname "$fifo")"
    mkfifo "$fifo"
    status=0
    timeout --kill-after=1 5 env PATH="$installer_path" sh "$installer" --data-home "$fifo_data" --exec '/bin/true' \
        > "$scratch/fifo-output" 2>&1 || status=$?
    test "$status" -eq 1
    grep -F "will not replace unowned or modified file: $fifo" "$scratch/fifo-output"
    test -p "$fifo"
    test ! -e "$fifo_data/$svg"
    flock -n "$fifo_data/$lock_name" true
)
for file in "$desktop" "$legacy" "$svg" "$png" "$ownership"; do
    cp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
done

upgrade_repo="$scratch/upgrade-repo"
mkdir -p "$upgrade_repo/scripts" "$upgrade_repo/resources"
ln -s "$installer" "$upgrade_repo/scripts/install_desktop_assets.sh"
upgrade_installer="$upgrade_repo/scripts/install_desktop_assets.sh"
printf 'new SVG\n' > "$upgrade_repo/resources/icon.svg"
printf 'new PNG\n' > "$upgrade_repo/resources/icon.png"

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
if PATH="$scratch/bin:$installer_path" sh "$upgrade_installer" --exec '/bin/true'; then
    echo 'The installer accepted a failed second icon copy' >&2
    exit 1
fi
for file in "$desktop" "$legacy" "$svg" "$png" "$ownership"; do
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
if PATH="$scratch/rename-bin:$installer_path" sh "$upgrade_installer" --exec '/bin/true'; then
    echo 'The installer accepted a failed second icon replacement' >&2
    exit 1
fi
for file in "$desktop" "$legacy" "$svg" "$png" "$ownership"; do
    cmp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
done

cat > "$scratch/rename-bin/mv" <<'EOF'
#!/usr/bin/env sh
case "${3-}:${4-}" in
    */record:*/.term41-desktop-assets.v1) exit 1 ;;
esac
exec "$TERM41_REAL_MV" "$@"
EOF
if PATH="$scratch/rename-bin:$installer_path" sh "$upgrade_installer" --exec '/bin/true'; then
    echo 'The installer accepted a failed ownership record replacement' >&2
    exit 1
fi
for file in "$desktop" "$legacy" "$svg" "$png" "$ownership"; do
    cmp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
done

if command -v desktop-file-validate >/dev/null 2>&1; then
    ln -s "$(command -v desktop-file-validate)" "$installer_path/desktop-file-validate"
    for data in "$XDG_DATA_HOME" "$scratch/fresh"; do
        if install_with_cargo_paths --data-home "$data" --exec '/bin/true %Z'; then
            echo 'The installer accepted an invalid field code' >&2
            exit 1
        fi
    done
    for file in "$desktop" "$legacy" "$svg" "$png" "$ownership"; do
        cmp "$XDG_DATA_HOME/$file" "$XDG_DATA_HOME/$file.previous"
        test ! -e "$scratch/fresh/$file"
    done
else
    echo 'Skipping invalid field code checks: desktop-file-validate is unavailable.' >&2
fi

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
timeout --kill-after=1 10 env PATH="$scratch/rename-bin:$installer_path" sh "$installer" --exec '/bin/false' &
failed_install=$!
timeout 5 cat "$TERM41_RENAME_READY"
lock_status=0
(exec 9<> "$XDG_DATA_HOME/$lock_name"; flock -n -x -E 73 9) || lock_status=$?
if [ "$lock_status" -ne 73 ]; then
    echo 'The paused installer does not own the transaction lock' >&2
    exit 1
fi
timeout --kill-after=1 10 env PATH="$installer_path" sh "$installer" --exec '/bin/true' &
successful_install=$!
if ! timeout --kill-after=1 5 sh -c 'printf "release\n" > "$TERM41_RENAME_RELEASE"'; then
    echo 'Could not release the paused installer' >&2
    wait "$failed_install" || :
    wait "$successful_install" || :
    exit 1
fi
failed_status=0
wait "$failed_install" || failed_status=$?
wait "$successful_install"
if [ "$failed_status" -ne 1 ]; then
    echo "The paused installer returned $failed_status after the failed final rename (expected 1)" >&2
    exit 1
fi
for id in com.jesterhearts.term41 term41; do
    grep -Fx 'Exec=/bin/true' "$XDG_DATA_HOME/applications/$id.desktop"
done
PATH="$installer_path" sh "$upgrade_installer" --exec '/bin/false'
cmp "$upgrade_repo/resources/icon.svg" "$XDG_DATA_HOME/$svg"
cmp "$upgrade_repo/resources/icon.png" "$XDG_DATA_HOME/$png"
install_with_cargo_paths --uninstall
for file in "$desktop" "$legacy" "$svg" "$png" "$ownership"; do
    test ! -e "$XDG_DATA_HOME/$file"
done
