# Debian oldstable, whose util-linux (2.38) is older than 2.40: losetup prints its list in another
# format there. Stage "test" runs the tests, stage "base" installs the .deb.
FROM debian:bookworm@sha256:b67460dbc208490b4a9bc304fbf64bdbba683ac535343686e2fe5639eeffd9e6 AS base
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
