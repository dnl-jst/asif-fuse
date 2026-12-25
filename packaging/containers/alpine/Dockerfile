# Alpine Linux, with musl as its C library. Stage "test" runs the tests.
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS base
RUN mkdir -m 1777 /out

FROM base AS test
ARG RUST_VERSION
# util-linux, util-linux-misc, setpriv, procps-ng: the tests call script, setpriv, fallocate, unshare
# and pkill; busybox has only some of them, with other options.
RUN apk add --no-cache bash ca-certificates coreutils curl gcc musl-dev util-linux util-linux-misc \
    setpriv procps-ng
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
COPY install-rust.sh /usr/local/bin/
RUN install-rust.sh "$RUST_VERSION"
RUN adduser -D tester
USER tester
