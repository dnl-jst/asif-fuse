#!/usr/bin/env bash
# Throughput of asif with and without encryption. Runs without root; needs FUSE.
#
# Usage: scripts/bench.sh DATA WORKDIR
#
#   DATA     a raw disk image to use as test data; its size a multiple of 512. Random data, so
#            that nothing is skipped as zeros:  head -c 2G /dev/urandom > data.raw
#   WORKDIR  scratch directory on the file system to measure; new or empty. It needs room for
#            about three times DATA. Do not use a tmpfs.
#
# Environment: REPS (rounds, default 3), ASIF (the binary, default target/release/asif; build it
# with "cargo build --release --locked").
#
# Every result line: <case> <wall s> <user s> <sys s> <MB/s> [server: user s, sys s]
# User and sys are those of the measured command, not of the server behind a FUSE mount; the
# server's columns count from its "attach" on, so "overwrite" includes "write new".
# DATA is read from the page cache after the first pass; compare medians of several rounds.
set -euo pipefail
export LC_ALL=C
TIMEFORMAT='%R %U %S'

die() {
  echo "bench.sh: $*" >&2
  exit 1
}

[ "$(id -u)" != 0 ] || die "do not run as root; it needs no root"
[ $# = 2 ] || die "usage: scripts/bench.sh DATA WORKDIR"
asif=${ASIF:-$(dirname "$0")/../target/release/asif}
reps=${REPS:-3}
pass=bench-passphrase # protects only the scratch images of this run
[ -x "$asif" ] || die "$asif is not an executable; run: cargo build --release --locked"
[[ $reps =~ ^[1-9][0-9]*$ ]] || die "REPS must be a positive number"
[ -f "$1" ] || die "$1 is not a file"
raw=$(realpath -- "$1")
size=$(stat -c %s -- "$raw")

made_work=
if [ -e "$2" ]; then
  [ -d "$2" ] || die "$2 is not a directory"
  [ -z "$(ls -A -- "$2")" ] || die "$2 is not empty"
else
  mkdir -- "$2"
  made_work=1
fi
work=$(cd -- "$2" && pwd -P)
mnt=$work/mnt
attached=

cleanup() {
  if [ -n "$attached" ] && ! "$asif" unmount "$mnt" >/dev/null; then
    echo "bench.sh: could not unmount $mnt; leaving $work" >&2
    return
  fi
  rm -f -- "$work/err" "$work/copy.raw" "$work/out.raw" \
    "$work/plain.asif" "$work/enc.asif" "$work/w.asif"
  if [ -d "$mnt" ]; then rmdir -- "$mnt"; fi
  if [ -n "$made_work" ]; then rmdir -- "$work"; fi
}
trap cleanup EXIT
mkdir -- "$mnt"

# t CASE CMD...: time the command and print the result line (without a newline).
t() {
  local name=$1 out wall user sys
  shift
  if ! out=$({ time "$@" >/dev/null 2>"$work/err"; } 2>&1); then
    echo "$name FAILED" >&2
    cat "$work/err" >&2
    return 1
  fi
  read -r wall user sys <<<"$out"
  awk -v n="$name" -v w="$wall" -v u="$user" -v s="$sys" -v b="$size" \
    'BEGIN { printf "%-28s %7s %7s %7s %8.0f", n, w, u, s, (w > 0 ? b / 1000000 / w : 0) }'
}

# User and system time in seconds of the server of image $1.
server_cpu() {
  local pid
  for pid in $(pgrep -f -- __serve); do
    if tr '\0' '\n' 2>/dev/null <"/proc/$pid/cmdline" | grep -qxF -- "$1"; then
      awk -v t="$(getconf CLK_TCK)" '{ printf "%.2f %.2f", $14 / t, $15 / t }' "/proc/$pid/stat"
      return
    fi
  done
  echo "- -"
}

# with_pass ENC SUBCOMMAND ARG...: run asif, with the passphrase on stdin if ENC is 1.
with_pass() {
  local enc=$1 cmd=$2
  shift 2
  if [ "$enc" = 1 ]; then
    printf %s "$pass" | "$asif" "$cmd" --stdin-passphrase "$@"
  else
    "$asif" "$cmd" "$@"
  fi
}

attach() { # attach IMAGE ENC [OPTION...]
  local img=$1 enc=$2
  shift 2
  with_pass "$enc" attach "$@" "$img" "$mnt" >/dev/null 2>"$work/err" || {
    cat "$work/err" >&2
    return 1
  }
  attached=1
}

detach() {
  "$asif" unmount "$mnt" >/dev/null
  attached=
}

# The timed steps. In a function that "t" runs, "set -e" is off: chain with "&&".
copy_raw() {
  cp --reflink=never -- "$raw" "$work/copy.raw" && sync -f "$work/copy.raw"
}
from_raw() { # from_raw ENC IMAGE
  local options=()
  if [ "$1" = 1 ]; then options=(--encrypt); fi
  with_pass "$1" from-raw "${options[@]}" "$raw" "$2" && sync -f "$2"
}
to_raw() { # to_raw ENC IMAGE
  with_pass "$1" to-raw "$2" "$work/out.raw" && sync -f "$work/out.raw"
}

echo "data: $raw, $size bytes; reps: $reps; columns: wall user sys MB/s [server user sys]"
for r in $(seq "$reps"); do
  echo "== round $r"
  t "baseline dd read (cache)" dd if="$raw" of=/dev/null bs=1M
  echo
  t "baseline cp+sync" copy_raw
  echo
  rm -f -- "$work/copy.raw"

  for enc in 0 1; do
    tag=plain
    if [ "$enc" = 1 ]; then tag=enc; fi
    img=$work/$tag.asif
    t "from-raw $tag" from_raw "$enc" "$img"
    echo
    t "to-raw $tag" to_raw "$enc" "$img"
    echo
    cmp -- "$raw" "$work/out.raw"
    rm -f -- "$work/out.raw"

    # Read through FUSE, with a fresh server each time so that nothing is cached.
    for bs in 1M 128k; do
      attach "$img" "$enc"
      t "attach read $tag bs=$bs" dd if="$mnt/disk.raw" of=/dev/null bs="$bs"
      echo " $(server_cpu "$img")"
      detach
    done

    # Write through FUSE into a new empty image (allocating), then overwrite it.
    options=()
    if [ "$enc" = 1 ]; then options=(--encrypt); fi
    with_pass "$enc" create "${options[@]}" --size "$size" "$work/w.asif" >/dev/null 2>"$work/err" ||
      { cat "$work/err" >&2; exit 1; }
    attach "$work/w.asif" "$enc" --experimental-write
    for step in "write new" "overwrite"; do
      t "attach $step $tag" dd if="$raw" of="$mnt/disk.raw" bs=1M conv=notrunc,fsync
      echo " $(server_cpu "$work/w.asif")"
    done
    detach
    rm -f -- "$work/w.asif" "$img"
  done
done
