#!/bin/sh
# Build the self-extracting Windows installer. Run through `make win`.
#
# Usage: packaging/windows/build-installer.sh
#
# Output: target/<name>.exe, named by packaging/package-name.sh.
#
# Needs Rust with the MSVC toolchain, MSYS2 and NSIS
# (pacman -S mingw-w64-ucrt-x86_64-nsis).
#
# The C runtime is linked in. C:\e200-toolchain\bin can hold another program's
# older vcruntime140.dll, which ours would otherwise load, and a new PC may
# have none. The different compiler flags get a target directory of their own,
# so that they do not make every other build start over.
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
cd "$ROOT"

for tool in cargo cygpath makensis; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "make win: $tool not found. It needs Windows with Rust, MSYS2 and NSIS (pacman -S mingw-w64-ucrt-x86_64-nsis)" >&2
        exit 1
    }
done

# MSYS2's make can lose TMP; the linker and makensis would then write to C:\WINDOWS.
TMP=${TMP:-$(cygpath -w /tmp)}
TEMP=$TMP
export TMP TEMP

NAME=$(sh packaging/package-name.sh)
VERSION=$(tr -d '\r' <crates/opensda-server/Cargo.toml | sed -n 's/^version = "\(.*\)"/\1/p')

export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-C target-feature=+crt-static'
"${CARGO:-cargo}" build --release --locked --target x86_64-pc-windows-msvc --target-dir target/win \
    -p opensda-server -p opensda -p opensda-gui

makensis -V2 -WX \
    "-DVERSION=$VERSION" \
    "-DBUILD=$NAME" \
    "-DBIN_DIR=$(cygpath -w "$ROOT/target/win/x86_64-pc-windows-msvc/release")" \
    "-DROOT=$(cygpath -w "$ROOT")" \
    "-DOUT=$(cygpath -w "$ROOT/target/$NAME.exe")" \
    "$(cygpath -w "$ROOT/packaging/windows/installer.nsi")"
echo "target/$NAME.exe"
