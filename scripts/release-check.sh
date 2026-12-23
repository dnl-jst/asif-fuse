#!/usr/bin/env bash
# Check that a tag may be released: it names the workspace version in Cargo.toml, and
# CHANGELOG.md has a dated, non-empty entry for that version.
#
#   scripts/release-check.sh TAG [NOTES]
#
# Run it from the root of the repository. NOTES, if given, receives the text of the entry, for
# the release notes. The release workflow runs this before it builds anything.
#
# Exit status: 0 if the tag may be released, 1 if not, 2 for wrong usage.
set -euo pipefail

die() { echo "release-check: $*" >&2; exit 1; }

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
    echo "usage: scripts/release-check.sh TAG [NOTES]" >&2
    exit 2
fi
tag=$1
notes=${2:-}

number='(0|[1-9][0-9]*)'
if ! [[ $tag =~ ^v$number\.$number\.$number(-[0-9A-Za-z.-]+)?$ ]]; then
    die "tag '$tag' is not v<version>, for example v1.2.3"
fi
version=${tag#v}

workspace_version=$(awk '
    /^\[/ { section = $0; next }
    section == "[workspace.package]" && /^version *= *"/ {
        sub(/^version *= *"/, ""); sub(/".*/, ""); print; exit
    }
' Cargo.toml)
[ -n "$workspace_version" ] || die "no version in [workspace.package] of Cargo.toml"
[ "$version" = "$workspace_version" ] ||
    die "tag $tag does not match the workspace version $workspace_version in Cargo.toml"

# The text of the entry without the blank lines around it. awk fails if there is no entry.
heading="## [$version] - "
if ! body=$(awk -v heading="$heading" '
    found && /^## / { exit }
    found { lines[++n] = $0; next }
    substr($0, 1, length(heading)) == heading &&
    substr($0, length(heading) + 1) ~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/ {
        found = 1
    }
    END {
        if (!found) exit 1
        first = 1; while (first <= n && lines[first] ~ /^[[:space:]]*$/) first++
        last = n; while (last >= first && lines[last] ~ /^[[:space:]]*$/) last--
        for (i = first; i <= last; i++) print lines[i]
    }
' CHANGELOG.md 2>/dev/null); then
    die "CHANGELOG.md has no entry \"${heading}YYYY-MM-DD\""
fi
[ -n "$body" ] || die "the entry for $version in CHANGELOG.md is empty"

if [ -n "$notes" ]; then
    printf '%s\n' "$body" > "$notes"
fi
echo "release-check: $tag matches Cargo.toml and CHANGELOG.md"
