# Ubuntu LTS. Stage "test" runs the tests, stage "base" installs the .deb.
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS base
RUN mkdir -m 1777 /out

FROM base AS test
ARG RUST_VERSION
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
COPY install-rust.sh /usr/local/bin/
RUN install-rust.sh "$RUST_VERSION"
RUN useradd --create-home tester
USER tester
