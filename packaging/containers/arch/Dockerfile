# Arch Linux. Stage "aur" checks packaging/aur/PKGBUILD with namcap, builds it and installs the
# result. Arch has no fixed releases: pacman installs the current packages.
FROM archlinux:base-devel@sha256:b24d40a3edadc14246e3a45f250e92e4f3b64a2ba56d0ba9af91e22e3f5f9dd8 AS base
RUN mkdir -m 1777 /out

FROM base AS aur
RUN pacman -Syu --noconfirm --needed namcap rust fuse3 util-linux kmod && rm -rf /var/cache/pacman/pkg/*
RUN useradd --create-home builder
