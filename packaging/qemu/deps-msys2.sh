#!/usr/bin/env bash
# Install what build.sh needs in the MSYS2 UCRT64 shell qemu.yml sets up.
#
#   packaging/qemu/deps-msys2.sh
#
# $MINGW_PACKAGE_PREFIX is mingw-w64-ucrt-x86_64. bundle-windows.sh copies the
# DLLs these install.
set -euo pipefail

: "${MINGW_PACKAGE_PREFIX:?run this in an MSYS2 UCRT64 shell}"
p="$MINGW_PACKAGE_PREFIX"
packages=(
	curl diffutils git make tar xz
	"$p-toolchain" "$p-pkgconf" "$p-ninja" "$p-python" "$p-python-pip"
	"$p-glib2" "$p-pixman" "$p-libslirp" "$p-zstd"
)
pacman --sync --needed --noconfirm "${packages[@]}"
