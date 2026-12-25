# Packs a binary that scripts/container-tests.sh built before: nothing is compiled here.
#   rpmbuild -bb --target ARCH --define "asif_version VERSION" --define "asif_stage DIR" asif-fuse.spec
# DIR holds the files in their installed places (usr/bin/asif and so on).

Name:           asif-fuse
Version:        %{asif_version}
Release:        1
Summary:        Read, write, create and convert Apple ASIF disk images
License:        GPL-3.0-or-later
URL:            https://github.com/dnl-jst/asif-fuse

# Only the dependencies below: the binary is static, so rpm must not derive any from it.
AutoReqProv:    no
Requires:       fuse3
Requires:       util-linux
Requires:       kmod
# Mounts APFS volumes read-only, for asif mount. The name in Fedora; openSUSE has no such package,
# and neither has a package of the APFS kernel module linux-apfs-rw.
Recommends:     apfs-fuse
# mkfs.apfs, for asif create --apfs. The name in openSUSE; Fedora has no such package.
Suggests:       apfsprogs

# The binary is static and has no debug information to split off; it is packed as it is.
%global debug_package %{nil}
%global __os_install_post %{nil}
%define _build_id_links none

%description
The command asif shows the content of an ASIF disk image (Apple Sparse Image Format, introduced
with macOS 26) as a raw disk file through FUSE, and asif mount mounts the APFS volume in it. It
also checks, creates and converts images. Writing is experimental and only happens with
--experimental-write.

%install
cp -a %{asif_stage}/. %{buildroot}/

%files
/usr/bin/asif
/usr/share/man/man1/asif*.1.gz
/usr/share/bash-completion/completions/asif
/usr/share/zsh/site-functions/_asif
/usr/share/fish/vendor_completions.d/asif.fish
%doc /usr/share/doc/asif-fuse/README.md
%license /usr/share/licenses/asif-fuse/LICENSE
