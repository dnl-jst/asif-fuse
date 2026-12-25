#!/usr/bin/env bash
# Linux job of the round trip (.github/workflows/macos-roundtrip.yml): write to the images that
# macOS created, create new ones, and record what macOS must find in them.
#
#   ci/modify-linux.sh STEP DIR
#
# DIR/apple holds the images of ci/make-fixtures-macos.sh. Everything for macOS goes to
# DIR/linux: the images, NAME.sha256 (checksums of the files on an APFS volume, paths relative to
# its root) and NAME.raw-sha256 (checksum and size in bytes of the whole content, for images that
# ci/verify-macos.sh compares as a raw disk). DIR/tools holds the tools built here, DIR/work
# temporary files. The steps, in the order of the workflow:
#
#   raw      asif to-raw of Apple's images must be byte-identical to Apple's own RAW conversion
#   block    write patterns into apple-blank through `asif attach --experimental-write`, discard
#            ranges, write its last sectors and behind the first table (no root)
#   new      `asif create` and patterns; `asif from-raw` of Apple's RAW conversion (no root)
#   tools    build mkfs.apfs of apfsprogs at a fixed commit and install it as /usr/sbin/mkfs.apfs
#            (sudo): asif looks up programs only in /usr/sbin, /usr/bin, /sbin and /bin, never in
#            PATH. Ubuntu 24.04's package apfsprogs is a snapshot from 2023, older than v0.2.1.
#   module   build the kernel module linux-apfs-rw at a fixed commit and load it (sudo)
#   files    change, rename, delete and add files with `asif mount --experimental-write` in
#            Apple's APFS images and in a new image of `asif create --apfs` (sudo; needs
#            "tools" and "module")
#   corrupt  control test: change one byte of linux-blank after its checksum was recorded, so
#            that ci/verify-macos.sh must fail
#   check    asif check of every image
#
# ASIF names the asif binary (default: target/release/asif). Steps that need root use sudo for
# exactly the commands that do.
set -euo pipefail
unset CDPATH

APFSPROGS_COMMIT=3721463ba7f539e532907bc1d10ed5b9a97d0449 # v0.2.1
LINUX_APFS_RW_COMMIT=80f5db04ecd3b240fee4c67829a5b5465f11f63f # v0.3.22
MIB=1048576
GIB=$((1024 * MIB))
# What one table of an image with chunks of 1 MiB and sectors of 512 bytes addresses: 63 chunk
# groups of 2048 chunks.
TABLE_BYTES=$((63 * 2048 * MIB))

die() { echo "error: $*" >&2; exit 1; }

[ $# = 2 ] || die "usage: $0 STEP DIR"
step=$1
mkdir -p -- "$2"
root=$(cd -- "$2" && pwd -P)
apple=$root/apple
out=$root/linux
tools=$root/tools
work=$root/work
asif=$(realpath -- "${ASIF:-target/release/asif}")
[ -x "$asif" ] || die "$asif is not executable"
mkdir -p "$out" "$tools"
rm -rf -- "$work"
mkdir "$work" "$work/mnt"
mounted= # user or root while something is attached or mounted at $work/mnt

clean_up() {
    local status=$?
    trap - EXIT
    if [ -n "$mounted" ]; then
        echo "unmounting $work/mnt after a failure" >&2
        if [ "$mounted" = root ]; then
            sudo "$asif" unmount "$work/mnt" || status=1
        else
            "$asif" unmount "$work/mnt" || status=1
        fi
    fi
    if [ "$status" = 0 ]; then rm -rf -- "$work"; fi
    exit "$status"
}
trap clean_up EXIT

sha() { sha256sum < "$1" | cut -d' ' -f1; }

# Size in bytes of the image $1, from asif info; fails unless its chunks are 1 MiB.
image_size() {
    local info
    info=$("$asif" info "$1")
    grep -qx "Chunk size:  $MIB bytes" <<< "$info" || die "$1: chunks are not 1 MiB: $info"
    sed -n 's/^Size: *\([0-9]*\) bytes.*/\1/p' <<< "$info"
}

# Fixed pseudo-random bytes: $2 bytes, determined by the text $1.
pattern() {
    head -c "$2" /dev/zero | openssl enc -aes-128-ctr -nosalt -pbkdf2 -pass "pass:$1"
}

# apply TARGET < OPERATIONS: lines "write OFFSET LENGTH" (a pattern that depends on the offset)
# and "discard OFFSET LENGTH". The same operations on a sparse file give the expected content.
apply() {
    local target=$1 op offset length
    while read -r op offset length; do
        case $op in
            write)
                pattern "at-$offset" "$length" |
                    dd of="$target" bs=1M seek="$offset" oflag=seek_bytes conv=notrunc status=none
                ;;
            discard) fallocate --punch-hole --offset "$offset" --length "$length" "$target" ;;
            *) die "unknown operation $op" ;;
        esac
    done
}

# block_level IMAGE OPERATIONS: apply them through asif attach and to a sparse file of the same
# size, compare asif to-raw with that file and record the checksum for macOS.
block_level() {
    local image=$1 ops=$2 name size want got
    name=$(basename "$image" .asif)
    size=$(image_size "$image")
    truncate -s "$size" "$work/expected.raw"
    apply "$work/expected.raw" <<< "$ops"
    mounted=user
    "$asif" attach --experimental-write "$image" "$work/mnt"
    apply "$work/mnt/disk.raw" <<< "$ops"
    "$asif" unmount "$work/mnt"
    mounted=
    "$asif" to-raw "$image" "$work/actual.raw"
    want=$(sha "$work/expected.raw")
    got=$(sha "$work/actual.raw")
    [ "$got" = "$want" ] || die "$name: asif to-raw gives $got, expected $want"
    echo "$want  $size" > "$out/$name.raw-sha256"
    echo "$name: $(grep -c . <<< "$ops") operations, content $want"
    rm -f -- "$work/expected.raw" "$work/actual.raw"
}

# The pattern for apple-blank, whose size is $1.
blank_operations() {
    local size=$1
    [ "$size" -gt $((TABLE_BYTES + 128 * MIB)) ] || die "apple-blank is smaller than one table"
    cat << EOF
write 0 $((4 * MIB))
write $((5 * MIB + 777)) 100000
write $((64 * MIB)) $((8 * MIB))
discard $((65 * MIB)) $((2 * MIB))
discard $((69 * MIB + 4096)) 8192
write $GIB $((2 * MIB))
discard $GIB $((2 * MIB))
write $((TABLE_BYTES - MIB)) $((2 * MIB))
write $((TABLE_BYTES + 64 * MIB)) $MIB
write $((size - 65536)) 65536
discard $((size - 512)) 512
EOF
}

step_raw() {
    local raw name want got
    for raw in "$apple"/*.raw; do
        name=$(basename "$raw" .raw)
        "$asif" to-raw "$apple/$name.asif" "$work/$name.raw"
        want=$(sha "$raw")
        got=$(sha "$work/$name.raw")
        [ "$got" = "$want" ] || die "$name: asif to-raw gives $got, Apple's conversion $want"
        echo "$name: asif to-raw is identical to Apple's conversion ($want)"
        rm -- "$work/$name.raw"
    done
}

step_block() {
    cp -- "$apple/apple-blank.asif" "$out/apple-blank-linux.asif"
    block_level "$out/apple-blank-linux.asif" \
        "$(blank_operations "$(image_size "$out/apple-blank-linux.asif")")"
}

step_new() {
    local size=$((64 * MIB))
    "$asif" create --size "$size" "$out/linux-blank.asif"
    block_level "$out/linux-blank.asif" "write 0 $MIB
write $((3 * MIB + 333)) 70000
write $((10 * MIB)) $((4 * MIB))
discard $((11 * MIB)) $MIB
discard $((12 * MIB + 512)) 1024
write $((size - 4096)) 4096"

    "$asif" from-raw "$apple/apple-files.raw" "$out/linux-from-raw.asif"
    "$asif" to-raw "$out/linux-from-raw.asif" "$work/round.raw"
    cmp -- "$apple/apple-files.raw" "$work/round.raw"
    rm -- "$work/round.raw"
    local sum bytes
    sum=$(sha "$apple/apple-files.raw")
    bytes=$(stat -c %s "$apple/apple-files.raw")
    echo "$sum  $bytes" > "$out/linux-from-raw.raw-sha256"
    cp -- "$apple/apple-files.sha256" "$out/linux-from-raw.sha256"
    echo "linux-from-raw: from Apple's RAW conversion of apple-files"
}

# fetch URL COMMIT DIR: the source at exactly that commit.
fetch() {
    rm -rf -- "$3"
    git init -q "$3"
    git -C "$3" fetch -q --depth 1 "$1" "$2"
    git -C "$3" checkout -q --detach FETCH_HEAD
    [ "$(git -C "$3" rev-parse HEAD)" = "$2" ] || die "$1: not at $2"
}

step_tools() {
    fetch https://github.com/linux-apfs/apfsprogs "$APFSPROGS_COMMIT" "$tools/apfsprogs"
    make -s -C "$tools/apfsprogs/mkapfs"
    if [ -e /usr/sbin/mkfs.apfs ]; then
        cmp -s -- "$tools/apfsprogs/mkapfs/mkapfs" /usr/sbin/mkfs.apfs ||
            die "a different /usr/sbin/mkfs.apfs is installed already"
    else
        sudo install -m 755 -- "$tools/apfsprogs/mkapfs/mkapfs" /usr/sbin/mkfs.apfs
    fi
    /usr/sbin/mkfs.apfs -v
}

step_module() {
    local kernel
    kernel=$(uname -r)
    echo "kernel $kernel"
    if [ ! -d "/lib/modules/$kernel/build" ]; then
        sudo apt-get update -q
        sudo apt-get install -y -q --no-install-recommends "linux-headers-$kernel"
    fi
    fetch https://github.com/linux-apfs/linux-apfs-rw "$LINUX_APFS_RW_COMMIT" "$tools/linux-apfs-rw"
    make -s -C "$tools/linux-apfs-rw"
    grep -qx apfs < <(awk '{ print $NF }' /proc/filesystems) ||
        sudo insmod "$tools/linux-apfs-rw/apfs.ko"
    grep -qx apfs < <(awk '{ print $NF }' /proc/filesystems) || die "the kernel does not know apfs"
    modinfo "$tools/linux-apfs-rw/apfs.ko" | grep -E '^(version|vermagic):'
}

mount_image() { # IMAGE [--experimental-write]
    mounted=root
    sudo "$asif" mount "${@:2}" "$1" "$work/mnt" > /dev/null
}

unmount_image() {
    sudo "$asif" unmount "$work/mnt"
    mounted=
}

volume_sums() {
    (cd "$work/mnt" && find . \( -name .fseventsd -o -name .Spotlight-V100 -o -name .Trashes \
        -o -name .TemporaryItems -o -name .DocumentRevisions-V100 \) -prune \
        -o \( -type f -o -type l \) ! -name .DS_Store -print0 |
        LC_ALL=C sort -z | xargs -0 -r sha256sum)
}

# Change, rename and delete files that ci/make-fixtures-macos.sh created on the mounted volume.
# changed_paths below must name every file whose content this changes or which it deletes.
change_files() {
    local dir=$work/mnt i
    echo "appended on Linux" >> "$dir/nested/a/b/c/deep.txt"
    pattern middle 100000 | dd of="$dir/random.bin" bs=1000 seek=3001 conv=notrunc status=none
    mv -- "$dir/small/f300.txt" "$dir/nested/moved.txt"
    mv -- "$dir/naïve café" "$dir/naïve café renamed"
    # The link into the renamed directory would dangle: point it to the new name.
    rm -- "$dir/nested/link-to-accented"
    ln -s "../naïve café renamed/crème brûlée.txt" "$dir/nested/link-to-accented"
    for i in $(seq 10 59); do rm -- "$dir/small/f$i.txt"; done
    : > "$dir/small/f100.txt"
    echo "no longer empty" > "$dir/empty/e1"
}

# Add files of all kinds to the mounted volume.
add_files() {
    local dir=$work/mnt/linux i
    mkdir -p "$dir/deep/er/still"
    for i in $(seq 1 100); do echo "small file $i from Linux" > "$dir/small-$i.txt"; done
    pattern linux-random 12000000 > "$dir/random.bin"
    : > "$dir/empty"
    echo "accented name from Linux" > "$dir/résumé from Linux.txt"
    echo "the bottom" > "$dir/deep/er/still/end.txt"
    ln -s random.bin "$dir/link-to-random"
}

# The paths, as in a checksum list, of the files whose content change_files changes (a link
# counts with its target) or which it deletes. It also moves small/f300.txt, renames "naïve café"
# and re-points the link into it; their content stays, so they are compared under the new paths.
changed_paths() {
    printf '%s\n' ./nested/a/b/c/deep.txt ./random.bin ./link-to-random ./small/f100.txt ./empty/e1
    seq -f './small/f%g.txt' 10 59
}

# check_untouched APPLE_LIST LINUX_LIST: every file that macOS created and change_files leaves
# alone must still have Apple's checksum, and the deleted ones must be gone. Otherwise damage
# that Linux did to them while writing elsewhere would go into the list and macOS would agree.
# Called behind ||, so set -e does not apply here: every status is checked.
check_untouched() {
    local differing gone count
    [ -s "$1" ] || { echo "Apple's list $1 is missing or empty" >&2; return 1; }
    [ -s "$2" ] || { echo "the list $2 is missing or empty" >&2; return 1; }
    changed_paths | LC_ALL=C sort > "$work/changed" || return 1
    sed -e 's|^\([0-9a-f]\{64\}  \)\./naïve café/|\1./naïve café renamed/|' \
        -e 's|^\([0-9a-f]\{64\}  \)\./small/f300\.txt$|\1./nested/moved.txt|' "$1" |
        awk -v changed="$work/changed" '
            BEGIN { while ((getline line < changed) > 0) skip[line] = 1 }
            !(substr($0, 67) in skip)' | LC_ALL=C sort > "$work/untouched" || return 1
    count=$(grep -c . "$work/untouched") || { echo "no untouched files in $1" >&2; return 1; }
    LC_ALL=C sort -- "$2" > "$work/written" || return 1
    differing=$(LC_ALL=C comm -23 "$work/untouched" "$work/written") || return 1
    gone=$(seq -f './small/f%g.txt' 10 59 | awk -v list="$work/written" '
        BEGIN { while ((getline line < list) > 0) have[substr(line, 67)] = 1 }
        $0 in have') || return 1
    if [ -n "$differing" ] || [ -n "$gone" ]; then
        [ -z "$differing" ] || printf 'changed or missing, though Linux did not touch them:\n%s\n' \
            "$differing" >&2
        [ -z "$gone" ] || printf 'still there, though Linux deleted them:\n%s\n' "$gone" >&2
        return 1
    fi
    echo "$count files of macOS that Linux did not touch are unchanged"
}

# check_new_random LIST: the checksum of linux/random.bin, computed without the volume.
check_new_random() {
    local want
    want=$(pattern linux-random 12000000 | sha256sum | cut -d' ' -f1)
    grep -qxF "$want  ./linux/random.bin" "$1" || die "linux/random.bin is not what was written"
}

# finish NAME [APPLE_LIST]: record the checksums, check them (against Apple's list for the files
# that Linux did not touch), unmount, and compare them on a read-only mount. The list only goes
# to macOS when it is complete and checked: a wrong one would pass there.
finish() {
    volume_sums > "$work/sums"
    check_new_random "$work/sums"
    if [ $# = 2 ]; then
        check_untouched "$2" "$work/sums" || die "$1: files of macOS were damaged"
    fi
    mv -- "$work/sums" "$out/$1.sha256"
    unmount_image
    mount_image "$out/$1.asif"
    volume_sums | cmp - "$out/$1.sha256" || die "$1: checksums differ after mounting again"
    unmount_image
    echo "$1: $(grep -c . "$out/$1.sha256") checksums"
}

step_files() {
    local name
    [ -x /usr/sbin/mkfs.apfs ] || die "/usr/sbin/mkfs.apfs is missing; run the step tools first"
    for name in apple-files apple-deleted apple-large; do
        cp -- "$apple/$name.asif" "$out/$name-linux.asif"
        mount_image "$out/$name-linux.asif" --experimental-write
        change_files
        add_files
        finish "$name-linux" "$apple/$name.sha256"
    done
    "$asif" create --size 300m --apfs LINUXNEW "$out/linux-apfs.asif"
    mount_image "$out/linux-apfs.asif" --experimental-write
    add_files
    finish linux-apfs
}

step_corrupt() {
    local offset=1000 byte
    mounted=user
    "$asif" attach --experimental-write "$out/linux-blank.asif" "$work/mnt"
    byte=$(od -An -tu1 -j "$offset" -N 1 "$work/mnt/disk.raw" | tr -d ' ')
    # shellcheck disable=SC2059 # the format is an octal escape built here
    printf "\\$(printf %03o $((byte ^ 255)))" |
        dd of="$work/mnt/disk.raw" bs=1 seek="$offset" conv=notrunc status=none
    "$asif" unmount "$work/mnt"
    mounted=
    echo "CONTROL TEST: byte $offset of linux-blank changed from $byte to $((byte ^ 255));" \
        "verify on macOS must fail"
}

step_check() {
    local image failed=0
    for image in "$apple"/*.asif "$out"/*.asif; do
        if "$asif" check "$image" > "$work/check" 2>&1; then
            echo "$(basename "$image"): no problems"
        else
            echo "$(basename "$image"): asif check failed:"
            cat "$work/check"
            failed=1
        fi
    done
    return "$failed"
}

case $step in
    raw | block | new | tools | module | files | corrupt | check) "step_$step" ;;
    *) die "unknown step $step" ;;
esac
