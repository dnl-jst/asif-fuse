#!/usr/bin/env bash
# Run the tests that need root: real loop devices and the real APFS driver.
#
#   sudo scripts/root-tests.sh [LOGFILE]
#
# Builds as the user who called sudo, so target/ never gets files of root. Everything the tests
# create lives in one private temporary directory, and cleaning up only touches processes, mounts
# and loop devices that belong to it. The output also goes to LOGFILE, written as that user.
#
# sudo does not pass on the environment, so set these variables behind it, as in
# `sudo ASIF_TEST_IMAGES=/some/dir scripts/root-tests.sh`:
#   ASIF_TEST_IMAGES  directory with the sample images (default: next to the repository)
#   ASIF_REQUIRE_ALL  1: skipped tests count as failures, for CI
#
# Exit status: 0 if no test failed. The last line says how many were skipped.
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
    # In a session of its own: whatever ends us must not end it before we have cleaned up.
    # With -p it goes on writing the file if the terminal is gone.
    export -f as_user
    export user home
    exec > >(exec setsid bash -c 'as_user tee -i -p -- "$1"' bash "$1") 2>&1
    tee_pid=$!
fi

work=
tests_pid=

# Pids of everything that works for the tests: they all inherit our TMPDIR. Only asif starts its
# programs without it, but as arguments these have paths in our directory.
our_processes() {
    local dir pid
    for dir in /proc/[0-9]*; do
        pid=${dir#/proc/}
        if tr '\0' '\n' 2>/dev/null < "$dir/environ" | grep -qxF "TMPDIR=$work"; then
            echo "$pid"
        else
            tr '\0' '\n' 2>/dev/null < "$dir/cmdline" | awk -v work="$work/" '
                NR == 1 { sub(".*/", ""); known = /^(losetup|mount|apfs-fuse)$/ }
                index($0, work) == 1 { ours = 1 }
                END { exit !(known && ours) }' && echo "$pid"
        fi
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

left_over() { our_processes; our_mounts '='; our_mounts '!='; our_loops; }

# Remove everything that belongs to our directory. Fails if something had to be removed.
remove_left_over() {
    local item round found=0
    # A process that we end may have started another one or finished its last step meanwhile, so
    # look until there is nothing.
    for round in 1 2 3 4 5 6 7 8 9 10; do
        [ -n "$(left_over)" ] || return "$found"
        found=1
        # First the processes: without the servers blocked programs get an error and can end.
        for item in $(our_processes); do
            echo "left over: process $item ($(tr '\0' ' ' 2>/dev/null < "/proc/$item/cmdline"))"
            kill -KILL "$item" 2>/dev/null
        done
        while IFS= read -r item; do
            [ -z "$item" ] || { echo "left over: mount $item"; umount -l -- "$item"; }
        done <<< "$(our_mounts '!=')"
        for item in $(our_loops); do echo "left over: $item"; losetup --detach "$item"; done
        while IFS= read -r item; do
            [ -z "$item" ] || { echo "left over: mount $item"; umount -l -- "$item"; }
        done <<< "$(our_mounts '=')"
        sleep 0.5
    done
    return 1
}

clean_up() {
    local status=$?
    # Nothing may interrupt this, not even a closed terminal.
    trap '' INT TERM HUP PIPE
    trap - EXIT
    if [ -n "$tests_pid" ]; then
        kill -TERM "$tests_pid" 2>/dev/null
        wait "$tests_pid" 2>/dev/null
    fi
    if [ -n "$work" ]; then
        remove_left_over
        if [ -n "$(left_over)" ]; then
            echo "root-tests: could not remove everything, $work is kept:"
            left_over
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
trap 'exit 143' TERM
trap 'exit 129' HUP
trap 'exit 141' PIPE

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
if ! remove_left_over; then
    echo "the tests left something behind"
    [ "$status" != 0 ] || status=1
fi
if [ "$status" != 0 ]; then
    echo "last messages of the APFS driver:"
    dmesg 2>/dev/null | grep -i apfs | tail -n 15
    echo "FAILED (status $status), $skipped skipped"
elif [ "$skipped" != 0 ] && [ "${ASIF_REQUIRE_ALL:-}" = 1 ]; then
    echo "FAILED, $skipped skipped although ASIF_REQUIRE_ALL=1"
    status=1
elif [ "$skipped" != 0 ]; then
    echo "PASSED, $skipped skipped"
else
    echo "PASSED"
fi
exit "$status"
