# The passphrases of the encrypted images in the round trip (.github/workflows/macos-roundtrip.yml),
# sourced by ci/macos-common.sh (macOS, bash 3.2) and ci/modify-linux.sh (Linux). Test values only:
# the images hold artificial data and are public artifacts.
#
# A passphrase only ever reaches diskutil and asif on their standard input, `pass_xxx | command`,
# never as an argument or in the environment, where `ps` would show it. printf is a shell builtin,
# so its arguments do not show up there either. Both write the bytes without a trailing newline:
# that is how `diskutil ... --stdinpassphrase` was driven when the format was examined, and asif
# reads its standard input to the end and removes at most one trailing newline, so it gets the
# same bytes.
# shellcheck shell=bash

pass_ascii() { printf '%s' 'asif-ci-passphrase-1'; }

# "Prüfung-äöüß-ci" as NFC bytes: ü C3 BC, ä C3 A4, ö C3 B6, ß C3 9F. macOS does not normalise a
# passphrase, it hashes the bytes as given; written with octal escapes so that neither an editor
# nor a checkout can change the form.
pass_nfc() { printf 'Pr\303\274fung-\303\244\303\266\303\274\303\237-ci'; }

# pass_for NAME: the name of the function that prints the passphrase of the image NAME (without
# .asif), or nothing for an image without encryption. Every encrypted image has "-enc-" in its
# name. The non-ASCII passphrase goes in both directions: apple-enc-files is made on macOS (and
# written to on Linux as apple-enc-files-linux), linux-enc-apfs on Linux.
pass_for() {
    case $1 in
        apple-enc-files | apple-enc-files-* | linux-enc-apfs) echo pass_nfc ;;
        *-enc-*) echo pass_ascii ;;
        *) ;;
    esac
}
