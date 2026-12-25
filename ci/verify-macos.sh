#!/bin/bash
# Last job of the round trip (.github/workflows/macos-roundtrip.yml): check on macOS, with Apple's
# tools, every image that ci/modify-linux.sh wrote or created.
#
#   ci/verify-macos.sh DIR
#
# For each DIR/NAME.asif:
#   - `diskutil image info` must read it, and report it encrypted exactly when NAME has "-enc-"
#     in it. Encrypted images get their passphrase (ci/test-passphrases.sh) on standard input in
#     every command, `--stdinpassphrase`; apart from that they are checked like the others;
#   - with NAME.raw-sha256 ("CHECKSUM  SIZE"): Apple's view of the whole content must have that
#     checksum. Up to 8 GiB through `diskutil image create from --format RAW`; larger images, which
#     would not fit on the runner's disk as raw files, are attached and their disk is read (only
#     for images without a volume, which macOS would otherwise write to when mounting);
#   - with NAME.sha256: mounted with `diskutil image attach`, `diskutil verifyVolume` and every
#     checksum must pass; then macOS writes more files, ejects, mounts again and checks everything
#     again, its own files included.
# Every image that ci/modify-linux.sh must deliver has to be there (EXPECTED_IMAGES in
# ci/macos-common.sh): a step that failed under Linux must not make the check smaller.
# Every image is checked even after a failure; the exit status is 1 if anything failed.
set -uo pipefail
unset CDPATH

here=$(cd -- "$(dirname -- "$0")" && pwd -P)
# shellcheck source=ci/macos-common.sh
. "$here/macos-common.sh"

RAW_LIMIT=$((8 * 1024 * 1024 * 1024))

[ $# = 1 ] || { echo "usage: $0 DIR" >&2; exit 2; }
dir=$(cd -- "$1" && pwd -P) || exit 2
scratch=$(mktemp -d "${TMPDIR:-/tmp}/asif-verify.XXXXXXXX") || exit 2
passed=0
failed=0

clean_up() {
    local status=$?
    trap - EXIT
    detach_image || status=1
    rm -rf -- "$scratch"
    exit "$status"
}
trap clean_up EXIT

ok() { echo "  OK    $*"; passed=$((passed + 1)); }
bad() { echo "  FAIL  $*"; failed=$((failed + 1)); }

# step TEXT COMMAND...: run it, count the result, show the end of its output on failure.
step() {
    local text=$1
    shift
    if "$@" > "$scratch/output" 2>&1; then
        ok "$text"
    else
        bad "$text (exit status $?)"
        tail -n 20 "$scratch/output" | sed 's/^/        /'
        return 1
    fi
}

# compare LIST: all checksums of LIST on the mounted volume.
compare() {
    local total good
    total=$(grep -c . "$1")
    (cd "$VOLUME" && shasum -a 256 -c "$1") > "$scratch/output" 2>&1
    good=$(grep -c ': OK$' "$scratch/output")
    if [ "$good" = "$total" ] && [ "$total" -gt 0 ]; then
        ok "$good of $total checksums"
    else
        bad "$good of $total checksums"
        grep -v ': OK$' "$scratch/output" | head -n 20 | sed 's/^/        /'
    fi
}

# content_sum IMAGE SIZE PASS: write the checksum of Apple's view of the content of IMAGE, whose
# nominal size is SIZE, to $scratch/sum. PASS: see attach_image.
content_sum() {
    local pass=$3
    rm -f -- "$scratch/content.raw" "$scratch/sum"
    if [ "$2" -le "$RAW_LIMIT" ]; then
        piped "$pass" diskutil image create from ${pass:+--stdinpassphrase} --format RAW "$1" \
            "$scratch/content.raw" || return 1
        shasum -a 256 < "$scratch/content.raw" | cut -d' ' -f1 > "$scratch/sum" || return 1
        rm -f -- "$scratch/content.raw"
    else
        attach_image "$1" none "$scratch" "$pass" || return 1
        sudo dd if="/dev/r${DISK#/dev/}" bs=4m | shasum -a 256 | cut -d' ' -f1 > "$scratch/sum" ||
            { detach_image; return 1; }
        detach_image
    fi
}

check_content() { # IMAGE NAME PASS
    local want size got how="RAW conversion"
    read -r want size < "$dir/$2.raw-sha256"
    if [ "$size" -gt "$RAW_LIMIT" ]; then
        how="disk read"
        if [ -f "$dir/$2.sha256" ]; then
            bad "content: too large for a RAW conversion, and attaching would mount its volume"
            return
        fi
    fi
    if step "Apple's view of the content ($how)" content_sum "$1" "$size" "$3"; then
        got=$(cat "$scratch/sum")
        if [ "$got" = "$want" ]; then ok "content is $want"; else
            bad "content is $got, expected $want"; fi
    fi
}

# Files that macOS adds to the mounted volume.
write_files() {
    local i
    mkdir -p "$VOLUME/from-macos" || return 1
    for i in $(seq 1 20); do
        echo "file $i from macOS" > "$VOLUME/from-macos/m$i.txt" || return 1
    done
    head -c 3000000 /dev/urandom > "$VOLUME/from-macos/random.bin" || return 1
    echo "accented name from macOS" > "$VOLUME/from-macos/déjà vu.txt" || return 1
    sync
}

check_files() { # IMAGE NAME PASS
    local image=$1 name=$2 pass=$3
    step "attach" attach_image "$image" volume "$scratch" "$pass" || { detach_image; return 0; }
    echo "        volume $VOLUME on $DISK"
    compare "$dir/$name.sha256"
    step "diskutil verifyVolume" diskutil verifyVolume "$VOLUME"
    step "macOS writes 22 files" write_files
    cp -- "$dir/$name.sha256" "$scratch/after.sha256"
    (cd "$VOLUME" && find ./from-macos -type f -print0 | LC_ALL=C sort -z | xargs -0 shasum -a 256) \
        >> "$scratch/after.sha256" || bad "checksums of the new files"
    step "eject" detach_image || return 0
    step "attach again" attach_image "$image" volume "$scratch" "$pass" ||
        { detach_image; return 0; }
    compare "$scratch/after.sha256"
    step "diskutil verifyVolume after macOS wrote" diskutil verifyVolume "$VOLUME"
    step "eject" detach_image
}

sw_vers
uname -m
found=0
for image in "$dir"/*.asif; do
    [ -e "$image" ] || continue
    found=$((found + 1))
    name=$(basename "$image" .asif)
    pass=$(pass_for "$name")
    echo
    echo "== $name${pass:+ (encrypted)}"
    if step "diskutil image info" piped "$pass" diskutil image info ${pass:+--stdinpassphrase} \
        "$image"; then
        sed 's/^/        /' "$scratch/output"
        # A Linux image that should be encrypted and is not would otherwise pass all the same.
        if grep -q 'Is Encrypted: 1' "$scratch/output"; then
            if [ -n "$pass" ]; then ok "encrypted"; else bad "encrypted, but should not be"; fi
        elif [ -n "$pass" ]; then
            bad "not encrypted according to diskutil image info"
        fi
    fi
    [ -f "$dir/$name.raw-sha256" ] || [ -f "$dir/$name.sha256" ] || bad "nothing to compare with"
    if [ -f "$dir/$name.raw-sha256" ]; then check_content "$image" "$name" "$pass"; fi
    if [ -f "$dir/$name.sha256" ]; then check_files "$image" "$name" "$pass"; fi
done
[ "$found" -gt 0 ] || bad "no images in $dir"
echo
echo "== expected from Linux"
missing=$(missing_from "$dir")
if [ -z "$missing" ]; then
    ok "all images and lists are there"
else
    while IFS= read -r file; do bad "missing: $file"; done <<< "$missing"
fi
echo
echo "== $found images: $passed passed, $failed failed"
[ "$failed" = 0 ]
