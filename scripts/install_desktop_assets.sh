#!/usr/bin/env sh
set -eu

app_id="com.jesterhearts.term41"
app_name="term41"
icon_name="term41"

usage() {
    cat <<EOF
Usage: $0 [OPTIONS]

Install a user-local .desktop launcher and hicolor icon assets for term41.

Options:
    --exec COMMAND     Exact Exec= command to write into the .desktop file.
    --exec-path PATH   Quote a binary path for Exec=. Relative paths are resolved
                       from the current directory. By default, the installer
                       must find term41 and writes its absolute path. Both
                       forms append --terminal-uri %u for desktop launches.
    --data-home DIR    XDG data directory to install into.
                       Defaults to XDG_DATA_HOME if absolute, otherwise ~/.local/share.
    --uninstall        Remove unchanged desktop assets recorded by this installer.
    -h, --help         Show this help text.

Existing files from older installs have no ownership record. Install leaves them
in place and reports conflicts, and uninstall leaves them alone. To migrate,
review and move the old files out of the way before installing again.
EOF
}

die() {
    printf '%s\n' "error: $*" >&2
    exit 1
}

info() {
    printf '%s\n' "$*"
}

repo_root() {
    script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
    dirname -- "$script_dir"
}

set_default_data_home() {
    case ${XDG_DATA_HOME:-} in
        /*)
            data_home=$XDG_DATA_HOME
            return
            ;;
    esac

    if [ "${HOME:-}" = "" ]; then
        die "HOME is not set; pass --data-home explicitly"
    fi

    data_home="$HOME/.local/share"
}

default_exec_path() {
    root=$1

    path_match=$(command -v "$app_name" || true)
    for candidate in \
        "$path_match" \
        ${CARGO_INSTALL_ROOT:+"$CARGO_INSTALL_ROOT/bin/$app_name"} \
        ${CARGO_HOME:+"$CARGO_HOME/bin/$app_name"} \
        ${HOME:+"$HOME/.cargo/bin/$app_name"} \
        "$root/target/release/$app_name"; do
        if [ -f "$candidate" ] && [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return
        fi
    done

    die "could not find $app_name; install it or pass --exec-path PATH"
}

quote_exec_path() {
    case $1 in
        /*) ;;
        *)
            # Keep any trailing newlines in the directory name. Remove only
            # the newline printed by pwd and the sentinel after it.
            current=$(pwd -P && printf '.') || die "could not resolve the working directory"
            current=${current%??}
            set -- "${current%/}/$1"
            ;;
    esac
    # GIO looks up the executable before expanding percent escapes.
    case $1 in
        *%*)
            printf '/bin/sh -c '
            # The launched shell expands its own positional argument.
            # shellcheck disable=SC2016
            quote_exec_argument 'exec "$@"'
            printf ' term41 '
            ;;
    esac
    quote_exec_argument "$1"
}

quote_exec_argument() {
    # Exec quoting is decoded after Desktop Entry string escapes. Percent
    # characters also need escaping so the launcher does not expand them.
    TERM41_EXEC_PATH="$1" awk 'BEGIN {
        path = ENVIRON["TERM41_EXEC_PATH"]
        printf "\""
        for (i = 1; i <= length(path); i++) {
            c = substr(path, i, 1)
            if (c == "\\") printf "\\\\\\\\"
            else if (c == "\"" || c == "$" || c == "`") printf "\\\\%s", c
            else if (c == "%") printf "%%%%"
            else if (c == "\t") printf "\\t"
            else if (c == "\r") printf "\\r"
            else if (c == "\n") printf "\\n"
            else printf "%s", c
        }
        printf "\""
    }'
}

copy_asset() {
    source=$1
    target=$2

    if command -v install >/dev/null 2>&1; then
        install -m 0644 -- "$source" "$target"
        return
    fi

    cp -- "$source" "$target"
    chmod 0644 "$target"
}

write_desktop_file() {
    target=$1
    exec_command=$2

    cat > "$target" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=$app_name
GenericName=Terminal Emulator
Comment=GPU-accelerated terminal emulator
Exec=$exec_command
Icon=$icon_name
Terminal=false
Categories=System;TerminalEmulator;
Keywords=terminal;shell;pty;
MimeType=x-scheme-handler/terminal;application/x-terminal-emulator;
StartupNotify=true
EOF

    chmod 0644 "$target"
}

refresh_caches() {
    data_home=$1

    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$data_home/applications" >/dev/null 2>&1 || true
    fi

    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -t "$data_home/icons/hicolor" >/dev/null 2>&1 || true
    fi

    if command -v xdg-icon-resource >/dev/null 2>&1; then
        xdg-icon-resource forceupdate >/dev/null 2>&1 || true
    fi
}

asset_hash() {
    # Hash stdin so the output format is independent of the file name.
    checksum=$(sha256sum < "$1") || return 1
    printf '%s\n' "${checksum%% *}"
}

read_ownership() {
    ownership_file="$1/.term41-desktop-assets.v1"
    ownership_hash=
    desktop_hash=
    legacy_hash=
    svg_hash=
    png_hash=
    if [ ! -e "$ownership_file" ] && [ ! -L "$ownership_file" ]; then
        return
    fi
    [ ! -L "$ownership_file" ] && [ -f "$ownership_file" ] \
        || die "expected a regular ownership file at $ownership_file"
    ownership_hash=$(asset_hash "$ownership_file") || die "could not read $ownership_file"
    # The record stores four digests in a fixed order, with no file paths.
    {
        IFS=' ' read -r desktop_hash legacy_hash svg_hash png_hash extra \
            || die "invalid desktop asset ownership record: $ownership_file"
        if [ -n "$extra" ] || IFS='' read -r trailing || [ -n "$trailing" ]; then
            die "invalid desktop asset ownership record: $ownership_file"
        fi
    } < "$ownership_file"
    for fingerprint in "$desktop_hash" "$legacy_hash" "$svg_hash" "$png_hash"; do
        [ "${#fingerprint}" -eq 64 ] || die "invalid desktop asset ownership record: $ownership_file"
        case "$fingerprint" in
            *[!0123456789abcdef]*) die "invalid desktop asset ownership record: $ownership_file" ;;
        esac
    done
}

asset_is_owned() {
    [ -n "$2" ] && [ ! -L "$1" ] && [ -f "$1" ] \
        && current_hash=$(asset_hash "$1") && [ "$current_hash" = "$2" ]
}

check_asset() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        asset_is_owned "$1" "$2" || die "will not replace unowned or modified file: $1"
    fi
}

publish_asset() {
    # Keep the published inode identifiable during rollback, even if mv fails.
    ln -T -- "$1" "$1.published"
    if [ -e "$2" ] || [ -L "$2" ]; then
        check_asset "$2" "$3"
        cp -pP -- "$2" "$1.previous"
        check_asset "$2" "$3"
        mv -fT -- "$1" "$2"
    else
        # Do not replace a file created after the existence check.
        ln -T -- "$1" "$2"
    fi
}

restore_asset() {
    if ! [ "$1.published" -ef "$2" ] || ! asset_is_owned "$2" "$3"; then
        return 0
    fi
    if [ -f "$1.previous" ]; then
        mv -fT -- "$1.previous" "$2"
    else
        rm -f -- "$2"
    fi
}

install_desktop_assets() {
    root=$1
    data_home=$2
    exec_command=$3

    icon_svg="$root/resources/icon.svg"
    icon_png="$root/resources/icon.png"

    [ -f "$icon_svg" ] || die "missing icon asset: $icon_svg"
    [ -f "$icon_png" ] || die "missing icon asset: $icon_png"

    mkdir -p -- "$desktop_dir" "$svg_icon_dir" "$png_icon_dir"
    check_asset "$desktop_dest" "$desktop_hash"
    check_asset "$legacy_dest" "$legacy_hash"
    check_asset "$svg_dest" "$svg_hash"
    check_asset "$png_dest" "$png_hash"

    (
        staging=$(mktemp -d "$desktop_dir/.term41.XXXXXXXX")
        svg_stage=
        png_stage=
        ownership_stage=
        desktop="$staging/$app_id.desktop"
        legacy="$staging/$app_name.desktop"
        new_desktop_hash=
        new_legacy_hash=
        new_svg_hash=
        new_png_hash=
        # shellcheck disable=SC2329 # Called by the EXIT trap.
        cleanup() {
            rollback_ok=true
            # Publishing the ownership record commits the transaction.
            if [ -z "$ownership_stage" ] || ! [ "$ownership_stage/record.published" -ef "$ownership_file" ]; then
                restore_asset "$legacy" "$legacy_dest" "$new_legacy_hash" || rollback_ok=false
                restore_asset "$desktop" "$desktop_dest" "$new_desktop_hash" || rollback_ok=false
                if [ -n "$png_stage" ]; then
                    restore_asset "$png_stage/icon" "$png_dest" "$new_png_hash" || rollback_ok=false
                fi
                if [ -n "$svg_stage" ]; then
                    restore_asset "$svg_stage/icon" "$svg_dest" "$new_svg_hash" || rollback_ok=false
                fi
            fi
            if [ -n "$ownership_stage" ]; then
                rm -rf -- "$ownership_stage"
            fi
            if [ "$rollback_ok" = true ]; then
                rm -rf -- "$staging" ${svg_stage:+"$svg_stage"} ${png_stage:+"$png_stage"}
            else
                printf 'error: could not restore desktop assets; backups are in %s %s %s\n' \
                    "$staging" "$svg_stage" "$png_stage" >&2
            fi
        }
        trap 'cleanup' EXIT
        trap 'exit 1' HUP INT TERM
        svg_stage=$(mktemp -d "$svg_icon_dir/.term41.XXXXXXXX")
        png_stage=$(mktemp -d "$png_icon_dir/.term41.XXXXXXXX")
        ownership_stage=$(mktemp -d "$data_home/.term41-ownership.XXXXXXXX")
        write_desktop_file "$desktop" "$exec_command"
        # Keep existing pins launchable without adding a second menu entry.
        cp -- "$desktop" "$legacy"
        printf '%s\n' 'NoDisplay=true' >> "$legacy"
        if command -v desktop-file-validate >/dev/null 2>&1; then
            desktop-file-validate "$desktop" "$legacy"
        fi
        copy_asset "$icon_svg" "$svg_stage/icon"
        copy_asset "$icon_png" "$png_stage/icon"
        new_desktop_hash=$(asset_hash "$desktop")
        new_legacy_hash=$(asset_hash "$legacy")
        new_svg_hash=$(asset_hash "$svg_stage/icon")
        new_png_hash=$(asset_hash "$png_stage/icon")
        (umask 077; printf '%s %s %s %s\n' "$new_desktop_hash" "$new_legacy_hash" \
            "$new_svg_hash" "$new_png_hash" > "$ownership_stage/record")
        publish_asset "$svg_stage/icon" "$svg_dest" "$svg_hash"
        publish_asset "$png_stage/icon" "$png_dest" "$png_hash"
        publish_asset "$desktop" "$desktop_dest" "$desktop_hash"
        publish_asset "$legacy" "$legacy_dest" "$legacy_hash"
        publish_asset "$ownership_stage/record" "$ownership_file" "$ownership_hash"
    )

    refresh_caches "$data_home"

    info "Installed $desktop_dir/$app_id.desktop"
    info "Installed $svg_icon_dir/$icon_name.svg"
    info "Installed $png_icon_dir/$icon_name.png"
}

remove_asset() {
    if asset_is_owned "$1" "$2"; then
        rm -f -- "$1"
        info "Removed $1"
    elif [ -e "$1" ] || [ -L "$1" ]; then
        printf '%s\n' "Keeping unowned or modified file: $1" >&2
    fi
}

uninstall_desktop_assets() {
    remove_asset "$desktop_dest" "$desktop_hash"
    remove_asset "$legacy_dest" "$legacy_hash"
    remove_asset "$svg_dest" "$svg_hash"
    remove_asset "$png_dest" "$png_hash"
    if [ -n "$ownership_hash" ]; then
        remove_asset "$ownership_file" "$ownership_hash"
    fi
    refresh_caches "$data_home"
}

lock_desktop_assets() {
    command -v flock >/dev/null 2>&1 || die "flock is required to manage desktop assets"
    mkdir -p -- "$1"
    lock_file="$1/.term41-desktop-assets.lock"
    if [ ! -e "$lock_file" ] && [ ! -L "$lock_file" ]; then
        (
            umask 077
            lock_temp=$(mktemp -- "$1/.term41-lock.XXXXXXXX") || exit 1
            trap 'rm -f -- "$lock_temp"' EXIT
            trap 'exit 1' HUP INT TERM
            ln -T -- "$lock_temp" "$lock_file" 2>/dev/null || [ -f "$lock_file" ]
        ) || die "could not create desktop asset lock: $lock_file"
    fi
    [ ! -L "$lock_file" ] && [ -f "$lock_file" ] || die "expected a regular lock file at $lock_file"
    exec 9< "$lock_file"
    [ -f /proc/self/fd/9 ] && [ ! -L "$lock_file" ] && [ "$lock_file" -ef /proc/self/fd/9 ] \
        || die "desktop asset lock changed while opening: $lock_file"
    exec 9<> /proc/self/fd/9
    flock -x 9 || die "could not acquire desktop asset lock: $lock_file"
    [ ! -L "$lock_file" ] && [ "$lock_file" -ef /proc/self/fd/9 ] \
        || die "desktop asset lock changed while waiting: $lock_file"
}

main() {
    exec_command=""
    data_home=""
    uninstall="false"

    while [ "$#" -gt 0 ]; do
        case "$1" in
            --exec)
                shift
                [ "$#" -gt 0 ] || die "--exec requires a command"
                exec_command=$1
                ;;
            --exec-path)
                shift
                [ "$#" -gt 0 ] && [ -n "$1" ] || die "--exec-path requires a binary path"
                exec_command="$(quote_exec_path "$1") --terminal-uri %u"
                ;;
            --data-home)
                shift
                [ "$#" -gt 0 ] && [ -n "$1" ] || die "--data-home requires a directory"
                data_home=$1
                ;;
            --uninstall)
                uninstall="true"
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                die "unknown option: $1"
                ;;
        esac
        shift
    done

    root=$(repo_root)
    if [ -z "$data_home" ]; then
        set_default_data_home
    fi

    lock_desktop_assets "$data_home"
    desktop_dir="$data_home/applications"
    svg_icon_dir="$data_home/icons/hicolor/scalable/apps"
    png_icon_dir="$data_home/icons/hicolor/128x128/apps"
    desktop_dest="$desktop_dir/$app_id.desktop"
    legacy_dest="$desktop_dir/$app_name.desktop"
    svg_dest="$svg_icon_dir/$icon_name.svg"
    png_dest="$png_icon_dir/$icon_name.png"
    read_ownership "$data_home"

    if [ "$uninstall" = "true" ]; then
        uninstall_desktop_assets
        exit 0
    fi

    if [ -z "$exec_command" ]; then
        default_exec=$(default_exec_path "$root")
        exec_command="$(quote_exec_path "$default_exec") --terminal-uri %u"
    fi
    install_desktop_assets "$root" "$data_home" "$exec_command"
}

main "$@"
