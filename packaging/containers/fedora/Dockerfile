# Fedora. Stage "test" runs the tests, stage "base" installs the .rpm.
FROM fedora:45@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c AS base
RUN mkdir -m 1777 /out

FROM base AS test
ARG RUST_VERSION
# util-linux, util-linux-script, procps-ng: the tests call fallocate, setpriv, script and pkill,
# which the base image does not have.
RUN dnf install -y --setopt=install_weak_deps=False gcc shadow-utils util-linux util-linux-script \
    procps-ng \
 && dnf clean all
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
COPY install-rust.sh /usr/local/bin/
RUN install-rust.sh "$RUST_VERSION"
RUN useradd --create-home tester
USER tester
