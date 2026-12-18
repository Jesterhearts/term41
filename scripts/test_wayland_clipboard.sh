#!/usr/bin/env sh
set -eu

work=$(mktemp -d)
pid=
terminal=
cleanup() {
    if [ -n "$terminal" ]; then
        kill "$terminal" 2>/dev/null || true
        wait "$terminal" 2>/dev/null || true
    fi
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

export XDG_RUNTIME_DIR="$work" XDG_STATE_HOME="$work/state"
export WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET SWAYSOCK
printf 'xwayland disable\n' > "$work/sway.conf"

if [ "$(id -u)" -eq 0 ]; then
    chown nobody:nogroup "$work"
    setpriv --reuid=nobody --regid=nogroup --clear-groups \
        sway -c "$work/sway.conf" > "$work/sway.log" 2>&1 &
else
    sway -c "$work/sway.conf" > "$work/sway.log" 2>&1 &
fi
pid=$!

attempt=0
while :; do
    for socket in "$work"/wayland-*; do
        if [ -S "$socket" ]; then
            WAYLAND_DISPLAY=${socket##*/}
            export WAYLAND_DISPLAY
            break 2
        fi
    done
    attempt=$((attempt + 1))
    if [ "$attempt" -ge 50 ] || ! kill -0 "$pid" 2>/dev/null; then
        cat "$work/sway.log" >&2
        exit 1
    fi
    sleep 0.1
done

TERM41_TEST_ISOLATED_CLIPBOARD=1 WAYLAND_DEBUG=client \
    cargo test --locked -p term41 --no-default-features \
    --features wayland-data-control --test worker_processes \
    clipboard_worker_ -- --ignored --nocapture \
    > "$work/clipboard.log" 2>&1 || {
    cat "$work/clipboard.log" >&2
    exit 1
}
if ! grep -q '^test result: ok\. 2 passed; 0 failed; 0 ignored;' "$work/clipboard.log" ||
   ! grep -E 'wl_registry.*\.bind\(.*"zwlr_data_control_manager_v1"' "$work/clipboard.log"; then
    cat "$work/clipboard.log" >&2
    exit 1
fi

export XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data"
mkdir -p "$XDG_CONFIG_HOME/term41"
cargo build --locked -p term41 --no-default-features --features wayland-data-control
term41="${CARGO_TARGET_DIR:-target}/debug/term41"
sh scripts/install_desktop_assets.sh --exec-path "$(realpath "$term41")"
# The command running inside each PTY expands its own output directory.
# shellcheck disable=SC2016
report_grid='
    stty size > "$1/initial-size.tmp" && mv "$1/initial-size.tmp" "$1/initial-size" || exit 1
    sleep 1
    stty size > "$1/settled-size.tmp" && mv "$1/settled-size.tmp" "$1/settled-size"
'
"$term41" -- /bin/sh -c "$report_grid" sh "$work" > "$work/term41.log" 2>&1 &
terminal=$!
SWAYSOCK=$(find "$work" -name 'sway-ipc.*.sock' -print -quit)
export SWAYSOCK
expected_app_id=com.jesterhearts.term41
app_id=
attempt=0
while [ -z "$app_id" ] && [ "$attempt" -lt 50 ]; do
    app_id=$(swaymsg -t get_tree -r | jq -r --argjson pid "$terminal" \
        '.. | objects | select(.pid == $pid and .app_id != null) | .app_id')
    attempt=$((attempt + 1))
    [ -n "$app_id" ] || sleep 0.1
done
if [ "$app_id" != "$expected_app_id" ]; then
    printf 'Expected Wayland app ID %s, got %s\n' "$expected_app_id" "${app_id:-<none>}" >&2
    exit 1
fi
test -f "$XDG_DATA_HOME/applications/$expected_app_id.desktop"

valid_grid_size() {
    awk '
        NR == 1 && NF == 2 && $1 ~ /^[0-9]+$/ && $2 ~ /^[0-9]+$/ && $1 > 0 && $2 > 0 {
            valid = 1
        }
        END { exit !(NR == 1 && valid) }
    ' "$1"
}

check_grid() {
    attempt=0
    while [ ! -f "$1/settled-size" ] && [ "$attempt" -lt 50 ]; do
        attempt=$((attempt + 1))
        sleep 0.1
    done
    if [ ! -f "$1/settled-size" ]; then
        echo "Timed out waiting for a settled PTY size in $1" >&2
        cat "$work/term41.log" >&2
        exit 1
    fi
    if ! valid_grid_size "$1/initial-size" || ! valid_grid_size "$1/settled-size" ||
        ! cmp "$1/initial-size" "$1/settled-size"; then
        echo "Invalid or inconsistent PTY sizes in $1" >&2
        cat "$1/initial-size" "$1/settled-size" "$work/term41.log" >&2
        exit 1
    fi
}
check_grid "$work"
if [ ! -d "$work/state/term41/logs" ]; then
    echo 'Term41 did not create its isolated log directory' >&2
    cat "$work/term41.log" >&2
    exit 1
fi
mkdir "$work/forwarded"
timeout 15 "$term41" -- /bin/sh -c "$report_grid" sh "$work/forwarded"
check_grid "$work/forwarded"
swaymsg -t get_tree -r | jq -e --argjson pid "$terminal" --arg app_id "$expected_app_id" \
    '[.. | objects | select(.pid == $pid and .app_id != null) | .app_id] == [$app_id, $app_id]' >/dev/null
