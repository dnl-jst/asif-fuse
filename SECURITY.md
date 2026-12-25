# Security

## Reporting a vulnerability

Please report security problems **privately** through GitHub's private vulnerability reporting:
open the [Security tab](https://github.com/dnl-jst/asif-fuse/security) of the repository and
choose "Report a vulnerability". Do not open a public issue for them.

Helpful in a report: the version (`asif --version`), the command, what happens, and how to
reproduce it. **Never attach images that hold private data**; if an image is needed, make one
that shows the problem without anything personal in it.

## What counts

Examples of what is a security problem here:

- an image whose content makes `asif` crash, hang, use unbounded memory, or read or write outside
  the image;
- anything that lets another user gain privileges through `asif mount` or `asif unmount`, which
  run as root, or through the files that `asif` creates;
- a way to make `asif` change an image although it was opened read-only.

Data loss caused by a bug in writing is serious too, but is better reported as a normal issue with
the data loss template, unless someone could cause it on purpose.

## What to expect

asif-fuse is a volunteer project, and **no response or fix times are promised**. Reports are looked at as time allows. There is no guaranteed support; see the
[README](README.md#support).

## Supported versions

Only the latest release receives fixes.
