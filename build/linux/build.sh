#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CONFIG_FILE="$SCRIPT_DIR/config.sh"

if [ ! -f "$CONFIG_FILE" ]; then
    echo "Error: config.sh not found at $CONFIG_FILE" >&2
    exit 1
fi

source "$CONFIG_FILE"

function print_help() {
    echo "Baller Build System"
    echo ""
    echo "Usage: $0 <command>"
    echo ""
    echo "Commands:"
    echo "  dev      Build in debug mode"
    echo "  release  Build in release mode (stripped binary)"
    echo "  test     Run tests and linting"
    echo "  clean    Clean build artifacts"
    echo "  dist     Create distribution packages"
    echo "  install  Install the stripped release binary to /usr/local/bin and"
    echo "           ~/.local/bin (under sudo or doas: the invoking user's, owned"
    echo "           by them)"
    echo "  uninstall Remove baller from those two directories"
    echo "  help     Show this help"
    echo ""
}

# Cargo finds its project (and rustup its toolchain file) by walking up from
# the working directory, not from this script. Run from anywhere else, a bare
# `cargo` either finds no project or finds some other one — and `clean` then
# wipes that project's target/ and reports success. Always run from the repo.
function run_cargo() {
    (cd "$BALLER_SRC_DIR" && cargo "$@")
}

# Where cargo writes its output: CARGO_TARGET_DIR when set — relative to the
# repository, because run_cargo runs cargo there — else the repository's
# target/.
function cargo_target_dir() {
    local target_dir="${CARGO_TARGET_DIR:-target}"
    case "$target_dir" in
        /*) ;;
        *) target_dir="$BALLER_SRC_DIR/$target_dir" ;;
    esac
    echo "$target_dir"
}

# The binary `cargo build --release` writes for BALLER_TARGET.
function release_binary_path() {
    echo "$(cargo_target_dir)/${BALLER_TARGET:+$BALLER_TARGET/}release/baller"
}

# Write a stripped copy of $1 to $2. Every binary these scripts ship goes
# through here: cargo's own output keeps its symbol table and is about a
# fifth larger.
function strip_binary() {
    if command -v strip >/dev/null 2>&1; then
        strip -o "$2" "$1"
    else
        echo "Warning: strip not found, copying without stripping" >&2
        cp "$1" "$2"
    fi
}

# Run "$@" as the invoking user (BALLER_INSTALL_OWNER, BALLER_INSTALL_INVOKER)
# instead of root. Root must not create or write anything inside a user's
# home itself: the user can replace any directory there with a symlink between
# root's checks and root's writes, and turn a root mkdir, chown or install into
# one on a directory of their choosing. Run as the user, the kernel applies
# the user's permissions, so a swapped path can only make the install fail.
# setpriv and runuser come with util-linux; busybox has only su (its own
# setpriv applet cannot change user), so each is tried once before use. The
# environment is cleared first: root's may carry secrets from its profile, and
# the user can read the environment of a process they own.
INVOKER_RUNNER=""
function as_invoker() {
    local uid="${BALLER_INSTALL_OWNER%:*}" gid="${BALLER_INSTALL_OWNER#*:}"
    local user="$BALLER_INSTALL_INVOKER"
    local clean=(env -i "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
    if [ -n "${LANG:-}" ]; then
        clean+=("LANG=$LANG")
    fi
    if [ -z "$INVOKER_RUNNER" ]; then
        if "${clean[@]}" setpriv --reuid="$uid" --regid="$gid" --init-groups -- true >/dev/null 2>&1; then
            INVOKER_RUNNER=setpriv
        elif "${clean[@]}" runuser -u "$user" -- true >/dev/null 2>&1; then
            INVOKER_RUNNER=runuser
        elif "${clean[@]}" su -s /bin/sh -c true -- "$user" >/dev/null 2>&1; then
            INVOKER_RUNNER=su
        else
            INVOKER_RUNNER=none
        fi
    fi
    case "$INVOKER_RUNNER" in
        setpriv) "${clean[@]}" setpriv --reuid="$uid" --regid="$gid" --init-groups -- "$@" ;;
        runuser) "${clean[@]}" runuser -u "$user" -- "$@" ;;
        su) "${clean[@]}" su -s /bin/sh -c '"$@"' -- "$user" sh "$@" ;;
        *)
            echo "Error: cannot run anything as $user: need setpriv, runuser or su (util-linux)" >&2
            return 1
            ;;
    esac
}

# Put $2 at $1/baller, creating $1 first. A shell script rather than a
# function, so as_invoker can run it as another user. `install` replaces the
# destination instead of writing into it, so a running `baller` (ETXTBSY for
# cp) or a symlink to a file is replaced, not followed; but given a directory,
# or a symlink to one, it writes a file inside it, so those are dealt with
# first. Errors are left on stderr.
INSTALL_ONE='
dir="$1" staged="$2" dest="$1/baller"
mkdir -p -- "$dir" || exit 1
if [ -L "$dest" ]; then
    rm -f -- "$dest" || exit 1
elif [ -d "$dest" ]; then
    echo "install: $dest is a directory, not replacing it" >&2
    exit 1
fi
install -m 0755 -- "$staged" "$dest"
'

# Whether $1 is one of the directories to create and fill as the invoking user.
function is_owned_install_dir() {
    local owned
    for owned in "${BALLER_OWNED_INSTALL_DIRS[@]}"; do
        [ "$owned" = "$1" ] && return 0
    done
    return 1
}

# Whether directory $1, or its deepest existing parent when it does not exist
# yet, is writable: `install` replaces the binary through its directory, so
# this decides whether a failed install there needs more privilege or is
# something sudo would not fix. `[ -w ]` asks the kernel, so the answer does
# not depend on the locale of an error message. (As root it is always true:
# a failure under sudo is never "needs elevated privileges".)
function deepest_existing_writable() {
    local path="$1"
    while [ ! -e "$path" ] && [ "$path" != "/" ] && [ "$path" != "." ]; do
        path="$(dirname -- "$path")"
    done
    [ -w "$path" ]
}

# The command that elevated this run, for messages that tell the user how to
# run it again.
function elevating_command() {
    if [ -n "${SUDO_USER:-}" ]; then
        echo "sudo"
    else
        echo "doas"
    fi
}

function run_build() {
    echo "Running: cargo build ${CARGO_FLAGS[*]}"
    run_cargo build "${CARGO_FLAGS[@]}"
}

function run_test() {
    echo "Running tests..."
    run_cargo test

    echo "Running clippy..."
    run_cargo clippy --all-targets -- -D warnings

    echo "Checking formatting..."
    run_cargo fmt --check
}

function run_clean() {
    echo "Cleaning build artifacts..."

    # A build run as another user — `sudo ./build.sh …`, or a container with
    # the repo mounted — leaves directories in target/ this user cannot write,
    # and cargo stops at the first file inside one with a bare "Permission
    # denied (os error 13)", after removing an arbitrary part of the tree.
    # Look before deleting anything, and say how to get the files back.
    local target_dir
    target_dir="$(cargo_target_dir)"

    local blocked
    blocked="$(find "$target_dir" -type d ! -writable ! -empty -print -quit 2>/dev/null)" || true
    if [ -n "$blocked" ]; then
        echo "Error: cannot clean $target_dir: $blocked is not writable by $(id -un)." >&2
        echo "A build was run as another user (usually root, via sudo or a container)." >&2
        echo "Take the files back, then re-run clean:" >&2
        echo "  sudo chown -R \"$(id -un):\" \"$target_dir\"" >&2
        return 1
    fi

    run_cargo clean

    if [ -d "$BALLER_OUTPUT_DIR" ]; then
        echo "Removing $BALLER_OUTPUT_DIR"
        rm -rf "$BALLER_OUTPUT_DIR"
    fi
}

function run_release() {
    export BALLER_PROFILE="release"
    CARGO_FLAGS=("--release")
    if [ -n "$BALLER_TARGET" ]; then
        CARGO_FLAGS+=("--target" "$BALLER_TARGET")
    fi
    run_build

    local output_binary="$BALLER_OUTPUT_DIR/baller"
    mkdir -p "$BALLER_OUTPUT_DIR"
    echo "Stripping binary..."
    strip_binary "$(release_binary_path)" "$output_binary"
    echo "Release binary at: $output_binary"
}

function run_dist() {
    local package_type=""
    
    for arg in "${@:2}"; do
        case $arg in
            --deb)
                package_type="deb"
                ;;
            --rpm)
                package_type="rpm"
                ;;
            --appimage)
                package_type="appimage"
                ;;
        esac
    done
    
    run_release
    
    case $package_type in
        deb)
            echo "Creating .deb package..."
            echo "Warning: .deb package creation not implemented"
            ;;
        rpm)
            echo "Creating .rpm package..."
            echo "Warning: .rpm package creation not implemented"
            ;;
        appimage)
            echo "Creating AppImage..."
            echo "Warning: AppImage creation not implemented"
            ;;
        *)
            echo "Creating .tar.gz archive..."
            mkdir -p "$BALLER_OUTPUT_DIR"
            # The stripped copy run_release just wrote, not cargo's output.
            tar -czf "$BALLER_OUTPUT_DIR/baller.tar.gz" -C "$BALLER_OUTPUT_DIR" baller
            echo "Archive at: $BALLER_OUTPUT_DIR/baller.tar.gz"
            ;;
    esac
}

function run_install() {
    local binary_name="baller"
    local release_binary
    release_binary="$(release_binary_path)"

    if [ -n "$BALLER_INSTALL_WARNING" ]; then
        echo "Warning: $BALLER_INSTALL_WARNING" >&2
    fi

    if [ ! -f "$release_binary" ]; then
        # Building here would build as root: root-owned files in target/ that
        # the user's next build and `clean` cannot touch, under a PATH that
        # usually has no cargo. Ask for the build to be run as the user, and
        # name the directory that was searched — sudo drops CARGO_TARGET_DIR.
        # This holds whenever sudo or doas named a user, found or not.
        if [ -n "$BALLER_INSTALL_INVOKER" ]; then
            local elevate
            elevate="$(elevating_command)"
            echo "Error: no release binary at $release_binary" >&2
            echo "Build it first without $elevate: $SCRIPT_DIR/build.sh release" >&2
            if [ -z "${CARGO_TARGET_DIR:-}" ]; then
                if [ "$elevate" = "sudo" ]; then
                    echo "If you built with CARGO_TARGET_DIR, pass it through: sudo CARGO_TARGET_DIR=<dir> $SCRIPT_DIR/install.sh" >&2
                else
                    echo "If you built with CARGO_TARGET_DIR, pass it through: doas env CARGO_TARGET_DIR=<dir> $SCRIPT_DIR/install.sh" >&2
                fi
            fi
            return 1
        fi
        echo "Binary not found. Running release build first..."
        run_release
    fi

    if [ ! -f "$release_binary" ]; then
        echo "Error: no release binary at $release_binary" >&2
        return 1
    fi

    # Name the binary and its age: under sudo the in-repo target/ may hold an
    # old build while the fresh one sits in a CARGO_TARGET_DIR sudo dropped.
    local built
    built="$(date -r "$release_binary" '+%Y-%m-%d %H:%M:%S %Z')" || built="unknown"
    echo "Installing $release_binary (built $built)"

    # Strip into a scratch file rather than dist/, so an install under sudo
    # writes nothing into the checkout, and always from cargo's current output,
    # so a dist/ copy left by an older `release` is never what gets installed.
    # Installing for someone else, root stages in a directory of its own made
    # in /tmp, not in TMPDIR: that may be the user's (`sudo -E` keeps it on
    # musl, as does doas with keepenv), where they could swap the file for a
    # symlink, or root's private one (pam_tmpdir), which they cannot read.
    # The path is a global so the trap reads it at exit instead of having it
    # pasted into its code.
    local stage_parent="${TMPDIR:-/tmp}"
    if [ -n "$BALLER_INSTALL_INVOKER" ]; then
        stage_parent=/tmp
    fi
    BALLER_STAGE_DIR="$(mktemp -d "$stage_parent/baller-install.XXXXXXXXXX")"
    trap 'rm -rf -- "$BALLER_STAGE_DIR"' EXIT
    chmod 0755 "$BALLER_STAGE_DIR"
    local staged="$BALLER_STAGE_DIR/baller"

    # The build is the invoker's, so read it with their permissions: through
    # root's, a symlink in their target/ would hand them a copy of a file only
    # root may read. Root strips its own copy of the bytes.
    local built_copy="$release_binary"
    if [ "$BALLER_INSTALL_FOR_USER" = 1 ]; then
        built_copy="$BALLER_STAGE_DIR/built"
        if ! as_invoker cat -- "$release_binary" > "$built_copy"; then
            echo "Error: cannot read $release_binary as $BALLER_INSTALL_INVOKER" >&2
            return 1
        fi
    fi
    strip_binary "$built_copy" "$staged"
    # The invoking user installs their copy from it.
    chmod 0644 "$staged"

    # A failure per directory is usually a privilege problem, not a build
    # problem: the system directory needs root, the user directory never does.
    # So install to whichever ones we can and name the ones we could not, rather
    # than letting one unwritable directory abandon the rest and leave no
    # `baller` at all — blaming privilege only where it is in fact missing.
    local installed=0
    local skipped=""
    local failed=""
    local done_dirs=()

    for install_dir in "${BALLER_INSTALL_DIRS[@]}"; do
        local install_binary="$install_dir/$binary_name"
        local ok=1 same=""

        # A user directory that is a symlink to the system one (or the other
        # way round) is one directory under two names; installing twice would
        # only rewrite the same file.
        for done_dir in "${done_dirs[@]}"; do
            if [ "$install_dir" -ef "$done_dir" ]; then
                same="$done_dir"
            fi
        done
        if [ -n "$same" ]; then
            echo "Skipped $install_binary: $install_dir is $same"
            continue
        fi

        if is_owned_install_dir "$install_dir"; then
            as_invoker sh -c "$INSTALL_ONE" sh "$install_dir" "$staged" || ok=0
        else
            sh -c "$INSTALL_ONE" sh "$install_dir" "$staged" || ok=0
        fi

        if [ "$ok" -eq 1 ]; then
            installed=$((installed + 1))
            done_dirs+=("$install_dir")
            echo "Installed $install_binary"
        elif deepest_existing_writable "$install_dir"; then
            failed="$failed $install_dir"
        else
            skipped="$skipped $install_dir"
        fi
    done

    # Only a machine-wide install could affect the dynamic linker cache, and
    # refreshing it needs root. `baller` is not a shared library, so a failure
    # here changes nothing and must not fail the install.
    if command -v ldconfig >/dev/null 2>&1; then
        ldconfig 2>/dev/null || true
    fi

    if [ -n "$failed$skipped" ]; then
        echo ""
    fi
    if [ -n "$failed" ]; then
        echo "Failed (see the error above):$failed" >&2
    fi
    if [ -n "$skipped" ]; then
        echo "Skipped (needs elevated privileges):$skipped" >&2
    fi
    if [ "$installed" -eq 0 ]; then
        echo "Error: nothing was installed" >&2
        return 1
    fi
    if [ -n "$skipped" ]; then
        echo "Re-run with sudo to install to the system directory as well." >&2
    fi
}

function run_uninstall() {
    local binary_name="baller"
    local removed=0
    local failed=""

    if [ -n "$BALLER_INSTALL_WARNING" ]; then
        echo "Warning: $BALLER_INSTALL_WARNING" >&2
    fi

    for install_dir in "${BALLER_INSTALL_DIRS[@]}"; do
        local install_binary="$install_dir/$binary_name"

        if [ ! -f "$install_binary" ]; then
            continue
        fi
        # In the invoker's home, as the invoker, for the reason in as_invoker.
        # Already root, a failure there is not a missing privilege: the copy
        # is not the invoker's to remove (an install made with `sudo -E` by
        # an older version left it root's).
        if is_owned_install_dir "$install_dir"; then
            if as_invoker rm -f -- "$install_binary"; then
                removed=$((removed + 1))
                echo "Removed $install_binary"
            else
                failed="$failed $install_binary"
                echo "Could not remove $install_binary as $BALLER_INSTALL_INVOKER (see the error above)." >&2
                echo "If it is root's, take the directory back first: $(elevating_command) chown -R '$BALLER_INSTALL_INVOKER:' '$install_dir'" >&2
            fi
        elif rm -f "$install_binary" 2>/dev/null; then
            removed=$((removed + 1))
            echo "Removed $install_binary"
        else
            echo "Skipped $install_binary (needs elevated privileges)" >&2
        fi
    done

    if command -v ldconfig >/dev/null 2>&1; then
        ldconfig 2>/dev/null || true
    fi

    # An install under sudo used to put the per-user copy in root's home.
    # Nothing in this run made that file, so name it rather than delete it.
    if [ "$BALLER_INSTALL_FOR_USER" = 1 ]; then
        local root_home root_copy
        root_home="$(getent passwd root 2>/dev/null | cut -d: -f6)" || root_home=""
        root_copy="${root_home:-/root}/.local/bin/$binary_name"
        if [ -f "$root_copy" ]; then
            echo "Note: $root_copy is root's own copy, left by an earlier $(elevating_command) install." >&2
            echo "It is not removed; delete it once with: $(elevating_command) rm $root_copy" >&2
        fi
    fi

    if [ -n "$failed" ]; then
        echo "Error: uninstall incomplete, still installed:$failed" >&2
        return 1
    fi
    if [ "$removed" -eq 0 ]; then
        echo "No baller binary found in: ${BALLER_INSTALL_DIRS[*]}"
        return 1
    fi

    echo "Uninstalled successfully"
}

if [ $# -eq 0 ]; then
    print_help
    exit 0
fi

case "$1" in
    dev)
        run_build
        ;;
    release)
        run_release
        ;;
    test)
        run_test
        ;;
    clean)
        run_clean
        ;;
    dist)
        run_dist "$@"
        ;;
    install)
        run_install
        ;;
    uninstall)
        run_uninstall
        ;;
    help)
        print_help
        ;;
    *)
        echo "Unknown command: $1" >&2
        print_help >&2
        exit 1
        ;;
esac
