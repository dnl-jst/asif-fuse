# Encrypted ASIF images

An ASIF image that macOS creates with a passphrase (`diskutil image create blank --encrypt`)
is an ordinary ASIF file inside the classic `encrcdsa` version 2 container, the one encrypted
DMG images have used for a long time. Its layout is publicly documented by others (for example
the notes and tools around vfdecrypt, dmg2img and libfvde); what follows was checked against
images made on a Mac and adds the one difference found: the data keys are wrapped with AES-192,
not with 3DES as in older DMG images.

This is the reference for the code in `crates/asif/src/encrypted/`.

## How it was found

Black box only, as for plain images (see [format-sources.md](format-sources.md)): sample images
made with Apple's tools, no Apple code looked at.

- **Samples.** On macOS 27.3.1 (build 26C91, arm64), `diskutil image create blank --encrypt
  --stdinpassphrase` made empty and filled images (no file system, a data pattern, APFS) with
  two test passphrases, together with the unencrypted RAW conversions macOS made of them and
  unencrypted twins. A second run made two images with the same non-ASCII passphrase, once in
  NFC and once in NFD bytes. The samples are not part of this repository.
- **Evidence.** A throwaway script that decrypts with the rules below turned two of the samples
  into ASIF files whose `asif to-raw` output is byte-identical to the RAW files macOS made;
  `asif check` found no problems in any of them. The library's ignored test
  `unlocks_macos_samples` (run with `ASIF_TEST_ENCRYPTED` pointing to the samples) unlocks them
  with the right passphrase, refuses the wrong one, and checks that `serialize` of the parsed
  header gives back the header bytes macOS wrote, unchanged.
- **Known-answer tests** in the repository use values this project generated itself,
  cross-checked once with Python's `hashlib.pbkdf2_hmac` and `openssl enc -aes-192-cbc`.

## Layout

The file is the header (16 KiB in every sample) followed by the encrypted bytes of a complete
ASIF file. The ASIF file is unchanged by the encryption: same tables, same metadata. Encrypted
file size = data offset + size of the ASIF file, exactly.

All integers are big endian. Header, at file offset 0:

| Offset | Size | Value | Meaning |
|---|---|---|---|
| 0x00 | 8 | `encrcdsa` | signature |
| 0x08 | 4 | 2 | version |
| 0x0C | 4 | 16 | IV size of the data cipher |
| 0x10 | 4 | 5 | data cipher mode |
| 0x14 | 4 | 0x80000001 | data cipher: AES |
| 0x18 | 4 | 256 | data key bits |
| 0x1C | 4 | 0x5b | IV generator: HMAC-SHA1 |
| 0x20 | 4 | 160 | IV generator key bits (a 20-byte HMAC key) |
| 0x24 | 16 | random | UUID, version 4 (`diskutil image info` shows it as the encryption UUID) |
| 0x34 | 4 | 512 | block size |
| 0x38 | 8 | 0 | data size (0 in every sample; the ASIF file can grow) |
| 0x40 | 8 | 0x4000 | data offset: the encrypted ASIF file starts here |
| 0x48 | 4 | 1 | number of key entries |
| 0x4C | 20 each | | key entry table: type (4), offset (8), size (8) |

In every sample there is one key entry: type 1 (passphrase) at 0x1dc, 0x268 bytes long. Every
byte not listed here or below is zero.

Passphrase key entry (offsets relative to the entry):

| Offset | Size | Value | Meaning |
|---|---|---|---|
| 0 | 4 | 103 | key derivation: PBKDF2 |
| 4 | 4 | 0 | (PRNG of the key derivation) |
| 8 | 4 | 250 000 to 303 030 in the samples | PBKDF2 iterations; macOS calibrates them per image |
| 12 | 4 | 20 | salt length |
| 16 | 32 | random | salt (the first 20 bytes) |
| 48 | 4 | 8 | wrap IV length |
| 52 | 32 | random | wrap IV (the first 8 bytes) |
| 84 | 4 | 192 | wrap key bits |
| 88 | 4 | 0x80000001 | wrap cipher: AES (older DMG images: 3DES) |
| 92 | 4 | 7 | padding: PKCS#7 |
| 96 | 4 | 6 | mode: CBC |
| 100 | 4 | 64 | length of the wrapped blob |
| 104 | 64 | | wrapped blob |

## Algorithms

- **Key-encryption key**: PBKDF2-HMAC-SHA1(passphrase, salt, iterations), 24 bytes.
- **Unwrapping**: AES-192-CBC decryption of the wrapped blob with that key, IV = the 8 stored
  bytes followed by 8 zero bytes, PKCS#7 padding. The result is 57 bytes: the AES-256 data key
  (32), the HMAC-SHA1 key (20), `CKIE`, a zero byte. A wrong passphrase shows as bad padding or
  as a missing `CKIE`.
- **Payload**: the bytes from the data offset on form blocks of 512 bytes, numbered from 0.
  Block n is AES-256-CBC encrypted, without padding, with IV = the first 16 bytes of
  HMAC-SHA1(HMAC key, n as a 4-byte big-endian number). Each block is encrypted on its own.

## Passphrases are bytes

The passphrase goes into PBKDF2 as the exact bytes given, without Unicode normalisation: the
image made with "Prüfung-äöüß-1" in NFC bytes opens only with the NFC bytes, the one made with
NFD bytes only with the NFD bytes, both on macOS and with the rules above. Terminals send typed
text as NFC on both systems, so typed passphrases match.

One consequence of PBKDF2-HMAC itself, not of this format: HMAC pads a short key with zero bytes,
so a passphrase and the same passphrase with zero bytes appended give the same key.

## No integrity protection

The payload is encrypted, not authenticated. Whoever can change the image file can change the
decrypted data block by block (and within a block in a controlled way, as CBC allows) without
knowing the passphrase, and nothing notices. This is a property of Apple's format.

## What asif-fuse refuses

Parsing refuses, as unsupported, anything other than the values in the tables above: another
version, data cipher, mode, IV size, key size or IV generator, a block size other than 512, a
data offset that is not a multiple of 512 or lies outside 16 KiB to 1 MiB, more than 16 key
entries, a passphrase entry with another key derivation, salt or IV length, wrap cipher, key
size, padding, mode or blob length, an iteration count of 0 or above 10 000 000, and a header
without any passphrase entry. Key entries of other types (none seen in the samples) are
skipped; the image opens if a passphrase entry unwraps. A key entry outside the header
or a header shorter than its data offset is reported as corrupt.

The header of an existing image is never rewritten. New images get exactly the layout above,
with fresh random keys, salt, wrap IV and UUID from the operating system.
