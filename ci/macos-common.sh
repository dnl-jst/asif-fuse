# Helpers for the macOS side of the round trip, sourced by make-fixtures-macos.sh and
# verify-macos.sh. macOS ships bash 3.2: no associative arrays, no mapfile.
# shellcheck shell=bash

# shellcheck source=ci/test-passphrases.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/test-passphrases.sh"

die() { echo "error: $*" >&2; exit 1; }

# The whole disk of the image attached last (/dev/diskN) and the mount point of its volume, if it
# has one. Empty when nothing is attached.
DISK=
VOLUME=

# piped PASS COMMAND...: run COMMAND with the passphrase that the function PASS prints (see
# ci/test-passphrases.sh) on its standard input; with PASS empty, with no input. The command must
# carry --stdinpassphrase exactly when PASS is set: write it as ${PASS:+--stdinpassphrase}.
piped() {
    local pass=$1
    shift
    if [ -n "$pass" ]; then "$pass" | "$@"; else "$@" < /dev/null; fi
}

# Mount points under /Volumes, sorted.
volumes() { mount | sed -n 's|^/dev/[^ ]* on \(/Volumes/.*\) (.*$|\1|p' | LC_ALL=C sort; }

# attach_image IMAGE volume|none [SCRATCH [PASS]]: attach IMAGE with Apple's tools and set DISK;
# with "volume", wait for the volume to be mounted and set VOLUME. SCRATCH is a directory for two
# lists. PASS names the function that prints the passphrase of an encrypted image.
attach_image() {
    local image=$1 want=$2 scratch=${3:-${TMPDIR:-/tmp}} pass=${4:-} log i
    DISK=
    VOLUME=
    volumes > "$scratch/volumes-before"
    if [ "$want" = volume ]; then
        if ! log=$(piped "$pass" diskutil image attach ${pass:+--stdinpassphrase} "$image" 2>&1)
        then
            printf '%s\n' "$log" >&2
            return 1
        fi
    elif [ -n "$pass" ]; then
        # The way the format was examined: diskutil's --noMount works for encrypted images.
        if ! log=$(piped "$pass" diskutil image attach --noMount --stdinpassphrase "$image" 2>&1)
        then
            printf 'diskutil image attach --noMount --stdinpassphrase: %s\n' "$log" >&2
            return 1
        fi
    else
        # Without a file system `diskutil image attach` refuses: "Disk Image has no mountable file
        # system". Which option attaches without mounting is not documented anywhere we found, so
        # try diskutil's and then hdiutil's, and show diskutil's help if the first one fails.
        if ! log=$(diskutil image attach --noMount "$image" 2>&1); then
            printf 'diskutil image attach --noMount: %s\n' "$log" >&2
            diskutil image attach --help >&2 2>&1 || true
            if ! log=$(hdiutil attach -nomount "$image" 2>&1); then
                printf 'hdiutil attach -nomount: %s\n' "$log" >&2
                return 1
            fi
        fi
    fi
    printf '%s\n' "$log"
    DISK=$(awk 'match($0, /\/dev\/disk[0-9]+/) { print substr($0, RSTART, RLENGTH); exit }' <<< "$log")
    [ -n "$DISK" ] || { echo "no disk in the output of diskutil image attach" >&2; return 1; }
    [ "$want" = volume ] || return 0
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        volumes > "$scratch/volumes-after"
        VOLUME=$(comm -13 "$scratch/volumes-before" "$scratch/volumes-after" | awk 'NR == 1')
        [ -n "$VOLUME" ] && return 0
        sleep 1
    done
    echo "no volume of $image appeared after $i seconds" >&2
    return 1
}

# Eject the disk attached last; fails if it is still there afterwards.
detach_image() {
    local i
    [ -n "$DISK" ] || return 0
    for i in 1 2 3 4 5; do
        diskutil eject "$DISK" || true
        if ! diskutil info "$DISK" > /dev/null 2>&1; then
            DISK=
            VOLUME=
            return 0
        fi
        sleep 2
    done
    echo "$DISK is still attached after $i attempts to eject it" >&2
    return 1
}

# Checksums of all files and symbolic links on the volume mounted at $1, paths relative to it, in
# the format of `shasum -a 256` and `sha256sum`. Leaves out what macOS adds on its own.
volume_sums() {
    (cd "$1" && find . \( -name .fseventsd -o -name .Spotlight-V100 -o -name .Trashes \
        -o -name .TemporaryItems -o -name .DocumentRevisions-V100 \) -prune \
        -o \( -type f -o -type l \) ! -name .DS_Store -print0 |
        LC_ALL=C sort -z | xargs -0 shasum -a 256)
}

# The images that ci/modify-linux.sh must deliver, each with what is compared on macOS: raw
# (NAME.raw-sha256, the whole content), files (NAME.sha256, the files on its volume) or both.
# Those with "-enc-" in the name are encrypted (pass_for in ci/test-passphrases.sh).
EXPECTED_IMAGES="apple-blank-linux:raw linux-blank:raw linux-from-raw:raw,files
    apple-files-linux:files apple-deleted-linux:files apple-large-linux:files linux-apfs:files
    apple-enc-blank-linux:raw linux-enc-blank:raw linux-enc-from-raw:raw,files
    apple-enc-files-linux:files linux-enc-apfs:files"

# missing_from DIR: the name of each expected file that DIR lacks, one per line; nothing if it
# has them all. Without its image, the lists of an image are not named.
missing_from() {
    local entry name kinds
    for entry in $EXPECTED_IMAGES; do
        name=${entry%%:*}
        kinds=,${entry#*:},
        if [ ! -f "$1/$name.asif" ]; then
            echo "$name.asif"
            continue
        fi
        case $kinds in *,raw,*) [ -f "$1/$name.raw-sha256" ] || echo "$name.raw-sha256" ;; esac
        case $kinds in *,files,*) [ -f "$1/$name.sha256" ] || echo "$name.sha256" ;; esac
    done
}
