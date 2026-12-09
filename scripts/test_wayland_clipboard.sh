#!/usr/bin/env sh
set -eu

work=$(mktemp -d)
pid=
cleanup() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT

export XDG_RUNTIME_DIR="$work"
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

WAYLAND_DEBUG=client cargo test --locked -p term41 --no-default-features \
    --features wayland-data-control --test worker_processes \
    clipboard_worker_answers_ping_and_exits_on_input_close -- --ignored --nocapture \
    > "$work/clipboard.log" 2>&1 || {
    cat "$work/clipboard.log" >&2
    exit 1
}
if ! grep -E 'wl_registry.*\.bind\(.*"zwlr_data_control_manager_v1"' "$work/clipboard.log"; then
    cat "$work/clipboard.log" >&2
    exit 1
fi
