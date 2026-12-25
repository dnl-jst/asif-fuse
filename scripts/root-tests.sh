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
# Processes that cannot be ended are reported with their pids; the directory stays then.
#
# Exit status: 0 if no test failed, 124 after the time limit. The last line says how many were
# skipped.
set -uo pipefail
unset CDPATH

LIMIT=900 # seconds for all tests together
GRACE=5 # seconds for processes to end after they were told to

die() { echo "root-tests: $*" >&2; exit 2; }

work=
tests_pid=
tee_pid=
before=
declare -A held=() # loop device -> our open descriptor
declare -A backing=() # loop device -> inode and device number of its file
declare -A unsure=() # loop device -> why it was not detached
declare -A known=() # pid -> start time and command line of the processes that were ours

# Whether $work is our private directory. Everything below selects by this path and acts as root,
# so without a yes from here nothing may be selected or removed.
is_work_dir() {
    [[ ${work:-} =~ ^/var/tmp/asif-root-tests\.[A-Za-z0-9]{8}$ ]] &&
        [ ! -L "$work" ] && [ -d "$work" ] && [ "$(stat -c %u -- "$work")" = 0 ]
}

refuse() { echo "root-tests: refusing to clean up: '${work:-}' is not our directory"; }

# Whether a line of the input is $1. Unlike grep -q it reads all of it: whoever stops at the first
# match closes the pipe early, and with pipefail the writer that gets SIGPIPE turns the match into
# a failure.
has_line() {
    local text
    text=$(cat)
    [[ $'\n'$text$'\n' == *$'\n'"$1"$'\n'* ]]
}

# Pids of everything that works for the tests: they all inherit our TMPDIR. Only asif starts its
# programs without it, but as arguments these have paths in our directory.
our_processes() {
    local dir pid
    is_work_dir || return 1
    for dir in /proc/[0-9]*; do
        pid=${dir#/proc/}
        if tr '\0' '\n' 2>/dev/null < "$dir/environ" | has_line "TMPDIR=$work"; then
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
    is_work_dir || return 1
    awk -v work="$work/" -v want="$1" '
        index($5, work) == 1 {
            for (i = 6; $i != "-"; i++);
            if (($(i + 1) == "fuse.asif") == (want == "=")) print $5
        }' /proc/self/mountinfo | tac
}

our_loops() {
    local file name
    is_work_dir || return 1
    for file in /sys/block/loop*/loop/backing_file; do
        [ -r "$file" ] || continue
        IFS= read -r name < "$file" || continue
        case $name in "$work"/*) file=${file#/sys/block/}; echo "/dev/${file%%/*}" ;; esac
    done
}

loops_of_others() {
    local file name
    is_work_dir || return 1
    for file in /sys/block/loop*/loop/backing_file; do
        [ -r "$file" ] || continue
        IFS= read -r name < "$file" || continue
        case $name in "$work"/*) ;; *) echo "$file $name" ;; esac
    done
}

is_server() { tr '\0' '\n' 2>/dev/null < "/proc/$1/cmdline" | sed -n 2p | grep -qx __serve; }

start_of() {
    local line
    { IFS= read -r line < "/proc/$1/stat"; } 2>/dev/null || return 1
    # Field 22; the name in field 2 may contain anything.
    read -ra line <<< "${line##*) }"
    echo "${line[19]-}"
}

# Whether a thread of process $1 is left. After a signal its main thread may be a zombie while
# another one still waits in the kernel.
is_alive() {
    local task line
    for task in "/proc/$1/task"/*/stat; do
        { IFS= read -r line < "$task"; } 2>/dev/null || continue
        case ${line##*) } in Z* | X*) ;; *) return 0 ;; esac
    done
    return 1
}

# Note who is ours. A process that waits in the kernel loses its command line and environment
# as soon as it is killed, so nobody would recognise it later.
remember() {
    local pid start before
    for pid in $(our_processes); do
        start=$(start_of "$pid") || continue
        before=${known[$pid]-}
        [ "${before%% *}" = "$start" ] ||
            known[$pid]="$start $(tr '\0\n' '  ' 2>/dev/null < "/proc/$pid/cmdline")"
    done
}

# Those of them that are still there, and our own commands that did not end, with their pids.
# Only for messages and for waiting: nothing is ever killed because it is in this list.
still_running() {
    local pid start command
    is_work_dir || return 1
    {
        for pid in "${!known[@]}"; do echo "$pid ${known[$pid]}"; done
        cat -- "$work/stuck" 2>/dev/null
    } | while read -r pid start command; do
        [ "$(start_of "$pid")" = "$start" ] && is_alive "$pid" && echo "$pid ($command)"
    done
}

# Wait at most $1 seconds until the command after that succeeds.
wait_for() {
    local end=$((SECONDS + $1))
    shift
    until "$@"; do
        [ "$SECONDS" -lt "$end" ] || return 1
        sleep 0.2
    done
}

all_ended() { [ -z "$(still_running)" ]; }
has_ended() { ! is_alive "$1"; }

# Run a command that may never come back, because it needs the answer of a server. Its output
# goes through files: whoever reads a pipe would wait for all who hold it.
bounded() {
    local limit=$1 pid status=124
    shift
    is_work_dir || return 1
    "$@" > "$work/out" 2> "$work/err" < /dev/null &
    pid=$!
    if wait_for "$limit" has_ended "$pid"; then
        wait "$pid"
        status=$?
    else
        echo "$pid $(start_of "$pid") $*" >> "$work/stuck"
        kill -KILL "$pid" 2>/dev/null
    fi
    cat -- "$work/out"
    cat -- "$work/err" >&2
    return "$status"
}

# Whoever waits for a server gets an error and can end when the server is gone.
kill_servers() {
    local pid
    for pid in $(our_processes); do
        is_server "$pid" || continue
        echo "ending server $pid"
        kill -KILL "$pid" 2>/dev/null
    done
}

# End the tests, also if they wait for a server that does not answer.
stop_tests() {
    [ -n "$tests_pid" ] || return 0
    remember
    kill -TERM "$tests_pid" 2>/dev/null
    if ! wait_for "$GRACE" no_tests_left; then
        echo "root-tests: the tests do not end:"
        still_running
        kill_servers
        wait_for "$GRACE" all_ended
    fi
    # If it has not ended by now, still_running knows it.
    has_ended "$tests_pid" && wait "$tests_pid" 2>/dev/null
    tests_pid=
}

no_tests_left() {
    # Not with grep -q: it would close the pipe early, and with pipefail that looks like success.
    # shellcheck disable=SC2143 # for the reason above
    [ -z "$(still_running | grep -v ' __serve ')" ]
}

left_over() { our_processes; our_mounts '='; our_mounts '!='; our_loops; }

backing_of() {
    bounded 5 losetup --list --noheadings --raw --output BACK-INO,BACK-MAJ:MIN "$1" 2>/dev/null
}

can_open() { : < "$1"; }

# Open all our loop devices. While one is open, the kernel does not give it to another file. The
# path is no proof later: once the mount namespace of a test is gone, it is just /disk.raw.
hold_loops() {
    local node fd=
    for node in $(our_loops); do
        [ -z "${held[$node]:-}" ] || continue
        # The first one after a change of the partitions reads them from the device.
        if ! bounded 5 can_open "$node" 2>/dev/null || ! { exec {fd}< "$node"; } 2>/dev/null; then
            unsure[$node]="could not be opened"
        elif our_loops | has_line "$node"; then
            held[$node]=$fd
            backing[$node]=$(backing_of "$node")
            unset "unsure[$node]"
        else
            exec {fd}<&-
        fi
    done
}

# Detach exactly the loop devices that are held.
detach_loops() {
    local node fd='' now name
    for node in "${!held[@]}"; do
        fd=${held[$node]}
        now=$(backing_of "$node")
        name=
        IFS= read -r name 2>/dev/null < "/sys/block/${node#/dev/}/loop/backing_file"
        case $name in "$work"/* | /disk.raw | '') ;; *) now=other ;; esac
        # No answer is normal without the server; the open device is proof enough then.
        if [ "$now" = other ] ||
            { [ -n "$now" ] && [ -n "${backing[$node]}" ] && [ "$now" != "${backing[$node]}" ]; }; then
            unsure[$node]="has another file now"
        else
            echo "left over: $node"
            bounded 10 losetup --detach "$node"
        fi
        exec {fd}<&-
        unset "held[$node]" "backing[$node]"
        [ -z "${unsure[$node]:-}" ] || continue
        # It is released when its last user is gone.
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            [ -e "/sys/block/${node#/dev/}/loop/backing_file" ] || continue 2
            sleep 0.2
        done
        unsure[$node]="is still in use"
    done
}

# Loop devices that may be ours, but that we must not touch, with the reason.
unsure_loops() {
    local node line
    for node in "${!unsure[@]}"; do
        [ ! -e "/sys/block/${node#/dev/}/loop/backing_file" ] || echo "$node ${unsure[$node]}"
    done
    # Such a path means that its mount is gone. It could as well be an image of the user.
    loops_of_others | grep -vxF -- "$before" | while IFS= read -r line; do
        [ "${line#* }" != /disk.raw ] || {
            line=${line#/sys/block/}
            echo "/dev/${line%%/*} is new and has a file on a mount that is gone"
        }
    done
}

unmount_all() {
    local item
    while IFS= read -r item; do
        [ -z "$item" ] || { echo "left over: mount $item"; bounded 10 umount -l -- "$item"; }
    done <<< "$(our_mounts "$1")"
}

# Remove everything that belongs to our directory. Fails if something had to be removed, or if
# processes stay: then nothing below them is touched, as that would block as well.
remove_left_over() {
    local item found=0 seen now
    is_work_dir || { refuse; return 1; }
    # A process that we end may have finished its last step meanwhile, so look until there is
    # nothing.
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        [ -n "$(left_over)" ] || [ "${#held[@]}" != 0 ] || return "$found"
        found=1
        # Nobody may create another loop device between looking for them and ending everything.
        # The servers go on, as whoever opens a device may need them.
        seen=
        for _ in 1 2 3 4 5; do
            now=$(our_processes)
            [ "$now" != "$seen" ] || break
            seen=$now
            for item in $now; do is_server "$item" || kill -STOP "$item" 2>/dev/null; done
        done
        remember
        hold_loops
        # First the processes: without the servers blocked programs get an error and can end.
        for item in $(our_processes); do
            echo "left over: process $item ($(tr '\0' ' ' 2>/dev/null < "/proc/$item/cmdline"))"
            kill -KILL "$item" 2>/dev/null
        done
        wait_for "$((2 * GRACE))" all_ended || return 1
        unmount_all '!='
        detach_loops
        unmount_all '='
        all_ended || return 1
        sleep 0.5
    done
    return 1
}

remove_work_dir() {
    is_work_dir || { refuse; return 1; }
    rm -rf --one-file-system -- "$work"
}

# Called by on_exit with the status with which the script ends, while all signals are ignored.
clean_up() {
    local status=$1
    trap - EXIT
    [ -z "$work" ] || hold_loops
    if [ -n "$work" ]; then
        stop_tests
        remove_left_over
        if [ -n "$(unsure_loops)" ]; then
            echo "root-tests: not detached; look at them with \`losetup --list\`:"
            unsure_loops
            [ "$status" != 0 ] || status=1
        fi
        if [ -n "$(left_over)" ] || ! all_ended; then
            echo "root-tests: could not remove everything, $work is kept:"
            still_running | sed 's/^/still running: process /'
            left_over
            [ "$status" != 0 ] || status=1
        else
            remove_work_dir || status=1
        fi
    fi
    if [ -n "$tee_pid" ]; then
        exec 1>&3 2>&4 3>&- 4>&-
        # It ends with the last process that has our output.
        wait_for "$GRACE" has_ended "$tee_pid" && wait "$tee_pid" 2>/dev/null
    fi
    exit "$status"
}

# Nothing may interrupt the cleanup, not even a closed terminal, so signals are ignored before it
# begins. Called by the EXIT trap with the status, which the first command here would overwrite.
on_exit() {
    trap '' INT TERM HUP PIPE
    clean_up "$1"
}

# A signal ends the script through clean_up. The same signal often comes twice, from the terminal
# and passed on by sudo or timeout, and Control-C may be pressed again. Running in clean_up, a
# second `exit` would end it at once, so from the first signal on all of them are ignored.
on_signal() {
    trap '' INT TERM HUP PIPE
    exit "$1"
}

set_traps() {
    trap 'on_exit "$?"' EXIT
    trap 'on_signal 130' INT
    trap 'on_signal 143' TERM
    trap 'on_signal 129' HUP
    trap 'on_signal 141' PIPE
}

# Only the functions, for crates/asif-cli/tests/root_script.rs.
[ "${BASH_SOURCE[0]}" = "$0" ] || return 0

[ "$(id -u)" = 0 ] || die "needs root; run it with sudo"
[ $# -le 1 ] || die "usage: sudo $0 [LOGFILE]"
user=${SUDO_USER:-root}
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P) || exit 2
owner=$(stat -c %U -- "$repo/Cargo.toml") || exit 2
[ "$user" = "$owner" ] || die "the repository belongs to $owner; run this with sudo as that user"
if [ -n "${ASIF_TEST_IMAGES+set}" ]; then
    # The tests run in another directory, so a relative path would mean something else there.
    [ -d "$ASIF_TEST_IMAGES" ] || die "ASIF_TEST_IMAGES: no such directory: '$ASIF_TEST_IMAGES'"
    ASIF_TEST_IMAGES=$(cd -- "$ASIF_TEST_IMAGES" && pwd -P) || die "cannot enter ASIF_TEST_IMAGES"
    export ASIF_TEST_IMAGES
fi
home=$(getent passwd "$user" | cut -d: -f6)

as_user() {
    runuser -u "$user" -- env -u SUDO_UID -u SUDO_GID -u SUDO_USER -u SUDO_COMMAND \
        HOME="$home" PATH="$home/.cargo/bin:/usr/local/bin:/usr/bin:/bin" "$@"
}

if [ $# = 1 ]; then
    # Opened by the user, so root never writes to a path that somebody else controls.
    # shellcheck disable=SC2016 # $1 is expanded by the inner shell
    as_user sh -c ': > "$1"' sh "$1" || die "cannot write to $1"
    exec 3>&1 4>&2
    # In a session of its own: whatever ends us must not end it before we have cleaned up.
    # With -p it goes on writing the file if the terminal is gone.
    export -f as_user
    export user home
    # shellcheck disable=SC2016 # $1 is expanded by the inner shell
    exec > >(exec setsid bash -c 'as_user tee -i -p -- "$1"' bash "$1") 2>&1
    tee_pid=$!
fi

set_traps

echo "== build as $user"
messages=$(cd -- "$repo" && as_user cargo test --locked -p asif-cli --test mount_root --no-run \
    --message-format=json) || die "the build failed"
binary=$(printf '%s\n' "$messages" | grep '"name":"mount_root"' |
    sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
[ -x "$binary" ] || die "the build did not produce the test program"

work=$(mktemp -d /var/tmp/asif-root-tests.XXXXXXXX) || die "cannot create a temporary directory"
# The mount table shows real paths, so a link in there would hide everything from the cleanup.
[ "$(cd -- "$work" && pwd -P)" = "$work" ] || die "/var/tmp must not be a link"
is_work_dir || die "$work is not a private directory"
chmod 755 "$work" # the tests check that a normal user reaches the files
before=$(loops_of_others)

echo "== system"
echo "kernel $(uname -r), $(losetup --version)"
echo "apfs module: $(modinfo -F version apfs 2>/dev/null || echo none)," \
    "apfs-fuse: $(PATH=/usr/sbin:/usr/bin:/sbin:/bin command -v apfs-fuse || echo none)"
echo "commit $(as_user git -C "$repo" rev-parse --short HEAD 2>/dev/null || echo unknown)"

echo "== tests (at most $LIMIT s)"
# In the background, as the shell only handles signals between two commands. `timeout` is only
# for the case that this script is killed.
(cd -- "$repo/crates/asif-cli" &&
    TMPDIR=$work exec timeout -k 10 "$((LIMIT + 60))" "$binary" --ignored --test-threads=1) \
    > "$work/output" 2>&1 &
tests_pid=$!
tail -n +1 -f --pid="$tests_pid" "$work/output" &
tail_pid=$!
if wait_for "$LIMIT" has_ended "$tests_pid"; then
    wait "$tests_pid"
    status=$?
    tests_pid=
else
    echo "root-tests: the time limit was reached"
    status=124
    stop_tests
fi
# It ends together with `timeout`.
wait_for "$GRACE" has_ended "$tail_pid" || kill "$tail_pid" 2>/dev/null
wait "$tail_pid" 2>/dev/null

echo "== result"
skipped=$(grep -c 'skipped: ' "$work/output")
[ "$skipped" = 0 ] || { echo "$skipped skipped:"; grep -o 'skipped: .*' "$work/output"; }
after=$(loops_of_others)
if [ "$before" != "$after" ]; then
    echo "note: loop devices of other programs changed meanwhile:"
    diff <(echo "$before") <(echo "$after")
fi
if ! remove_left_over || [ -n "$(unsure_loops)" ]; then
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
