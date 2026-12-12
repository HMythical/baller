#!/usr/bin/env bash
set -euo pipefail

BALLER_SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BALLER_VERSION="${BALLER_VERSION:-$(grep '^version' "$BALLER_SRC_DIR/Cargo.toml" | head -1 | cut -d'"' -f2)}"
BALLER_TARGET="${BALLER_TARGET:-x86_64-unknown-linux-gnu}"
BALLER_PROFILE="${BALLER_PROFILE:-debug}"
BALLER_OUTPUT_DIR="${BALLER_OUTPUT_DIR:-$(dirname "${BASH_SOURCE[0]}")/dist}"

# Where `install` puts the binary and `uninstall` looks for it.
#
# Two destinations, because they answer different questions. The system
# directory is where a package puts a tool so every user gets it, and it is
# writable only with root. The user directory is writable by the person
# running the script. Both are on PATH, and whichever comes first wins, so
# installing to only one of them is how a machine ends up with two `baller`
# binaries that disagree — the fresh one silently shadowed by the stale one.
# Writing to both keeps them identical, and makes either one a safe fallback
# when the other cannot be written.
#
# Under sudo or doas, "the person running the script" is not the user the
# environment names. sudo resets HOME to /root, so the user directory would
# be root's ~/.local/bin while the invoking user's own copy — usually first
# on their PATH — stayed stale; `sudo -E` keeps their HOME but leaves the
# copy, and every directory made for it, owned by root, so their next plain
# install cannot replace it. Running as root on behalf of SUDO_USER (or
# DOAS_USER) therefore installs the user copy into that user's home, and
# build.sh does that with the user's own credentials rather than as root plus
# chown: the user can swap any directory in their home for a symlink between
# root's check and root's write. The home comes from the passwd database,
# never from expanding `~$SUDO_USER` (which needs eval). A root shell opened through sudo
# (`sudo -i`, `sudo -s`, `sudo su`) keeps SUDO_USER, so it installs for the
# invoking user too; a real root login, `su -` and `sudo su -` set no
# invoking user, and that is root installing for itself.
#
# Takes the effective uid, the invoking user and HOME as arguments, so a test
# can drive it without root. Sets:
#   BALLER_INSTALL_DIRS        the directories to install to
#   BALLER_OWNED_INSTALL_DIRS  those of them to create and fill as the invoker
#   BALLER_INSTALL_OWNER       the invoker's "uid:gid", or empty
#   BALLER_INSTALL_INVOKER     the user root runs for (sudo/doas), found in
#                              the passwd database or not, or empty
#   BALLER_INSTALL_FOR_USER    1 when root installs on behalf of the invoker
#   BALLER_INSTALL_WARNING     why a directory was dropped or left to root
function resolve_install_dirs() {
    local euid="$1" invoker="$2" home="$3"
    local system_dir="${BALLER_SYSTEM_INSTALL_DIR:-/usr/local/bin}"
    local user_dir="${BALLER_USER_INSTALL_DIR:-}"
    local entry name uid gid invoker_home="" lost_invoker=""

    BALLER_INSTALL_DIRS=()
    BALLER_OWNED_INSTALL_DIRS=()
    BALLER_INSTALL_OWNER=""
    BALLER_INSTALL_INVOKER=""
    BALLER_INSTALL_FOR_USER=0
    BALLER_INSTALL_WARNING=""

    if [ "$euid" -eq 0 ] && [ -n "$invoker" ] && [ "$invoker" != "root" ]; then
        BALLER_INSTALL_INVOKER="$invoker"
        # getent also answers a numeric uid, so the name must come back as
        # asked; and a home of / would put every path "inside" it.
        entry="$(getent passwd "$invoker" 2>/dev/null)" || entry=""
        IFS=: read -r name _ uid gid _ invoker_home _ <<< "$entry" || true
        if [ "$name" = "$invoker" ] && [ "${invoker_home:0:1}" = "/" ] \
            && [ "$invoker_home" != "/" ] && [ -d "$invoker_home" ]; then
            invoker_home="${invoker_home%/}"
            BALLER_INSTALL_OWNER="$uid:$gid"
            BALLER_INSTALL_FOR_USER=1
        else
            invoker_home=""
            lost_invoker="cannot find the home directory of '$invoker', who ran sudo or doas"
        fi
    fi

    # `BALLER_INSTALL_DIR` predates the pair and still wins outright: naming one
    # location is an explicit request for that location, so honour it and do not
    # fan out to the others.
    if [ -n "${BALLER_INSTALL_DIR:-}" ]; then
        BALLER_INSTALL_DIRS=("$BALLER_INSTALL_DIR")
        if [ -n "$invoker_home" ] && is_in_home "$BALLER_INSTALL_DIR" "$invoker_home"; then
            BALLER_OWNED_INSTALL_DIRS=("$BALLER_INSTALL_DIR")
        elif [ -n "$lost_invoker" ]; then
            BALLER_INSTALL_WARNING="$lost_invoker; $BALLER_INSTALL_DIR is left owned by root"
        fi
        return 0
    fi

    if [ -n "$user_dir" ]; then
        if [ -n "$lost_invoker" ]; then
            BALLER_INSTALL_WARNING="$lost_invoker; $user_dir is left owned by root"
        fi
    elif [ -n "$invoker_home" ]; then
        user_dir="$invoker_home/.local/bin"
    elif [ -n "$lost_invoker" ]; then
        BALLER_INSTALL_WARNING="$lost_invoker; skipping the per-user directory (set BALLER_USER_INSTALL_DIR to choose one)"
    elif [ -n "$home" ]; then
        user_dir="$home/.local/bin"
    else
        BALLER_INSTALL_WARNING="HOME is not set; skipping the per-user directory (set BALLER_USER_INSTALL_DIR to choose one)"
    fi

    if [ -z "$user_dir" ] || [ "$system_dir" = "$user_dir" ]; then
        BALLER_INSTALL_DIRS=("${user_dir:-$system_dir}")
    else
        BALLER_INSTALL_DIRS=("$system_dir" "$user_dir")
    fi

    # The system directory stays root's whatever its path. The user directory
    # is the invoker's when it is theirs to own — the default one, or an
    # override inside their home — and root's anywhere else. Installing there
    # as the invoker also covers a user directory that is a symlink into a
    # system one: the invoker cannot write it, so root's file stays root's.
    if [ -n "$user_dir" ] && [ -n "$invoker_home" ] && is_in_home "$user_dir" "$invoker_home"; then
        BALLER_OWNED_INSTALL_DIRS=("$user_dir")
    fi
}

# Whether directory $1 is in home $2 as written or once resolved (see
# resolved_path). Either is enough, since both hand the path to the user:
# as written, a directory in the home that links elsewhere is still theirs to
# redirect, so root must not write through it; resolved, `/home/alice/bin`
# where /home links to /var/home, a relative path or one with `.` in it are
# the same place as the home.
function is_in_home() {
    path_is_inside "$1" "$2" || path_is_inside "$(resolved_path "$1")" "$(resolved_path "$2")"
}

# $1 made absolute (against the working directory), with the part that
# already exists resolved — symlinks, `.` and `..` — and the part that does
# not yet exist appended as written.
function resolved_path() {
    local path="$1" rest="" base
    case "$path" in
        /*) ;;
        *) path="$PWD/$path" ;;
    esac
    while [ "$path" != "/" ] && [ "${path%/}" != "$path" ]; do
        path="${path%/}"
    done
    while [ ! -d "$path" ]; do
        rest="/${path##*/}$rest"
        path="${path%/*}"
        [ -n "$path" ] || path="/"
    done
    base="$(cd -P -- "$path" 2>/dev/null && pwd -P)" || base="$path"
    if [ -z "$rest" ]; then
        printf '%s\n' "$base"
    elif [ "$base" = "/" ]; then
        printf '%s\n' "$rest"
    else
        printf '%s%s\n' "$base" "$rest"
    fi
}

# Whether path $1 is directory $2 or lies below it, judged on the text. A
# relative path, or one with a "." or ".." component (`~/../bob/bin`) — left
# only where the path does not exist yet — is never inside.
function path_is_inside() {
    local path="$1" dir="$2"
    case "$path" in
        /*) ;;
        *) return 1 ;;
    esac
    case "$path/" in
        */./* | */../*) return 1 ;;
    esac
    case "$path" in
        "$dir" | "$dir"/*) return 0 ;;
    esac
    return 1
}

resolve_install_dirs "$EUID" "${SUDO_USER:-${DOAS_USER:-}}" "${HOME:-}"

CARGO_FLAGS=()

if [ "$BALLER_PROFILE" = "release" ]; then
    CARGO_FLAGS+=("--release")
fi
if [ -n "$BALLER_TARGET" ]; then
    CARGO_FLAGS+=("--target" "$BALLER_TARGET")
fi
