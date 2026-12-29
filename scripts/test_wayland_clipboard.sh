#!/usr/bin/env sh
set -eu

work=$(mktemp -d)
inherited_profile="$work/inherited-profile"
sentinel="$inherited_profile/data/startup_background_.png"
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
    if [ "$(cat "$sentinel" 2>/dev/null)" != 'legacy background' ]; then
        echo 'Term41 changed the inherited profile startup background' >&2
        rm -rf -- "$work"
        exit 1
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

mkdir -p "$inherited_profile/data"
printf 'legacy background' > "$sentinel"
# Use a fixture instead of the caller's profile to catch isolation regressions.
export TERM41_PROFILE_DIR="$inherited_profile"
unset TERM41_PROFILE_DIR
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
# Explicit commands bypass launch forwarding. Use a default shell that keeps
# both windows alive until the compositor tree has been checked.
cat > "$work/report-grid" <<'EOF'
#!/bin/sh
set -eu
cd "$TERM41_TEST_GRID_DIR"
stty size > initial-size.tmp
mv initial-size.tmp initial-size
sleep 1
stty size > settled-size.tmp
mv settled-size.tmp settled-size
exec cat > /dev/null
EOF
chmod +x "$work/report-grid"
export SHELL="$work/report-grid"
TERM41_TEST_GRID_DIR="$work" "$term41" > "$work/term41.log" 2>&1 &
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
    dir=$1
    mode=$2
    attempt=0
    while [ ! -f "$dir/settled-size" ] && [ "$attempt" -lt 50 ]; do
        attempt=$((attempt + 1))
        sleep 0.1
    done
    if [ ! -f "$dir/settled-size" ]; then
        echo "Timed out waiting for a settled PTY size in $dir" >&2
        cat "$work/term41.log" >&2
        exit 1
    fi
    if ! valid_grid_size "$dir/initial-size" || ! valid_grid_size "$dir/settled-size"; then
        echo "Invalid PTY sizes in $dir" >&2
        cat "$dir/initial-size" "$dir/settled-size" "$work/term41.log" >&2
        exit 1
    fi
    initial=$(cat "$dir/initial-size")
    settled=$(cat "$dir/settled-size")
    if [ "$initial" = "24 80" ] || [ "$settled" = "24 80" ]; then
        echo "Expected tiled Wayland PTY size instead of default 24 80 in $dir" >&2
        cat "$dir/initial-size" "$dir/settled-size" "$work/term41.log" >&2
        exit 1
    fi
    if [ "$mode" = exact ] && [ "$initial" != "$settled" ]; then
        echo "Inconsistent PTY sizes in $dir" >&2
        cat "$dir/initial-size" "$dir/settled-size" "$work/term41.log" >&2
        exit 1
    fi
}
# Cold start does not block shell launch on background system font discovery, so
# a tiled window can resize once after system fonts load. Both sizes must still
# reflect Sway's tiled configure rather than the unconfigured 24 80 default.
check_grid "$work" tiled
if [ ! -d "$work/state/term41/logs" ]; then
    echo 'Term41 did not create its isolated log directory' >&2
    cat "$work/term41.log" >&2
    exit 1
fi
mkdir "$work/forwarded"
TERM41_TEST_GRID_DIR="$work/forwarded" timeout 15 "$term41"
# Forwarded launches reuse the host's cached font discovery, so the tiled grid
# must already match its settled size when the child starts.
check_grid "$work/forwarded" exact
swaymsg -t get_tree -r | jq -e --argjson pid "$terminal" --arg app_id "$expected_app_id" \
    '[.. | objects | select(.pid == $pid and .app_id != null) | .app_id] == [$app_id, $app_id]' >/dev/null
