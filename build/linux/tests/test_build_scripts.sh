#!/usr/bin/env bash
# Tests for the Linux build scripts. From the repository root:
#
#   bash build/linux/tests/test_build_scripts.sh
#
# Needs no root, no real users and no network, and touches neither this
# checkout's target/ nor a real install directory. Its stubs run from a
# scratch directory under TMPDIR, which must allow execution (set TMPDIR
# elsewhere if /tmp is mounted noexec). resolve_install_dirs
# (config.sh) takes the effective uid and the invoking user as arguments, and
# a stub `getent` first on PATH plays the passwd database. The script cases
# run a copy of the scripts in a scratch repository whose `cargo` is a stub
# that puts an unstripped ELF where cargo would put baller.
set -euo pipefail

LINUX_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d)"
SLEEPER=""

function cleanup() {
    if [ -n "$SLEEPER" ]; then
        kill "$SLEEPER" 2>/dev/null || true
    fi
    chmod -R u+w "$WORK" 2>/dev/null || true
    rm -rf -- "$WORK"
}
trap cleanup EXIT

printf '#!/bin/sh\nexit 0\n' > "$WORK/exec-check"
chmod +x "$WORK/exec-check"
if ! "$WORK/exec-check" 2>/dev/null; then
    echo "Cannot run programs from $WORK (noexec?): set TMPDIR to a directory that allows it." >&2
    exit 1
fi

passed=0
failures=0

function pass() {
    echo "ok   $1"
    passed=$((passed + 1))
}

# fail <name> <details...>
function fail() {
    echo "FAIL $1"
    shift
    local line
    for line in "$@"; do
        echo "     $line"
    done
    failures=$((failures + 1))
}

function skip() {
    echo "skip $1"
}

# ---------------------------------------------------------------------------
# resolve_install_dirs
# ---------------------------------------------------------------------------

H="$WORK/home/alice"
mkdir -p "$WORK/stub" "$H"
cat > "$WORK/stub/getent" <<STUB
#!/bin/sh
[ "\$1" = passwd ] || exit 2
case "\$2" in
    alice | 1000) echo "alice:x:1000:1000:Alice:$H:/bin/bash" ;;
    nohome) echo "nohome:x:1002:1002::$WORK/home/nohome:/bin/bash" ;;
    relhome) echo "relhome:x:1003:1003::home/relhome:/bin/bash" ;;
    slash) echo "slash:x:1004:1004::/:/bin/sh" ;;
    *) exit 2 ;;
esac
STUB
chmod +x "$WORK/stub/getent"

# resolve <euid> <invoking user> <home> [VAR=value...]: what config.sh decides,
# on one line, so an owner paired with the wrong directory cannot pass.
function resolve() {
    (
        unset BALLER_INSTALL_DIR BALLER_SYSTEM_INSTALL_DIR BALLER_USER_INSTALL_DIR SUDO_USER DOAS_USER
        euid="$1" invoker="$2" home="$3"
        shift 3
        for assignment in "$@"; do
            export "${assignment?}"
        done
        PATH="$WORK/stub:$PATH"
        # shellcheck source=../config.sh
        source "$LINUX_DIR/config.sh"
        resolve_install_dirs "$euid" "$invoker" "$home"
        echo "dirs=${BALLER_INSTALL_DIRS[*]}|owned=${BALLER_OWNED_INSTALL_DIRS[*]}|owner=$BALLER_INSTALL_OWNER|for_user=$BALLER_INSTALL_FOR_USER|warning=$BALLER_INSTALL_WARNING"
    )
}

# expect <name> <got> <dirs> <owned dirs> <owner> <for_user> <warning>:
# <warning> is a substring the warning must contain, or empty for none.
function expect() {
    local name="$1" got="$2" want_warning="$7"
    local want="dirs=$3|owned=$4|owner=$5|for_user=$6"
    local got_resolution="${got%%|warning=*}" got_warning="${got#*|warning=}"
    local warning_ok=0
    if [ -z "$want_warning" ]; then
        [ -z "$got_warning" ] && warning_ok=1
    else
        case "$got_warning" in *"$want_warning"*) warning_ok=1 ;; esac
    fi
    if [ "$got_resolution" = "$want" ] && [ "$warning_ok" -eq 1 ]; then
        pass "$name"
    else
        fail "$name" "want: $want|warning~${want_warning:-<none>}" "got:  $got"
    fi
}

S=/usr/local/bin
expect "plain user" "$(resolve 1000 "" /u)" \
    "$S /u/.local/bin" "" "" 0 ""
expect "sudo: the invoking user's home, owned by them" "$(resolve 0 alice /root)" \
    "$S $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
expect "sudo -E: the same" "$(resolve 0 alice "$H")" \
    "$S $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
expect "sudo -i / sudo su: root shell keeps SUDO_USER" "$(resolve 0 alice /root)" \
    "$S $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
expect "real root / su - / sudo su -: root for itself" "$(resolve 0 "" /root)" \
    "$S /root/.local/bin" "" "" 0 ""
expect "SUDO_USER=root: root for itself" "$(resolve 0 root /root)" \
    "$S /root/.local/bin" "" "" 0 ""
expect "sudo -u bob: bob's own home" "$(resolve 1001 alice /home/bob)" \
    "$S /home/bob/.local/bin" "" "" 0 ""
expect "unknown invoking user: system dir only" "$(resolve 0 ghost /root)" \
    "$S" "" "" 0 "cannot find the home directory of 'ghost'"
expect "invoking user without a home" "$(resolve 0 nohome /root)" \
    "$S" "" "" 0 "'nohome'"
expect "invoking user with a relative home" "$(resolve 0 relhome /root)" \
    "$S" "" "" 0 "'relhome'"
expect "invoking user whose home is /" "$(resolve 0 slash /root)" \
    "$S" "" "" 0 "'slash'"
expect "numeric invoking user is not looked up as a uid" "$(resolve 0 1000 /root)" \
    "$S" "" "" 0 "'1000'"
expect "HOME unset: system dir only" "$(resolve 1000 "" "")" \
    "$S" "" "" 0 "HOME is not set"
expect "HOME unset with a user dir override" "$(resolve 1000 "" "" BALLER_USER_INSTALL_DIR=/opt/u)" \
    "$S /opt/u" "" "" 0 ""
expect "user override inside the invoker's home: owned" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR="$H/bin")" \
    "$S $H/bin" "$H/bin" "1000:1000" 1 ""
expect "user override outside it: root's" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR=/opt/u)" \
    "$S /opt/u" "" "1000:1000" 1 ""
expect "user override escaping the home with ..: root's" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR="$H/../bob/bin")" \
    "$S $H/../bob/bin" "" "1000:1000" 1 ""
expect "user override with a . component inside the home: owned" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR="$H/./bin")" \
    "$S $H/./bin" "$H/./bin" "1000:1000" 1 ""
expect "relative user override inside the home: owned" \
    "$(cd "$H" && resolve 0 alice /root BALLER_USER_INSTALL_DIR=.local/bin)" \
    "$S .local/bin" ".local/bin" "1000:1000" 1 ""
ln -s "$WORK/home" "$WORK/home-alias"
expect "user override through a symlink to the home: owned" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR="$WORK/home-alias/alice/bin")" \
    "$S $WORK/home-alias/alice/bin" "$WORK/home-alias/alice/bin" "1000:1000" 1 ""
mkdir -p "$WORK/elsewhere"
ln -s "$WORK/elsewhere" "$H/out-link"
expect "user override in the home linking out of it: still the invoker's" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR="$H/out-link")" \
    "$S $H/out-link" "$H/out-link" "1000:1000" 1 ""
expect "user override in a sibling sharing the home's prefix: root's" \
    "$(resolve 0 alice /root BALLER_USER_INSTALL_DIR="${H}2/bin")" \
    "$S ${H}2/bin" "" "1000:1000" 1 ""
expect "user override with an unknown invoker: kept, root's, warned" \
    "$(resolve 0 ghost /root BALLER_USER_INSTALL_DIR=/opt/u)" \
    "$S /opt/u" "" "" 0 "/opt/u is left owned by root"
expect "system override" \
    "$(resolve 0 alice /root BALLER_SYSTEM_INSTALL_DIR=/opt/s)" \
    "/opt/s $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
expect "system override inside the home: never chowned" \
    "$(resolve 0 alice /root BALLER_SYSTEM_INSTALL_DIR="$H/sys")" \
    "$H/sys $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
expect "single dir inside the invoker's home: owned" \
    "$(resolve 0 alice /root BALLER_INSTALL_DIR="$H/one")" \
    "$H/one" "$H/one" "1000:1000" 1 ""
expect "single dir outside it: root's" \
    "$(resolve 0 alice /root BALLER_INSTALL_DIR=/opt/one BALLER_USER_INSTALL_DIR="$H/bin")" \
    "/opt/one" "" "1000:1000" 1 ""
expect "single dir as a plain user" \
    "$(resolve 1000 "" /u BALLER_INSTALL_DIR=/opt/one)" \
    "/opt/one" "" "" 0 ""
expect "single dir with HOME unset: no warning" \
    "$(resolve 1000 "" "" BALLER_INSTALL_DIR=/opt/one)" \
    "/opt/one" "" "" 0 ""
expect "single dir with an unknown invoker: root's, warned" \
    "$(resolve 0 ghost /root BALLER_INSTALL_DIR=/opt/one)" \
    "/opt/one" "" "" 0 "/opt/one is left owned by root"
expect "pair collapses when both sides are equal" \
    "$(resolve 1000 "" /u BALLER_SYSTEM_INSTALL_DIR=/same BALLER_USER_INSTALL_DIR=/same)" \
    "/same" "" "" 0 ""
expect "collapsed pair inside the invoker's home: owned" \
    "$(resolve 0 alice /root BALLER_SYSTEM_INSTALL_DIR="$H/bin" BALLER_USER_INSTALL_DIR="$H/bin")" \
    "$H/bin" "$H/bin" "1000:1000" 1 ""

# The user root runs for. Unlike the owner, it is kept when the lookup fails:
# build.sh must still refuse to build as root on that user's behalf.
function invoker_of() {
    (
        unset BALLER_INSTALL_DIR BALLER_SYSTEM_INSTALL_DIR BALLER_USER_INSTALL_DIR SUDO_USER DOAS_USER
        PATH="$WORK/stub:$PATH"
        # shellcheck source=../config.sh
        source "$LINUX_DIR/config.sh"
        resolve_install_dirs "$1" "$2" "$3"
        echo "invoker=$BALLER_INSTALL_INVOKER"
    )
}
for case in "0 alice /root|alice" "0 ghost /root|ghost" "0 root /root|" "0 '' /root|" "1001 alice /home/bob|"; do
    args="${case%|*}" want="${case#*|}"
    eval "set -- $args"
    got="$(invoker_of "$@" 2>&1)" || true
    if [ "$got" = "invoker=$want" ]; then
        pass "invoking user for euid=$1 user='$2': '${want}'"
    else
        fail "invoking user for euid=$1 user='$2'" "want: invoker=$want" "got:  $got"
    fi
done

# Sourcing config.sh resolves for the real process, so these run what a user
# runs. set -u must not trip on an unset HOME.
got="$(env -u HOME -u SUDO_USER -u DOAS_USER -u BALLER_INSTALL_DIR -u BALLER_SYSTEM_INSTALL_DIR \
    -u BALLER_USER_INSTALL_DIR PATH="$WORK/stub:$PATH" bash -c '
        source "$1"
        echo "dirs=${BALLER_INSTALL_DIRS[*]}|owned=${BALLER_OWNED_INSTALL_DIRS[*]}|owner=$BALLER_INSTALL_OWNER|for_user=$BALLER_INSTALL_FOR_USER|warning=$BALLER_INSTALL_WARNING"
    ' _ "$LINUX_DIR/config.sh" 2>&1)" || true
expect "sourced with HOME unset" "$got" "$S" "" "" 0 "HOME is not set"

# Which variable names the invoking user is only observable as root.
if [ "$EUID" -eq 0 ]; then
    # sourced_as <VAR=value...>
    function sourced_as() {
        env -u SUDO_USER -u DOAS_USER -u BALLER_INSTALL_DIR -u BALLER_SYSTEM_INSTALL_DIR \
            -u BALLER_USER_INSTALL_DIR HOME=/root PATH="$WORK/stub:$PATH" "$@" bash -c '
                source "$1"
                echo "dirs=${BALLER_INSTALL_DIRS[*]}|owned=${BALLER_OWNED_INSTALL_DIRS[*]}|owner=$BALLER_INSTALL_OWNER|for_user=$BALLER_INSTALL_FOR_USER|warning=$BALLER_INSTALL_WARNING"
            ' _ "$LINUX_DIR/config.sh"
    }
    expect "sourced as root with DOAS_USER" "$(sourced_as DOAS_USER=alice)" \
        "$S $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
    expect "sourced as root: SUDO_USER wins over DOAS_USER" "$(sourced_as SUDO_USER=alice DOAS_USER=ghost)" \
        "$S $H/.local/bin" "$H/.local/bin" "1000:1000" 1 ""
else
    skip "SUDO_USER/DOAS_USER precedence when sourced (needs root)"
fi

# ---------------------------------------------------------------------------
# build.sh release / dist / install / uninstall
# ---------------------------------------------------------------------------

missing=""
for tool in cc strip readelf tar; do
    command -v "$tool" >/dev/null 2>&1 || missing="$missing $tool"
done

if [ -n "$missing" ]; then
    skip "build.sh cases (missing:$missing)"
else
    REPO="$WORK/repo"
    TRIPLE=x86_64-unknown-linux-gnu
    mkdir -p "$REPO/build/linux" "$WORK/fake" "$WORK/tmp" "$WORK/home/tester"
    cp "$LINUX_DIR/build.sh" "$LINUX_DIR/config.sh" "$LINUX_DIR/install.sh" "$LINUX_DIR/uninstall.sh" \
        "$REPO/build/linux/"
    printf '[package]\nname = "baller"\nversion = "0.0.0"\n' > "$REPO/Cargo.toml"

    cat > "$WORK/fake/baller.c" <<'C'
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--sleep") == 0) {
        sleep(60);
        return 0;
    }
    printf("fake baller %d\n", VERSION);
    return 0;
}
C
    cc -g -DVERSION=1 -o "$WORK/fake/baller-1" "$WORK/fake/baller.c"
    cc -g -DVERSION=2 -o "$WORK/fake/baller-2" "$WORK/fake/baller.c"

    # Stands in for cargo: `build` copies $FAKE_ELF to where cargo would
    # write baller, relative to the working directory as cargo's output is.
    cat > "$WORK/fake/cargo" <<'CARGO'
#!/bin/sh
echo "cargo $*" >> "$FAKE_CARGO_LOG"
[ "$1" = build ] || exit 0
shift
profile=debug
triple=""
while [ $# -gt 0 ]; do
    case "$1" in
        --release) profile=release ;;
        --target) triple="$2/"; shift ;;
    esac
    shift
done
out="${CARGO_TARGET_DIR:-target}/$triple$profile/baller"
mkdir -p "$(dirname "$out")"
cp "$FAKE_ELF" "$out"
CARGO
    chmod +x "$WORK/fake/cargo"

    SYS="$WORK/sys"
    USR="$WORK/user"
    LOG="$WORK/cargo.log"
    OUT="$WORK/out"
    ERR="$WORK/err"

    # build <args...>: run the scratch build.sh with the install dirs under
    # $WORK; extra VAR=value settings go first: build VAR=value -- <args>.
    function build() {
        local settings=()
        while [ $# -gt 0 ] && [ "$1" != "--" ]; do
            settings+=("$1")
            shift
        done
        shift
        : > "$LOG"
        env -u CARGO_TARGET_DIR -u BALLER_INSTALL_DIR -u BALLER_OUTPUT_DIR -u BALLER_TARGET \
            -u BALLER_PROFILE -u SUDO_USER -u DOAS_USER \
            PATH="$WORK/fake:$PATH" HOME="$WORK/home/tester" TMPDIR="$WORK/tmp" \
            BALLER_SYSTEM_INSTALL_DIR="$SYS" BALLER_USER_INSTALL_DIR="$USR" \
            FAKE_ELF="$WORK/fake/baller-1" FAKE_CARGO_LOG="$LOG" \
            "${settings[@]}" bash "$REPO/build/linux/build.sh" "$@" > "$OUT" 2> "$ERR"
    }

    # Whether $1 is an ELF file without a symbol table, which is what strip
    # removes and cargo's release output keeps.
    function is_stripped() {
        readelf -h "$1" >/dev/null 2>&1 && ! readelf -S "$1" | grep -q '\.symtab'
    }

    function is_unstripped() {
        readelf -h "$1" >/dev/null 2>&1 && readelf -S "$1" | grep -q '\.symtab'
    }

    # Whether files $1 and $2 have the same bytes. Not cmp: diffutils is not
    # in every minimal image (Fedora's), coreutils is.
    function same_bytes() {
        [ "$(sha256sum < "$1")" = "$(sha256sum < "$2")" ]
    }

    function tmp_is_empty() {
        [ -z "$(ls -A "$WORK/tmp")" ]
    }

    function reset_install_dirs() {
        chmod -R u+w "$SYS" "$USR" 2>/dev/null || true
        rm -rf -- "$SYS" "$USR"
    }

    # release, default target dir
    if build -- release \
        && is_unstripped "$REPO/target/$TRIPLE/release/baller" \
        && is_stripped "$REPO/build/linux/dist/baller"; then
        pass "release writes a stripped dist/baller and leaves cargo's output alone"
    else
        fail "release writes a stripped dist/baller and leaves cargo's output alone" "$(cat "$OUT" "$ERR")"
    fi

    # dist
    rm -rf -- "$WORK/unpacked"
    mkdir -p "$WORK/unpacked"
    if build -- dist \
        && [ "$(tar -tzf "$REPO/build/linux/dist/baller.tar.gz")" = "baller" ] \
        && tar -xzf "$REPO/build/linux/dist/baller.tar.gz" -C "$WORK/unpacked" \
        && is_stripped "$WORK/unpacked/baller"; then
        pass "dist tars the stripped binary as its only member, baller"
    else
        fail "dist tars the stripped binary as its only member, baller" "$(cat "$OUT" "$ERR")"
    fi

    # CARGO_TARGET_DIR, relative (to the repository) and absolute. With no
    # target/ in the repository, anything still reading it fails.
    for target_dir in reltarget "$WORK/abstarget"; do
        case "$target_dir" in
            /*) built="$target_dir/$TRIPLE/release/baller" ;;
            *) built="$REPO/$target_dir/$TRIPLE/release/baller" ;;
        esac
        rm -rf -- "$REPO/target" "$REPO/build/linux/dist" "$WORK/unpacked"
        mkdir -p "$WORK/unpacked"
        reset_install_dirs

        if build CARGO_TARGET_DIR="$target_dir" -- release \
            && is_unstripped "$built" && is_stripped "$REPO/build/linux/dist/baller" \
            && [ ! -e "$REPO/target" ]; then
            pass "release honours CARGO_TARGET_DIR=$target_dir"
        else
            fail "release honours CARGO_TARGET_DIR=$target_dir" "$(cat "$OUT" "$ERR")"
        fi

        if build CARGO_TARGET_DIR="$target_dir" -- dist \
            && tar -xzf "$REPO/build/linux/dist/baller.tar.gz" -C "$WORK/unpacked" \
            && is_stripped "$WORK/unpacked/baller"; then
            pass "dist honours CARGO_TARGET_DIR=$target_dir"
        else
            fail "dist honours CARGO_TARGET_DIR=$target_dir" "$(cat "$OUT" "$ERR")"
        fi

        # The binary is already built, so install must find it and not run cargo.
        if build CARGO_TARGET_DIR="$target_dir" -- install \
            && [ ! -s "$LOG" ] \
            && grep -q "^Installing $built (built " "$OUT" \
            && is_stripped "$SYS/baller" && is_stripped "$USR/baller" \
            && same_bytes "$SYS/baller" "$USR/baller" \
            && [ "$(stat -c %a "$USR/baller")" = 755 ] \
            && tmp_is_empty; then
            pass "install honours CARGO_TARGET_DIR=$target_dir, names the binary, installs it stripped"
        else
            fail "install honours CARGO_TARGET_DIR=$target_dir, names the binary, installs it stripped" \
                "$(cat "$OUT" "$ERR")" "cargo log: $(cat "$LOG")" "tmp: $(ls -A "$WORK/tmp")"
        fi
    done

    # A plain install with nothing built builds first, as it always has.
    rm -rf -- "$REPO/target" "$WORK/abstarget" "$REPO/reltarget"
    reset_install_dirs
    if build -- install \
        && grep -q "Running release build first" "$OUT" \
        && grep -q "^cargo build --release" "$LOG" \
        && is_stripped "$USR/baller"; then
        pass "install as a plain user with no binary builds it first"
    else
        fail "install as a plain user with no binary builds it first" "$(cat "$OUT" "$ERR")"
    fi

    # Replacing a running copy: cp fails with ETXTBSY, install replaces it.
    "$USR/baller" --sleep &
    SLEEPER=$!
    if build FAKE_ELF="$WORK/fake/baller-2" -- release && build -- install \
        && [ "$("$USR/baller")" = "fake baller 2" ] && [ "$("$SYS/baller")" = "fake baller 2" ] \
        && tmp_is_empty; then
        pass "install replaces a running baller"
    else
        fail "install replaces a running baller" "$(cat "$OUT" "$ERR")"
    fi
    kill "$SLEEPER" 2>/dev/null || true
    wait "$SLEEPER" 2>/dev/null || true
    SLEEPER=""

    # A symlink at the destination is replaced, not written through.
    echo "precious" > "$WORK/victim"
    rm -f -- "$USR/baller"
    ln -s "$WORK/victim" "$USR/baller"
    if build -- install && [ ! -L "$USR/baller" ] && is_stripped "$USR/baller" \
        && [ "$(cat "$WORK/victim")" = "precious" ]; then
        pass "install replaces a symlink planted at the destination"
    else
        fail "install replaces a symlink planted at the destination" "$(cat "$OUT" "$ERR")"
    fi

    # Nor is a symlink to a directory: `install` alone would write a file
    # inside it and report the symlink's path as installed.
    mkdir -p "$WORK/linked"
    rm -f -- "$USR/baller"
    ln -s "$WORK/linked" "$USR/baller"
    if build -- install && [ ! -L "$USR/baller" ] && is_stripped "$USR/baller" \
        && [ -z "$(ls -A "$WORK/linked")" ]; then
        pass "install replaces a symlink to a directory instead of writing into it"
    else
        fail "install replaces a symlink to a directory instead of writing into it" \
            "$(cat "$OUT" "$ERR")" "linked: $(ls -A "$WORK/linked")"
    fi

    # A real directory there is the user's, and is left alone.
    rm -f -- "$USR/baller"
    mkdir -p "$USR/baller"
    if build -- install \
        && grep -q "$USR/baller is a directory, not replacing it" "$ERR" \
        && grep -qx "Failed (see the error above): $USR" "$ERR" \
        && [ -d "$USR/baller" ] && [ -z "$(ls -A "$USR/baller")" ] && is_stripped "$SYS/baller"; then
        pass "install leaves a directory at the destination alone and says so"
    else
        fail "install leaves a directory at the destination alone and says so" "$(cat "$OUT" "$ERR")"
    fi
    rm -rf -- "$USR/baller"

    # A user directory that is the system directory under another name is
    # installed once.
    reset_install_dirs
    mkdir -p "$SYS"
    ln -s "$SYS" "$USR"
    if build -- install \
        && grep -qx "Installed $SYS/baller" "$OUT" \
        && grep -qx "Skipped $USR/baller: $USR is $SYS" "$OUT" \
        && is_stripped "$SYS/baller"; then
        pass "a user directory that is the system directory is installed once"
    else
        fail "a user directory that is the system directory is installed once" "$(cat "$OUT" "$ERR")"
    fi
    rm -f -- "$USR"

    # A directory that cannot be written is a privilege problem; anything
    # else is not, and must not be reported as one. Root can write anywhere.
    if [ "$EUID" -ne 0 ]; then
        reset_install_dirs
        mkdir -p "$WORK/ro"
        chmod 0555 "$WORK/ro"
        if build BALLER_USER_INSTALL_DIR="$WORK/ro/bin" -- install \
            && grep -qx "Skipped (needs elevated privileges): $WORK/ro/bin" "$ERR" \
            && grep -q "Re-run with sudo" "$ERR" && is_stripped "$SYS/baller" \
            && tmp_is_empty; then
            pass "an unwritable directory is skipped as needing privileges"
        else
            fail "an unwritable directory is skipped as needing privileges" "$(cat "$OUT" "$ERR")"
        fi
        chmod 0755 "$WORK/ro"
    else
        skip "an unwritable directory is skipped as needing privileges (root can write anywhere)"
    fi

    reset_install_dirs
    echo "not a directory" > "$WORK/afile"
    if build BALLER_USER_INSTALL_DIR="$WORK/afile/bin" -- install \
        && grep -qx "Failed (see the error above): $WORK/afile/bin" "$ERR" \
        && ! grep -q "needs elevated privileges" "$ERR" \
        && [ "$(grep -c . "$ERR")" -gt 1 ] && is_stripped "$SYS/baller"; then
        pass "a failure sudo would not fix is reported with the tool's own error"
    else
        fail "a failure sudo would not fix is reported with the tool's own error" "$(cat "$OUT" "$ERR")"
    fi

    reset_install_dirs
    if ! build BALLER_SYSTEM_INSTALL_DIR="$WORK/afile/sys" BALLER_USER_INSTALL_DIR="$WORK/afile/bin" -- install \
        && grep -qx "Error: nothing was installed" "$ERR" && tmp_is_empty; then
        pass "install fails when nothing was installed, and leaves no temp file"
    else
        fail "install fails when nothing was installed, and leaves no temp file" "$(cat "$OUT" "$ERR")"
    fi

    reset_install_dirs
    build -- install || true
    if build -- uninstall && [ ! -e "$SYS/baller" ] && [ ! -e "$USR/baller" ] \
        && grep -q "Uninstalled successfully" "$OUT"; then
        pass "uninstall removes both copies"
    else
        fail "uninstall removes both copies" "$(cat "$OUT" "$ERR")"
    fi
    if ! build -- uninstall && grep -q "No baller binary found" "$OUT"; then
        pass "uninstall with nothing installed fails"
    else
        fail "uninstall with nothing installed fails" "$(cat "$OUT" "$ERR")"
    fi

    if build -- help && grep -q "/usr/local/bin and" "$OUT" && grep -q "~/.local/bin" "$OUT"; then
        pass "help names both install directories"
    else
        fail "help names both install directories" "$(cat "$OUT" "$ERR")"
    fi
fi

echo ""
if [ "$failures" -ne 0 ]; then
    echo "$failures failed, $passed passed"
    exit 1
fi
echo "all $passed passed"
