#!/bin/sh
# Install a Rust toolchain with rustup, for the test containers.
#
#   install-rust.sh VERSION [TARGET...]
#
# rustup-init is downloaded in a pinned version and checked against its SHA-256 sum. The toolchain
# goes to RUSTUP_HOME and CARGO_HOME, which the Dockerfiles set to directories under /usr/local.
set -eu

RUSTUP_VERSION=1.29.4

version=$1
shift
case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64) arch=aarch64 ;;
    *) echo "install-rust.sh: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
if [ -e /etc/alpine-release ]; then libc=musl; else libc=gnu; fi
host=$arch-unknown-linux-$libc
case "$host" in
    x86_64-unknown-linux-gnu) sum=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;;
    aarch64-unknown-linux-gnu) sum=62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;;
    x86_64-unknown-linux-musl) sum=a397e77f0ad7c5238e11a33ac1b3dfe93afe226fe58eea5193b137046c9e1fce ;;
    aarch64-unknown-linux-musl) sum=d1a89ace81f633bc00a712e34a95fb4131609ac7f1f1719657742709b18116c7 ;;
esac

curl --proto '=https' --tlsv1.2 -sSfL -o /tmp/rustup-init \
    "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$host/rustup-init"
echo "$sum  /tmp/rustup-init" | sha256sum -c -
chmod +x /tmp/rustup-init
/tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain "$version"
rm /tmp/rustup-init
for target in "$@"; do
    rustup target add "$target"
done
chmod -R a+rX "$RUSTUP_HOME" "$CARGO_HOME"
rustc --version
