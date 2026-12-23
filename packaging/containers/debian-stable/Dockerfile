# Debian stable. Stage "test" runs the tests (also as the container "msrv", built with the minimum
# supported Rust version), stage "package" builds the static binary and the .deb and .rpm from it,
# and stage "base" installs the .deb. See scripts/container-tests.sh.
FROM debian:trixie@sha256:db311a288aef4e4e0a3c2c1de9a948150774c7a16ac449fc117c899faff8902c AS base
RUN mkdir -m 1777 /out

FROM base AS test
# procps: the tests call kill and pkill, which Debian does not install by default.
ARG RUST_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev procps \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
COPY install-rust.sh /usr/local/bin/
RUN install-rust.sh "$RUST_VERSION"
RUN useradd --create-home tester
USER tester

FROM test AS package
USER root
RUN apt-get update \
 && apt-get install -y --no-install-recommends binutils file rpm \
 && rm -rf /var/lib/apt/lists/*
RUN rustup target add "$(uname -m)-unknown-linux-musl" && chmod -R a+rX "$RUSTUP_HOME"
USER tester
