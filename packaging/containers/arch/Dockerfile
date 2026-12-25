# Arch Linux. Stage "aur" checks packaging/aur/PKGBUILD with namcap, builds it and installs the
# result. Arch has no fixed releases: pacman installs the current packages.
FROM archlinux:base-devel@sha256:754e5935939a70ad97ee24578ecab61bd0d04575d9d6ad0a4063bda57c825d36 AS base
RUN mkdir -m 1777 /out

FROM base AS aur
RUN pacman -Syu --noconfirm --needed namcap rust fuse3 util-linux kmod && rm -rf /var/cache/pacman/pkg/*
RUN useradd --create-home builder
