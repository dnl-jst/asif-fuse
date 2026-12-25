#!/usr/bin/env bash
# Build, test and package asif-fuse in containers, with plain docker (rootful or rootless).
# CI runs the same commands; see docs/testing.md.
#
#   scripts/container-tests.sh [COMMAND [NAME...]]
#
# Commands:
#   all                everything below, in this order (the default)
#   test [NAME...]     run `cargo test --workspace --locked` in each test container
#   package            build the static (musl) binary for the architecture of this machine, and
#                      from it a tarball, a .deb and an .rpm
#   install [NAME...]  install the packages of `package` in each install container, run
#                      `asif --version`, `asif create`, `asif check`, and remove them again
#   aur                check packaging/aur/PKGBUILD with namcap, build it from a source archive of
#                      HEAD (committed changes only), check and install the result (x86_64 only)
#   list               the names of the containers
#
# Test containers:    debian-stable debian-oldstable ubuntu-lts fedora alpine msrv
# Install containers: debian-stable debian-oldstable ubuntu-lts fedora opensuse
# The Dockerfiles are in packaging/containers/, with their base images pinned by digest. "msrv"
# is debian-stable with the oldest Rust version that Cargo.toml allows.
#
# Results go to target/containers/: NAME-COMMAND/ holds the logs, the test output and the
# summary, dist/ the packages. ASIF_CONTAINER_OUT selects another directory.
#
# Containers never get --privileged, devices or added capabilities. Tests that need FUSE or user
# namespaces therefore report themselves as skipped; the summary counts and lists them, and they
# never count as passed. The only host directory a container sees is the source tree, read-only;
# inputs and results are copied with `docker cp`. Each container may use at most
# ASIF_CONTAINER_MEMORY (default 6g) and ASIF_CONTAINER_CPUS (default: the processors of this
# machine, at most 6). Containers and images carry the label asif-fuse-test. Containers are
# removed when they end; images stay as a cache:
#   docker image ls --filter label=asif-fuse-test
#   docker image rm $(docker image ls --quiet --filter label=asif-fuse-test)
#
# Exit status: 0 if everything passed, 1 if anything failed, 2 for wrong usage.
set -euo pipefail
unset CDPATH

# The Rust version of the test and package containers. The minimum version comes from Cargo.toml.
RUST_VERSION=1.100.1
# The Maintainer field of the .deb, which dpkg requires.
MAINTAINER="dnl-jst <dnl-jst@users.noreply.github.com>"
LABEL=asif-fuse-test
TEST_CONTAINERS=(debian-stable debian-oldstable ubuntu-lts fedora alpine msrv)
INSTALL_CONTAINERS=(debian-stable debian-oldstable ubuntu-lts fedora opensuse)
# Weak dependencies of the .rpm that each distribution must offer; the .rpm serves both, and each
# offers only one of them (checked in their package indexes). The .deb is checked completely.
rpm_offered() {
    case "$1" in
        fedora) echo apfs-fuse ;;
        opensuse) echo apfsprogs ;;
    esac
}

say() { echo "container-tests: $*"; }
die() { echo "container-tests: $*" >&2; exit 1; }

# The version in [workspace.package] of Cargo.toml, or its rust-version with $1 = rust-version.
workspace_field() {
    awk -v key="$1" '
        /^\[/ { section = $0; next }
        section == "[workspace.package]" && $1 == key {
            sub(/^[^"]*"/, ""); sub(/".*/, ""); print; exit
        }
    ' "$2/Cargo.toml"
}

# ---------------------------------------------------------------------------------------------
# Inside the containers. The script runs there as /src/scripts/container-tests.sh --inside MODE.
# ---------------------------------------------------------------------------------------------

# Copy the source tree to $HOME/src, without build results and other local files.
copy_source() {
    mkdir -p "$HOME/src"
    tar -C /src --exclude=./target --exclude=./.git --exclude=./fuzz/target \
        --exclude=./fuzz/corpus --exclude=./fuzz/artifacts -cf - . | tar -C "$HOME/src" -xf -
    cd "$HOME/src"
}

versions() {
    {
        grep '^PRETTY_NAME=' /etc/os-release
        uname -m
        if command -v rustc >/dev/null; then rustc --version; fi
        losetup --version 2>/dev/null || echo "losetup: no version (busybox or missing)"
    } | tee /out/versions.txt
}

cargo_env() {
    export CARGO_HOME=$HOME/.cargo CARGO_TARGET_DIR=$HOME/target
    export CARGO_BUILD_JOBS=${ASIF_JOBS:-2} CARGO_TERM_COLOR=never
}

inside_test() {
    cargo_env
    versions
    copy_source
    local status=0
    cargo test --workspace --locked 2>&1 | tee /out/test.log || status=$?
    local passed failed skipped
    passed=$(awk '/^test result:/ { n += $4 } END { print n + 0 }' /out/test.log)
    failed=$(awk '/^test result:/ { n += $6 } END { print n + 0 }' /out/test.log)
    skipped=$(grep -o 'skipped: ' /out/test.log | wc -l)
    # Tests run in parallel, so the output of libtest can stand in the middle of a reason.
    grep -o 'skipped: .*' /out/test.log |
        sed -E 's/test [^ ]+ \.\.\. ?(ok|FAILED|ignored(, needs root|, only started by the tests of the script)?)?//g; s/(ok|FAILED|ignored)$//' |
        sort | uniq -c | sort -rn > /out/skipped.txt || true
    {
        echo "cargo test: $passed passed, $failed failed; $skipped of the passed reported themselves as skipped"
        if [ "$skipped" != 0 ]; then echo "Skipped, with the number of reports:"; cat /out/skipped.txt; fi
        if [ "$status" = 0 ]; then echo "PASSED, $skipped skipped"; else echo "FAILED (status $status), $skipped skipped"; fi
    } | tee /out/summary.txt
    return "$status"
}

inside_package() {
    cargo_env
    umask 022
    versions
    copy_source
    local arch target bin version debver rpmver name work dist=/out/dist
    arch=$(uname -m)
    target=$arch-unknown-linux-musl
    cargo build --release --locked --target "$target" -p asif-cli 2>&1 | tee /out/build.log
    bin=$CARGO_TARGET_DIR/$target/release/asif
    file "$bin" | tee -a /out/build.log
    # Output is captured before grep looks at it: with pipefail, `cmd | grep -q` can fail when grep
    # stops reading at the first match and cmd gets SIGPIPE.
    local headers dynamic
    headers=$(readelf -lW "$bin") || die "readelf cannot read the program headers of $bin"
    dynamic=$(readelf -dW "$bin") || die "readelf cannot read the dynamic section of $bin"
    if grep -q 'program interpreter' <<< "$headers"; then die "$bin is not static: it has a program interpreter"; fi
    if grep -q '(NEEDED)' <<< "$dynamic"; then die "$bin is not static: it needs shared libraries"; fi
    "$bin" --version
    version=$("$bin" --version | awk '{ print $2 }')
    [ "$version" = "$(workspace_field version .)" ] || die "asif --version says $version"
    # A pre-release such as 0.2.0-rc.1 sorts before 0.2.0 only with a tilde.
    debver=${version/-/\~}
    rpmver=$debver
    work=$HOME/package
    mkdir -p "$work" "$dist"
    "$bin" __generate-docs "$work/generated"
    local gen=$work/generated
    export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(date +%s)}

    # The tarball: the program with its man pages, completions, license and README.
    name=asif-fuse-$version-$arch-linux-musl
    install -Dm755 "$bin" "$work/$name/asif"
    cp -r "$gen/man" "$gen/completions" "$work/$name/"
    install -m644 LICENSE README.md "$work/$name/"
    tar --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" \
        -C "$work" -czf "$dist/$name.tar.gz" "$name"

    # The files in their installed places; the .deb and the .rpm differ in a few of them.
    stage() {
        local root=$1 zsh_dir=$2
        install -Dm755 "$bin" "$root/usr/bin/asif"
        install -d "$root/usr/share/man/man1"
        local page
        for page in "$gen"/man/*.1; do
            gzip -9n < "$page" > "$root/usr/share/man/man1/${page##*/}.gz"
        done
        chmod 644 "$root"/usr/share/man/man1/*
        install -Dm644 "$gen/completions/asif.bash" "$root/usr/share/bash-completion/completions/asif"
        install -Dm644 "$gen/completions/_asif" "$root/$zsh_dir/_asif"
        install -Dm644 "$gen/completions/asif.fish" "$root/usr/share/fish/vendor_completions.d/asif.fish"
        install -Dm644 README.md "$root/usr/share/doc/asif-fuse/README.md"
    }

    local deb=$work/deb debarch
    case "$arch" in x86_64) debarch=amd64 ;; aarch64) debarch=arm64 ;; *) die "no Debian name for $arch" ;; esac
    stage "$deb" usr/share/zsh/vendor-completions
    install -m644 LICENSE packaging/deb/copyright "$deb/usr/share/doc/asif-fuse/"
    mkdir -p "$deb/DEBIAN"
    sed -e "s/@VERSION@/$debver/" -e "s/@ARCH@/$debarch/" -e "s/@MAINTAINER@/$MAINTAINER/" \
        -e "s/@SIZE@/$(du -sk "$deb/usr" | cut -f1)/" packaging/deb/control > "$deb/DEBIAN/control"
    (cd "$deb" && find usr -type f -print0 | sort -z | xargs -0 md5sum) > "$deb/DEBIAN/md5sums"
    chmod 644 "$deb/DEBIAN/control" "$deb/DEBIAN/md5sums"
    dpkg-deb --root-owner-group -Zxz --build "$deb" "$dist/asif-fuse_${debver}_$debarch.deb"

    local rpm=$work/rpm-root
    stage "$rpm" usr/share/zsh/site-functions
    install -Dm644 LICENSE "$rpm/usr/share/licenses/asif-fuse/LICENSE"
    rpmbuild -bb --target "$arch" \
        --define "_topdir $work/rpmbuild" --define "_rpmdir $dist" \
        --define "_build_name_fmt %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" \
        --define "use_source_date_epoch_as_buildtime 1" \
        --define "clamp_mtime_to_source_date_epoch 1" \
        --define "asif_version $rpmver" --define "asif_stage $rpm" \
        packaging/rpm/asif-fuse.spec 2>&1 | tee -a /out/build.log

    {
        for f in "$dist"/*.deb; do dpkg-deb --info "$f"; dpkg-deb --contents "$f"; done
        for f in "$dist"/*.rpm; do
            rpm -qpi "$f"; rpm -qpl "$f"
            echo "Requires:"; rpm -qp --requires "$f"
            echo "Recommends:"; rpm -qp --recommends "$f"
            echo "Suggests:"; rpm -qp --suggests "$f"
        done
        for f in "$dist"/*.tar.gz; do tar -tvzf "$f"; done
    } > /out/contents.txt
    ls -l "$dist"
    echo "PASSED" | tee /out/summary.txt
}

# Run the installed program, and make sure that the package brought all of its files.
smoke_test() {
    local files=$1
    local reported
    reported=$(asif --version) || die "asif --version failed"
    echo "$reported"
    grep -q '^asif [0-9]' <<< "$reported" || die "unexpected output of asif --version: $reported"
    rm -f /tmp/smoke.asif
    asif create --size 16m /tmp/smoke.asif
    asif check /tmp/smoke.asif
    asif info /tmp/smoke.asif
    local f
    for f in fusermount3 losetup mount modprobe; do
        command -v "$f" >/dev/null || die "$f is not installed, although the package depends on it"
    done
    for f in /usr/bin/asif /usr/share/man/man1/asif.1.gz /usr/share/man/man1/asif-mount.1.gz \
        /usr/share/bash-completion/completions/asif /usr/share/fish/vendor_completions.d/asif.fish \
        "$2/_asif" "$3/LICENSE" /usr/share/doc/asif-fuse/README.md; do
        grep -qx "$f" <<< "$files" || die "the package does not contain $f"
        [ -s "$f" ] || die "$f is missing or empty"
    done
}

inside_install() {
    versions
    local id arch pkg files dep
    id=$(sed -n 's/^ID=//p' /etc/os-release | tr -d '"')
    arch=$(uname -m)
    shopt -s nullglob
    # Some base images leave out man pages and documentation, which the package contains.
    rm -f /etc/dpkg/dpkg.cfg.d/excludes
    if [ -f /etc/zypp/zypp.conf ]; then
        sed -i 's/^rpm.install.excludedocs *= *yes/rpm.install.excludedocs = no/' /etc/zypp/zypp.conf
    fi
    case "$id" in
        debian | ubuntu)
            local debarch
            debarch=$(dpkg --print-architecture)
            pkg=(/in/asif-fuse_*_"$debarch".deb)
            [ ${#pkg[@]} = 1 ] || die "expected one .deb for $debarch in the packages, found ${#pkg[@]}"
            apt-get update -qq
            for dep in $(dpkg-deb --field "${pkg[0]}" Recommends Suggests | sed 's/^[A-Za-z]*: //; s/([^)]*)//g; s/[,|]/ /g'); do
                apt-cache show "$dep" > /dev/null 2>&1 || die "$dep is not offered here, but the .deb names it"
                echo "offered here: $dep"
            done
            DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${pkg[0]}"
            files=$(dpkg -L asif-fuse)
            smoke_test "$files" /usr/share/zsh/vendor-completions /usr/share/doc/asif-fuse
            apt-get remove -y asif-fuse
            ;;
        fedora | opensuse-leap | opensuse-tumbleweed)
            pkg=(/in/asif-fuse-*."$arch".rpm)
            [ ${#pkg[@]} = 1 ] || die "expected one .rpm for $arch in the packages, found ${#pkg[@]}"
            local family=${id%%-*}
            if [ "$family" = fedora ]; then
                for dep in $(rpm_offered "$family"); do
                    local found
                    found=$(dnf -q repoquery --latest-limit 1 "$dep") || die "dnf repoquery $dep failed"
                    [ -n "$found" ] || die "$dep is not offered here"
                    echo "offered here: $dep"
                done
                dnf install -y --setopt=install_weak_deps=False --setopt=tsflags= "${pkg[0]}"
            else
                zypper --non-interactive refresh
                for dep in $(rpm_offered "$family"); do
                    zypper --non-interactive search --match-exact "$dep" > /dev/null || die "$dep is not offered here"
                    echo "offered here: $dep"
                done
                zypper --non-interactive install --no-recommends --allow-unsigned-rpm "${pkg[0]}"
            fi
            files=$(rpm -ql asif-fuse)
            smoke_test "$files" /usr/share/zsh/site-functions /usr/share/licenses/asif-fuse
            if [ "$family" = fedora ]; then dnf remove -y asif-fuse; else zypper --non-interactive remove asif-fuse; fi
            ;;
        *) die "no package for $id" ;;
    esac
    if [ -e /usr/bin/asif ]; then die "/usr/bin/asif is still there after removing the package"; fi
    echo "PASSED" | tee /out/summary.txt
}

inside_aur() {
    versions
    local version build=/home/builder/build pkgver pkg
    version=$(workspace_field version /src)
    pkgver=$(sed -n 's/^pkgver=//p' /src/packaging/aur/PKGBUILD)
    [ "$pkgver" = "$version" ] || die "PKGBUILD has pkgver=$pkgver, but the workspace version is $version"
    mkdir -p "$build"
    cp /src/packaging/aur/PKGBUILD /in/asif-fuse-"$version".tar.gz "$build/"
    chown -R builder: "$build"

    # The base image leaves out man pages and documentation, which the package contains.
    sed -i '/^NoExtract/d' /etc/pacman.conf
    namcap "$build/PKGBUILD" 2>&1 | tee /out/namcap-pkgbuild.txt
    if grep -q ' E: ' /out/namcap-pkgbuild.txt; then die "namcap found errors in PKGBUILD"; fi
    # The checksum in PKGBUILD belongs to GitHub's archive of the release, not to this one.
    runuser -u builder -- env CARGO_BUILD_JOBS="${ASIF_JOBS:-2}" \
        bash -c 'cd ~/build && makepkg --skipchecksums --noconfirm' 2>&1 | tee /out/makepkg.log
    pkg=$(ls "$build"/asif-fuse-"$version"-*.pkg.tar.zst)
    namcap "$pkg" 2>&1 | tee /out/namcap-package.txt
    if grep -q ' E: ' /out/namcap-package.txt; then die "namcap found errors in the package"; fi
    pacman -U --noconfirm "$pkg"
    smoke_test "$(pacman -Qlq asif-fuse)" /usr/share/zsh/site-functions /usr/share/licenses/asif-fuse
    pacman -R --noconfirm asif-fuse
    if [ -e /usr/bin/asif ]; then die "/usr/bin/asif is still there after removing the package"; fi
    echo "PASSED" | tee /out/summary.txt
}

if [ "${1:-}" = --inside ]; then
    case "${2:-}" in
        test) inside_test ;;
        package) inside_package ;;
        install) inside_install ;;
        aur) inside_aur ;;
        *) die "unknown mode inside the container: ${2:-}" ;;
    esac
    exit
fi

# ---------------------------------------------------------------------------------------------
# On the host.
# ---------------------------------------------------------------------------------------------

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${ASIF_CONTAINER_OUT:-$ROOT/target/containers}
VERSION=$(workspace_field version "$ROOT")
MSRV=$(workspace_field rust-version "$ROOT")
MEMORY=${ASIF_CONTAINER_MEMORY:-6g}
CPUS=${ASIF_CONTAINER_CPUS:-$(nproc)}
[ "$CPUS" -le 6 ] || CPUS=6
CONTAINER=
results=()

# shellcheck disable=SC2329 # called by the trap
cleanup() {
    if [ -n "$CONTAINER" ]; then docker rm -f "$CONTAINER" > /dev/null 2>&1 || true; fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Build stage $2 of the container $1 and print the name of the image.
image() {
    local name=$1 stage=$2 dir=$1 rust=$RUST_VERSION
    if [ "$name" = msrv ]; then dir=debian-stable; rust=$MSRV; fi
    local tag=asif-fuse-test/$name-$stage:local log=$OUT/logs/image-$name-$stage.log
    mkdir -p "$OUT/logs"
    if ! docker build --label "$LABEL" --build-arg RUST_VERSION="$rust" --target "$stage" \
        --tag "$tag" --file "$ROOT/packaging/containers/$dir/Dockerfile" \
        "$ROOT/packaging/containers" > "$log" 2>&1; then
        tail -n 30 "$log" >&2
        die "building the image $tag failed; the log is $log"
    fi
    echo "$tag"
}

# Run MODE ($3) in the image $1 as the user $4; the result goes to $OUT/$2. $5, if given, is a
# directory whose content is copied to /in first.
run() {
    local tag=$1 result=$2 mode=$3 user=$4 input=${5:-}
    local dest=$OUT/$result status=0
    rm -rf "$dest"
    mkdir -p "$dest"
    CONTAINER=asif-fuse-test-$result-$$
    docker create --name "$CONTAINER" --label "$LABEL" --user "$user" \
        --memory "$MEMORY" --memory-swap "$MEMORY" --cpus "$CPUS" \
        --env ASIF_JOBS="$CPUS" --env SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-}" \
        --volume "$ROOT:/src:ro" \
        "$tag" bash /src/scripts/container-tests.sh --inside "$mode" > /dev/null
    if [ -n "$input" ]; then docker cp "$input" "$CONTAINER:/in" > /dev/null; fi
    docker start --attach "$CONTAINER" > "$dest/output.log" 2>&1 || status=$?
    docker cp "$CONTAINER:/out/." "$dest/" > /dev/null 2>&1 || true
    docker rm -f "$CONTAINER" > /dev/null
    CONTAINER=
    if [ "$status" = 0 ]; then
        results+=("PASSED  $result $(tail -n 1 "$dest/summary.txt" 2>/dev/null)")
        say "$result: passed ($dest)"
    else
        results+=("FAILED  $result")
        tail -n 30 "$dest/output.log" >&2
        say "$result: FAILED with status $status; the output is $dest/output.log" >&2
    fi
    return "$status"
}

cmd_test() {
    local name status=0
    for name in "$@"; do
        say "test in $name"
        run "$(image "$name" test)" "$name-test" test tester || status=1
    done
    return "$status"
}

cmd_package() {
    say "package for $(uname -m)"
    SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || date +%s)}
    run "$(image debian-stable package)" package package tester || return 1
    rm -rf "$OUT/dist"
    mv "$OUT/package/dist" "$OUT/dist"
    ls -l "$OUT/dist"
}

cmd_install() {
    [ -d "$OUT/dist" ] || die "no packages in $OUT/dist; run '$0 package' first"
    local name status=0
    for name in "$@"; do
        say "install in $name"
        run "$(image "$name" base)" "$name-install" install root "$OUT/dist" || status=1
    done
    return "$status"
}

cmd_aur() {
    if [ "$(uname -m)" != x86_64 ]; then
        results+=("SKIPPED aur: the Arch Linux image exists only for x86_64")
        say "skipped: aur, as the Arch Linux image exists only for x86_64"
        return 0
    fi
    if [ -n "$(git -C "$ROOT" status --porcelain -- packaging/aur crates Cargo.toml Cargo.lock)" ]; then
        say "note: the source archive is made from HEAD; uncommitted changes are not in it"
    fi
    local input=$OUT/aur-input
    rm -rf "$input"
    mkdir -p "$input"
    git -C "$ROOT" archive --format=tar.gz --prefix="asif-fuse-$VERSION/" \
        --output="$input/asif-fuse-$VERSION.tar.gz" HEAD
    say "aur"
    run "$(image arch aur)" aur aur root "$input"
}

valid() {
    local name=$1 list
    shift
    for list in "$@"; do [ "$list" = "$name" ] && return 0; done
    echo "container-tests: unknown container '$name'; known are: $*" >&2
    exit 2
}

command=${1:-all}
[ $# = 0 ] || shift
status=0
case "$command" in
    all)
        [ $# = 0 ] || { echo "container-tests: 'all' takes no names" >&2; exit 2; }
        cmd_test "${TEST_CONTAINERS[@]}" || status=1
        if cmd_package; then cmd_install "${INSTALL_CONTAINERS[@]}" || status=1; else status=1; fi
        cmd_aur || status=1
        ;;
    test)
        for n in "$@"; do valid "$n" "${TEST_CONTAINERS[@]}"; done
        [ $# != 0 ] || set -- "${TEST_CONTAINERS[@]}"
        cmd_test "$@" || status=1
        ;;
    package)
        [ $# = 0 ] || { echo "container-tests: 'package' takes no names" >&2; exit 2; }
        cmd_package || status=1
        ;;
    install)
        for n in "$@"; do valid "$n" "${INSTALL_CONTAINERS[@]}"; done
        [ $# != 0 ] || set -- "${INSTALL_CONTAINERS[@]}"
        cmd_install "$@" || status=1
        ;;
    aur)
        [ $# = 0 ] || { echo "container-tests: 'aur' takes no names" >&2; exit 2; }
        cmd_aur || status=1
        ;;
    list)
        echo "test: ${TEST_CONTAINERS[*]}"
        echo "install: ${INSTALL_CONTAINERS[*]}"
        exit 0
        ;;
    -h | --help)
        sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'
        exit 0
        ;;
    *)
        echo "container-tests: unknown command '$command'; see $0 --help" >&2
        exit 2
        ;;
esac

echo
printf '%s\n' "${results[@]}"
exit "$status"
