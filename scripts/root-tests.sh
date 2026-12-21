#!/usr/bin/env bash
# Run the tests that need root: real loop devices and the real APFS driver.
#
#   sudo scripts/root-tests.sh [LOGFILE]
#
# Builds as the user who called sudo, so target/ never gets files of root. Everything the tests
# create lives in one private temporary directory, and cleaning up only touches processes, mounts
# and loop devices that belong to it. The output also goes to LOGFILE, written as that user.
#
# ASIF_TEST_IMAGES: directory with the sample images (default: next to the repository).
# Exit status: 0 if all tests passed. Skipped tests are listed at the end.
set -uo pipefail

LIMIT=900 # seconds for all tests together

die() { echo "root-tests: $*" >&2; exit 2; }

[ "$(id -u)" = 0 ] || die "needs root; run it with sudo"
[ $# -le 1 ] || die "usage: sudo $0 [LOGFILE]"
user=${SUDO_USER:-root}
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P) || exit 2
owner=$(stat -c %U -- "$repo/Cargo.toml") || exit 2
[ "$user" = "$owner" ] || die "the repository belongs to $owner; run this with sudo as that user"
home=$(getent passwd "$user" | cut -d: -f6)

as_user() {
    runuser -u "$user" -- env -u SUDO_UID -u SUDO_GID -u SUDO_USER -u SUDO_COMMAND \
        HOME="$home" PATH="$home/.cargo/bin:/usr/local/bin:/usr/bin:/bin" "$@"
}

tee_pid=
if [ $# = 1 ]; then
    # Opened by the user, so root never writes to a path that somebody else controls.
    as_user sh -c ': > "$1"' sh "$1" || die "cannot write to $1"
    exec 3>&1 4>&2
    exec > >(as_user tee -i -- "$1") 2>&1
    tee_pid=$!
fi

work=
tests_pid=

# Pids of asif servers that work in our directory.
our_servers() {
    local dir
    for dir in /proc/[0-9]*; do
        tr '\0' '\n' 2>/dev/null < "$dir/cmdline" | awk -v work="$work/" '
            NR == 2 && $0 == "__serve" { server = 1 }
            index($0, work) == 1 { ours = 1 }
            END { exit !(server && ours) }' && echo "${dir#/proc/}"
    done
}

# Mount points in our directory, newest first; $1: only (=) or without (!=) type fuse.asif.
our_mounts() {
    awk -v work="$work/" -v want="$1" '
        index($5, work) == 1 {
            for (i = 6; $i != "-"; i++);
            if (($(i + 1) == "fuse.asif") == (want == "=")) print $5
        }' /proc/self/mountinfo | tac
}

our_loops() {
    local file name
    for file in /sys/block/loop*/loop/backing_file; do
        [ -r "$file" ] || continue
        IFS= read -r name < "$file" || continue
        case $name in "$work"/*) file=${file#/sys/block/}; echo "/dev/${file%%/*}" ;; esac
    done
}

loops_of_others() {
    local file name
    for file in /sys/block/loop*/loop/backing_file; do
        [ -r "$file" ] || continue
        IFS= read -r name < "$file" || continue
        case $name in "$work"/*) ;; *) echo "$file $name" ;; esac
    done
}

clean_up() {
    local status=$? item left
    trap '' INT TERM HUP
    trap - EXIT
    if [ -n "$tests_pid" ]; then
        kill -TERM "$tests_pid" 2>/dev/null
        wait "$tests_pid" 2>/dev/null
    fi
    if [ -n "$work" ]; then
        if [ "$status" = 0 ] && [ -n "$(our_mounts '='; our_mounts '!='; our_loops)" ]; then
            echo "root-tests: the tests passed, but left something behind"
            status=1
        fi
        # First the servers: without them blocked programs get an error and can end.
        for item in $(our_servers); do echo "left over: server $item"; kill -KILL "$item"; done
        our_mounts '!=' | while IFS= read -r item; do
            echo "left over: mount $item"; umount -l -- "$item"
        done
        for item in $(our_loops); do echo "left over: $item"; losetup --detach "$item"; done
        our_mounts '=' | while IFS= read -r item; do
            echo "left over: mount $item"; umount -l -- "$item"
        done
        sleep 0.2
        left=$(our_mounts '='; our_mounts '!='; our_loops; our_servers)
        if [ -n "$left" ]; then
            echo "root-tests: could not remove: $left"
            echo "root-tests: $work is kept"
            status=1
        else
            rm -rf --one-file-system -- "$work"
        fi
    fi
    if [ -n "$tee_pid" ]; then
        exec 1>&3 2>&4 3>&- 4>&-
        wait "$tee_pid" 2>/dev/null
    fi
    exit "$status"
}
trap clean_up EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

echo "== build as $user"
messages=$(cd -- "$repo" && as_user cargo test --locked -p asif-cli --test mount_root --no-run \
    --message-format=json) || die "the build failed"
binary=$(printf '%s\n' "$messages" | grep '"name":"mount_root"' |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
[ -x "$binary" ] || die "the build did not produce the test program"

work=$(mktemp -d /var/tmp/asif-root-tests.XXXXXXXX) || die "cannot create a temporary directory"
work=$(cd -- "$work" && pwd -P) # as in the mount table
chmod 755 "$work" # the tests check that a normal user reaches the files
before=$(loops_of_others)

echo "== system"
echo "kernel $(uname -r), $(losetup --version)"
echo "apfs module: $(modinfo -F version apfs 2>/dev/null || echo none)," \
    "apfs-fuse: $(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v apfs-fuse || echo none)"
echo "commit $(as_user git -C "$repo" rev-parse --short HEAD 2>/dev/null || echo unknown)"

echo "== tests (at most $LIMIT s)"
# In the background, as the shell only handles signals at once while it waits.
(cd -- "$repo/crates/asif-cli" &&
    TMPDIR=$work exec timeout -k 10 "$LIMIT" "$binary" --ignored --test-threads=1) \
    > "$work/output" 2>&1 &
tests_pid=$!
tail -n +1 -f --pid="$tests_pid" "$work/output" &
tail_pid=$!
wait "$tests_pid"
status=$?
tests_pid=
wait "$tail_pid"

echo "== result"
skipped=$(grep -c 'skipped: ' "$work/output")
[ "$skipped" = 0 ] || { echo "$skipped skipped:"; grep -o 'skipped: .*' "$work/output"; }
[ "$status" != 124 ] || echo "the time limit was reached"
after=$(loops_of_others)
if [ "$before" != "$after" ]; then
    echo "note: loop devices of other programs changed meanwhile:"
    diff <(echo "$before") <(echo "$after")
fi
if [ "$status" = 0 ]; then
    echo "PASSED"
else
    echo "FAILED (status $status); last messages of the APFS driver:"
    dmesg 2>/dev/null | grep -i apfs | tail -n 15
fi
exit "$status"
