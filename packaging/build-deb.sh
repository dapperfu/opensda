#!/bin/sh
# Build the Debian package from the release binaries. Run through `make deb`.
#
# Usage: packaging/build-deb.sh
#
# Output: target/opensda-git<YYYYMMDD>.<12-char hash>[.dirty].deb
#   <YYYYMMDD> and <hash> are the date and abbreviated hash of HEAD; `.dirty`
#   is added only when `git status --porcelain` is not empty. No crate version
#   and no architecture are in the file name, for example
#   target/opensda-git20261208.fa4c65502927.dirty.deb
#   The control file Version is <crate version>~git<date>.<hash>[.dirty] so
#   dpkg can track it (it must start with a digit).
#   With DEB_VERSION set the file is target/opensda-<DEB_VERSION>.deb.
#
# Environment:
#   DEB_PREFIX      install directory (default /opt/e200-toolchain)
#   DEB_VERSION     package version (default <crate version>~git<date>.<hash12>[.dirty])
#   DEB_MAINTAINER  Maintainer field (default <user> <user@host>)
#
# Contents:
#   $DEB_PREFIX/bin/opensda-server, opensda   the client finds the server next to itself
#   /usr/lib/udev/rules.d/60-opensda.rules    access to the probe without root
#   /usr/share/doc/opensda/                   licence and README
#
# The package is staged in a new directory under target/deb each time;
# `make clean` removes them.
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

PREFIX=${DEB_PREFIX:-/opt/e200-toolchain}
ARCH=$(dpkg --print-architecture)
STAMP=
if stamp=$(git log -1 --format=%cd.%h --abbrev=12 --date=format:%Y%m%d 2>/dev/null); then
    STAMP="git$stamp"
    [ -z "$(git status --porcelain 2>/dev/null)" ] || STAMP="$STAMP.dirty"
fi
if [ -z "${DEB_VERSION:-}" ]; then
    DEB_VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' crates/opensda-server/Cargo.toml)
    [ -z "$STAMP" ] || DEB_VERSION="$DEB_VERSION~$STAMP"
    DEB="target/opensda-${STAMP:-$DEB_VERSION}.deb"
else
    DEB="target/opensda-$DEB_VERSION.deb"
fi
MAINTAINER=${DEB_MAINTAINER:-$(id -un) <$(id -un)@$(hostname)>}

mkdir -p target/deb
STAGE=$(mktemp -d target/deb/opensda.XXXXXX)
chmod 755 "$STAGE"

install -d "$STAGE/DEBIAN"
install -D -m 755 -s target/release/opensda-server "$STAGE$PREFIX/bin/opensda-server"
install -D -m 755 -s target/release/opensda "$STAGE$PREFIX/bin/opensda"
install -D -m 644 packaging/60-opensda.rules "$STAGE/usr/lib/udev/rules.d/60-opensda.rules"
install -D -m 644 LICENSE "$STAGE/usr/share/doc/opensda/copyright"
install -D -m 644 README.md "$STAGE/usr/share/doc/opensda/README.md"
install -m 755 packaging/postinst "$STAGE/DEBIAN/postinst"

cat >"$STAGE/DEBIAN/control" <<EOF
Package: opensda
Version: $DEB_VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Installed-Size: $(du -sk --exclude=DEBIAN "$STAGE" | cut -f1)
Depends: libc6, libgcc-s1
Section: devel
Priority: optional
Description: GDB server and flash client for P&E OpenSDA probes
 opensda-server is a GDB server for NXP Power Architecture MCUs (e200
 cores, VLE) behind a P&E OpenSDA probe, such as the DEVKIT-MPC5744P.
 opensda programs, verifies and erases Intel HEX images through it.
 Installed in $PREFIX; the tools are in $PREFIX/bin.
 A udev rule lets plugdev members and the console user open the probe.
EOF

dpkg-deb --root-owner-group --build "$STAGE" "$DEB"
echo "install with: sudo dpkg -i $DEB"
