#!/bin/bash
# First job of the round trip (.github/workflows/macos-roundtrip.yml): create the images that the
# Linux job writes to, with Apple's own tools, on macOS 26 or later.
#
#   ci/make-fixtures-macos.sh OUTDIR
#
# OUTDIR must not exist yet. For each image NAME it writes NAME.asif; for those with an APFS
# volume NAME.sha256, the checksums of all files on the volume with paths relative to its root;
# for the small ones NAME.raw, Apple's own conversion to a raw disk image. All content is
# artificial: random bytes and generated text.
#
#   apple-files    256 MB, APFS: random data, many small files, empty files, accented names,
#                  symbolic links, a deep directory
#   apple-deleted  the same, plus files that were written and deleted again
#   apple-large    500 GB nominal size, APFS, the same files
#   apple-blank    136 GB nominal size, no file system; larger than what one table of an image
#                  with chunks of 1 MiB addresses (126 GiB), so writing at its end needs a new table
set -euo pipefail
unset CDPATH

here=$(cd -- "$(dirname -- "$0")" && pwd -P)
# shellcheck source=ci/macos-common.sh
. "$here/macos-common.sh"

[ $# = 1 ] || { echo "usage: $0 OUTDIR" >&2; exit 2; }
[ ! -e "$1" ] || die "$1 exists already"
mkdir -p -- "$1"
out=$(cd -- "$1" && pwd -P)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/asif-fixtures.XXXXXXXX")

clean_up() {
    local status=$?
    trap - EXIT
    detach_image || status=1
    rm -rf -- "$scratch"
    exit "$status"
}
trap clean_up EXIT

# Files of all kinds in the directory $1.
populate() {
    local dir=$1 i
    head -c 8000000 /dev/urandom > "$dir/random.bin"
    mkdir "$dir/small" "$dir/empty" "$dir/naïve café"
    mkdir -p "$dir/nested/a/b/c"
    for i in $(seq 1 300); do echo "small file $i from macOS" > "$dir/small/f$i.txt"; done
    for i in 1 2 3 4 5; do : > "$dir/empty/e$i"; done
    echo "accented name from macOS" > "$dir/naïve café/crème brûlée.txt"
    echo "deep in the tree" > "$dir/nested/a/b/c/deep.txt"
    ln -s random.bin "$dir/link-to-random"
    ln -s "../naïve café/crème brûlée.txt" "$dir/nested/link-to-accented"
}

# Files that are written, saved and deleted again, so their blocks were in use once.
write_and_delete() {
    local dir=$1 i
    mkdir "$dir/deleted"
    head -c 6000000 /dev/urandom > "$dir/deleted/random.bin"
    for i in $(seq 1 60); do echo "deleted file $i" > "$dir/deleted/d$i.txt"; done
    sync
    rm -r -- "$dir/deleted" "$dir/small/f1.txt" "$dir/small/f2.txt"
    sync
}

# apfs NAME SIZE [extra]: an image with an APFS volume and files on it.
apfs() {
    local name=$1 size=$2 extra=${3:-} image=$out/$1.asif
    echo "== $name: APFS, $size"
    diskutil image create blank --fs APFS --format ASIF --size "$size" "$image"
    attach_image "$image" volume "$scratch"
    echo "mounted at $VOLUME"
    populate "$VOLUME"
    [ -z "$extra" ] || "$extra" "$VOLUME"
    sync
    volume_sums "$VOLUME" > "$out/$name.sha256"
    echo "$(grep -c . "$out/$name.sha256") checksums"
    detach_image
    # Mounted again, the volume must still have what was written.
    attach_image "$image" volume "$scratch"
    (cd "$VOLUME" && shasum -a 256 -c "$out/$name.sha256" > "$scratch/check") ||
        { grep -v ': OK$' "$scratch/check" >&2; die "$name: checksums differ after mounting again"; }
    detach_image
}

raw() {
    echo "== $1: Apple's conversion to RAW"
    diskutil image create from --format RAW "$out/$1.asif" "$out/$1.raw"
    ls -l "$out/$1.raw"
}

sw_vers
uname -m
apfs apple-files 256m
apfs apple-deleted 256m write_and_delete
apfs apple-large 500g
echo "== apple-blank: no file system, 136g"
diskutil image create blank --fs none --format ASIF --size 136g "$out/apple-blank.asif"
raw apple-files
raw apple-deleted
for image in "$out"/*.asif; do
    echo "== diskutil image info $(basename "$image")"
    diskutil image info "$image"
done
ls -l "$out"
