#!/bin/sh
# Print the file name, without extension, that `make deb` and `make win` share:
#
#   opensda[-<tag>].<date><time>.<git id>[+.dirty]
#
#   <tag>           tag of the commit, only when it has one ('/' becomes '-')
#   <date><time>    of the commit, YYYYMMDDhhmmss in the committer's time zone
#   <git id>        12 characters of the commit hash
#   +.dirty         only when `git status --porcelain` is not empty
#
# for example opensda-v0.2.0.20261227161405.b606f83a1c2d. Outside a git
# repository it is opensda-<crate version>.
set -eu
cd "$(dirname "$0")/.."

if stamp=$(git log -1 --format=%cd.%h --abbrev=12 --date=format:%Y%m%d%H%M%S 2>/dev/null); then
    tag=$(git describe --tags --exact-match 2>/dev/null | tr / -) || tag=
    dirty=
    [ -z "$(git status --porcelain)" ] || dirty=+.dirty
    echo "opensda${tag:+-$tag}.$stamp$dirty"
else
    echo "opensda-$(tr -d '\r' <crates/opensda-server/Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p')"
fi
