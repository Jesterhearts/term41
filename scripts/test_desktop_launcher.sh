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

sh "$root/scripts/install_desktop_assets.sh" --data-home "$scratch/data" --exec-path "$executable"
gio launch "$scratch/data/applications/term41.desktop"
for _attempt in 1 2 3 4 5; do
    if [ -s "$TERM41_LAUNCH_MARKER" ]; then
        test "$(cat "$TERM41_LAUNCH_MARKER")" = "$executable"
        exit
    fi
    sleep 1
done
echo "The desktop launcher did not run the installed executable" >&2
exit 1
