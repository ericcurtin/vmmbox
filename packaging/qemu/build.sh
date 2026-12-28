#!/usr/bin/env bash
# Build vmmbox's QEMU bundle from the unmodified upstream tarball named in
# VERSION: no patches, only the configure flags below and the device lists in
# devices/.
#
#   packaging/qemu/build.sh <target> [--work DIR] [--out DIR] [--jobs N]
#
#   target   the Rust target of the vmmbox binary that uses the bundle (Linux
#            bundles are built against glibc, not musl)
#            aarch64-apple-darwin       macOS on Apple silicon (build on macOS)
#            x86_64-unknown-linux-musl  Linux x86_64 hosts (build on Ubuntu 22.04)
#            aarch64-unknown-linux-musl Linux aarch64 hosts (build on Ubuntu 22.04)
#            x86_64-pc-windows-msvc     Windows x86_64 (build in MSYS2 UCRT64)
#   --work   scratch directory (default: ./build/qemu)
#   --out    where the .tar.xz and its .sha256 go (default: ./dist)
#   --jobs   parallel compile jobs (default: every CPU)
#   --configure-only
#            stop after configure, to check the flags without the build
#
# The archive unpacks into a prefix: bin/, lib/ (none on Windows: the DLLs sit
# beside the programs) and share/qemu/. QEMU's own Windows layout is flat (the
# programs in the prefix, data in share/); the Windows configure flags below
# restore bin/ and share/qemu/ so every platform has the same one. Windows on
# Arm has no bundle: QEMU does not build with MSYS2's CLANGARM64 toolchain.
# Build dependencies: deps-linux.sh and deps-msys2.sh; macOS uses Homebrew (see
# qemu.yml).

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"
step() { printf '\n==> %s\n' "$*" >&2; }

TARGET=""
WORK="$PWD/build/qemu"
OUT="$PWD/dist"
JOBS="${JOBS:-}"
CONFIGURE_ONLY=0
while [ $# -gt 0 ]; do
	case "$1" in
	--work) WORK="${2:?}"; shift 2 ;;
	--out) OUT="${2:?}"; shift 2 ;;
	--jobs) JOBS="${2:?}"; shift 2 ;;
	--configure-only) CONFIGURE_ONLY=1; shift ;;
	-h | --help) sed -n '2,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
	-*) die "unknown option: $1" ;;
	*) [ -z "$TARGET" ] || die "one target only"; TARGET="$1"; shift ;;
	esac
done
[ -n "$TARGET" ] || die "usage: $0 <target> (see --help)"

# SYSTEM_ARCH is the guest architecture, which is also the host's: vmmbox only
# runs hardware-accelerated guests of its own architecture.
EXE=""
case "$TARGET" in
aarch64-apple-darwin) FLAVOUR=macos SYSTEM_ARCH=aarch64 ;;
x86_64-unknown-linux-musl) FLAVOUR=linux SYSTEM_ARCH=x86_64 ;;
aarch64-unknown-linux-musl) FLAVOUR=linux SYSTEM_ARCH=aarch64 ;;
x86_64-pc-windows-msvc) FLAVOUR=windows SYSTEM_ARCH=x86_64 ;;
*) die "unsupported target: $TARGET" ;;
esac

# CONFIGURE_FLAGS: the per-platform ones (the shared ones are at configure).
# KEEP_SHARE: the only files kept from share/qemu, as patterns: the firmware for
# the architecture plus the network boot ROM QEMU loads for virtio-net (no VGA
# BIOS: there is no display adapter).
KEEP_X86=(bios-256k.bin kvmvapic.bin linuxboot_dma.bin multiboot_dma.bin pvh.bin efi-virtio.rom)
KEEP_ARM=(edk2-aarch64-code.fd edk2-arm-vars.fd edk2-licenses.txt efi-virtio.rom)
case "$FLAVOUR" in
macos)
	[ "$(uname -s)" = Darwin ] || die "$TARGET must be built on macOS"
	# vhost-user is off by default outside Linux, but builds fine on macOS and
	# virtio-fs needs it: the file server reaches QEMU over a vhost-user socket.
	CONFIGURE_FLAGS=(--enable-tcg --enable-hvf --enable-coreaudio --audio-drv-list=coreaudio --enable-vhost-user)
	FDT=internal
	;;
linux)
	[ "$(uname -s)" = Linux ] || die "$TARGET must be built on Linux"
	[ "$(uname -m)" = "$SYSTEM_ARCH" ] || die "$TARGET must be built on a $SYSTEM_ARCH machine (no cross-compiling)"
	# Sound goes through PulseAudio (which PipeWire also serves); ALSA and PipeWire
	# use the host's libraries. Rutabaga/gfxstream come from gfx.sh and are bundled.
	# No TCG: vmmbox only runs KVM guests.
	CONFIGURE_FLAGS=(--disable-tcg --enable-kvm --enable-vhost-user --enable-pa --audio-drv-list=pa --enable-rutabaga-gfx)
	FDT=system
	;;
windows)
	case "$(uname -s)" in MSYS* | MINGW*) ;; *) die "$TARGET must be built in MSYS2" ;; esac
	[ "${MSYSTEM:-}" = UCRT64 ] || die "$TARGET must be built in the MSYS2 UCRT64 shell (MSYSTEM is '${MSYSTEM:-}')"
	EXE=.exe
	# --enable-whpx fails the build if WHPX cannot be compiled in, instead of
	# quietly leaving it out. --bindir and --with-suffix override QEMU's Windows
	# defaults (configs/meson/windows.txt: bindir '' and qemu_suffix '').
	CONFIGURE_FLAGS=(--enable-tcg --enable-whpx --enable-dsound --audio-drv-list=dsound --bindir=bin --with-suffix=qemu)
	;;
esac
case "$SYSTEM_ARCH" in
x86_64)
	KEEP_SHARE=("${KEEP_X86[@]}")
	CONFIGURE_FLAGS+=(--disable-fdt) # only the microvm machine needs it
	;;
aarch64)
	KEEP_SHARE=("${KEEP_ARM[@]}")
	CONFIGURE_FLAGS+=(--enable-fdt="$FDT")
	;;
esac
SYSTEM_TARGET="$SYSTEM_ARCH-softmmu"
SYSTEM_BIN="qemu-system-$SYSTEM_ARCH$EXE"
IMG_BIN="qemu-img$EXE"

sha256_of() {
	if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
default_jobs() {
	case "$FLAVOUR" in
	macos) sysctl -n hw.logicalcpu ;;
	*) nproc ;;
	esac
}
[ -n "$JOBS" ] || JOBS="$(default_jobs)"

TARBALL_NAME="qemu-$QEMU_VERSION.tar.xz"
QEMU_SHA256="$(awk -v f="$TARBALL_NAME" '$2 == f { print $1 }' "$HERE/qemu-tarballs.sha256")"
[ -n "$QEMU_SHA256" ] || die "no checksum for $TARBALL_NAME in qemu-tarballs.sha256"

mkdir -p "$WORK" "$OUT"
WORK="$(CDPATH='' cd -- "$WORK" && pwd)"
OUT="$(CDPATH='' cd -- "$OUT" && pwd)"
SRC="$WORK/src"
STAGE="$WORK/stage"

# ---------------------------------------------------------------- fetch + verify
step "Fetching QEMU $QEMU_VERSION"
TARBALL="$WORK/$TARBALL_NAME"
[ -f "$TARBALL" ] || curl -fsSL -o "$TARBALL" "$QEMU_URL"
got="$(sha256_of "$TARBALL")"
[ "$got" = "$QEMU_SHA256" ] || die "checksum mismatch for $TARBALL: expected $QEMU_SHA256, got $got"
echo "sha256 verified: $got" >&2

rm -rf "${SRC:?}" "${STAGE:?}"
mkdir -p "$SRC"
# MSYS2's tar cannot create the symlinks under roms/ and tests/lcitool/libvirt-ci,
# which nothing here uses.
UNPACK_SKIP=()
[ "$FLAVOUR" != windows ] || UNPACK_SKIP=(--anchored --exclude='qemu-*/roms' --exclude='qemu-*/tests/lcitool/libvirt-ci')
tar -xf "$TARBALL" -C "$SRC" --strip-components=1 ${UNPACK_SKIP[@]+"${UNPACK_SKIP[@]}"}

# ---------------------------------------------------------------- configure + build
# The device list (devices/), read from QEMU's source tree: --with-devices-<arch>=vmmbox.
DEVICES=("$HERE/devices/$SYSTEM_ARCH.mak" "$HERE/devices/common.mak")
if [ "$FLAVOUR" != windows ]; then DEVICES+=("$HERE/devices/vhost-user-fs.mak"); fi
cat "${DEVICES[@]}" >"$SRC/configs/devices/$SYSTEM_TARGET/vmmbox.mak"
# QEMU's configure needs tomli on Python older than 3.11, and its bundled wheels
# lack it: use a venv with a pinned version.
PYTHON="${PYTHON:-python3}"
if ! "$PYTHON" -c 'import tomllib' >/dev/null 2>&1 && ! "$PYTHON" -c 'import tomli' >/dev/null 2>&1; then
	step "Installing tomli (QEMU's configure needs it on this Python) into a venv"
	"$PYTHON" -m venv "$WORK/venv"
	"$WORK/venv/bin/pip" install --quiet tomli==2.2.1
	PYTHON="$WORK/venv/bin/python3"
fi
case "$FLAVOUR" in
macos)
	brew_prefix="$(brew --prefix)"
	export PKG_CONFIG_PATH="${PKG_CONFIG_PATH:-}:$brew_prefix/lib/pkgconfig:$brew_prefix/share/pkgconfig"
	;;
windows)
	# A Windows path ("D:/a/..."): QEMU and Meson compare the prefix as text.
	STAGE_PREFIX="$(cygpath -m "$STAGE")"
	;;
esac
if [ "$FLAVOUR" = linux ]; then
	GFX_PREFIX="${GFX_PREFIX:-$WORK/gfx-prefix-r$BUNDLE_REV}"
	if [ ! -f "$GFX_PREFIX/lib/pkgconfig/rutabaga_gfx_ffi.pc" ]; then
		step "Building gfxstream, rutabaga_gfx and SwiftShader (gfx.sh)"
		"$HERE/gfx.sh" "$GFX_PREFIX" --work "$WORK/gfx" --jobs "$JOBS"
	fi
	export PKG_CONFIG_PATH="$GFX_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
fi
step "Configuring ($TARGET)"
(
	cd "$SRC"
	./configure \
		--python="$PYTHON" \
		--prefix="${STAGE_PREFIX:-$STAGE}" \
		--target-list="$SYSTEM_TARGET" \
		--without-default-features \
		--without-default-devices --with-devices-"$SYSTEM_ARCH"=vmmbox \
		--enable-slirp --enable-tools --enable-zstd --enable-pixman \
		"${CONFIGURE_FLAGS[@]}"
	if [ "$CONFIGURE_ONLY" = 1 ]; then
		step "Configured; stopping (--configure-only)"
		exit 0
	fi
	step "Building (-j$JOBS)"
	make -j"$JOBS"
	step "Installing"
	make install
)

if [ "$CONFIGURE_ONLY" = 1 ]; then exit 0; fi

# Where `make install` must have put things (bin/ and share/qemu/ under the
# prefix): fail here, with the tree, rather than in a later step.
for f in "bin/$SYSTEM_BIN" "bin/$IMG_BIN"; do
	[ -f "$STAGE/$f" ] || die_tree "$STAGE" "the build did not install $f"
done
[ -d "$STAGE/share/qemu" ] || die_tree "$STAGE" "the build did not install share/qemu"

# ---------------------------------------------------------------- prune
step "Pruning to what vmmbox uses"
find "$STAGE/bin" -type f ! -name "$SYSTEM_BIN" ! -name "$IMG_BIN" -delete
rm -rf "${STAGE:?}/include" "${STAGE:?}/lib" "${STAGE:?}/libexec" "${STAGE:?}/var" "${STAGE:?}/share/applications" "${STAGE:?}/share/icons" "${STAGE:?}/share/doc"
mkdir -p "$STAGE/share/qemu.keep"
for pattern in "${KEEP_SHARE[@]}"; do
	found=0
	for f in "$STAGE"/share/qemu/$pattern; do
		[ -f "$f" ] || continue
		cp "$f" "$STAGE/share/qemu.keep/"
		found=1
	done
	[ "$found" = 1 ] || die_tree "$STAGE" "the build installed no share/qemu/$pattern"
done
rm -rf "${STAGE:?}/share/qemu"
mv "$STAGE/share/qemu.keep" "$STAGE/share/qemu"
find "$STAGE/share" -mindepth 1 -maxdepth 1 ! -name qemu -exec rm -rf {} +

# ---------------------------------------------------------------- bundle libraries
case "$FLAVOUR" in
macos)
	step "Bundling libraries and signing"
	"$HERE/bundle-macos.sh" "$STAGE" "$SRC/accel/hvf/entitlements.plist"
	;;
linux)
	step "Bundling libraries"
	strip --strip-unneeded "$STAGE/bin/$SYSTEM_BIN" "$STAGE/bin/$IMG_BIN"
	"$HERE/bundle-linux.sh" "$STAGE" "$GFX_PREFIX"
	;;
windows)
	step "Bundling DLLs"
	strip --strip-unneeded "$STAGE/bin/$SYSTEM_BIN" "$STAGE/bin/$IMG_BIN"
	"$HERE/bundle-windows.sh" "$STAGE"
	;;
esac

# ---------------------------------------------------------------- notices
step "Writing licence notices"
cp "$SRC/COPYING" "$STAGE/COPYING"
cp "$SRC/COPYING.LIB" "$STAGE/COPYING.LIB"
BUILT_FROM="${GITHUB_SHA:-$(git -C "$HERE" rev-parse HEAD 2>/dev/null || echo unknown)}"
{
	cat <<NOTICE
vmmbox QEMU $QEMU_VERSION (bundle revision $BUNDLE_REV) for $TARGET

This is UNMODIFIED upstream QEMU, built from the release tarball
  $QEMU_URL
  sha256 $QEMU_SHA256
with the configure flags in packaging/qemu/build.sh and the device list in
packaging/qemu/devices/ of
  https://github.com/ericcurtin/vmmbox (commit $BUILT_FROM).
No patches are applied. That tarball is the complete corresponding source; to
rebuild this bundle, run packaging/qemu/build.sh $TARGET at that commit.

QEMU is licensed under the GNU General Public License, version 2 (COPYING), with
parts under other compatible licences; see the source tree. COPYING.LIB is the
GNU Lesser General Public License that covers parts of it.
NOTICE
	if [ -f "$STAGE/licenses/PACKAGES.txt" ]; then
		cat <<NOTICE

Bundled libraries (lib/ or beside the programs), dynamically linked and
replaceable: copied unmodified from the packages below, which are built from the
upstream sources their own packaging names. Each package's licence text is in
licenses/<package>/.

NOTICE
		cat "$STAGE/licenses/PACKAGES.txt"
		if [ -n "${GFX_PREFIX:-}" ]; then
			cat <<NOTICE

The last three entries are not packages: gfxstream (Apache-2.0 or MIT), rutabaga_gfx
(BSD-3-Clause, with its Rust crates linked in) and SwiftShader (Apache-2.0, with
the licences of its third-party code) are built unmodified from the commits listed,
by packaging/qemu/gfx.sh, for the Android guest's graphics. Their licence texts are
in licenses/gfxstream, licenses/rutabaga_gfx and licenses/swiftshader.
NOTICE
		fi
	fi
} >"$STAGE/NOTICE.txt"
if [ "$FLAVOUR" = macos ]; then
	BREW_LIBS=(glib gettext pcre2 libslirp pixman zstd) # formulae whose libraries are bundled
	{
		printf '\nBundled libraries (lib/), dynamically linked and replaceable: copied unmodified\n'
		printf 'from Homebrew, which builds them from the upstream sources named here.\n\n'
		for f in "${BREW_LIBS[@]}"; do
			printf '  %-9s %s\n' "$f" "$(brew list --versions "$f" | awk '{print $2}')"
		done
		cat <<'NOTICE'

  glib      LGPL-2.1-or-later   https://download.gnome.org/sources/glib/
  gettext   LGPL-2.1-or-later   https://ftp.gnu.org/gnu/gettext/   (libintl)
  pcre2     BSD-3-Clause        https://github.com/PCRE2Project/pcre2
  libslirp  BSD-3-Clause        https://gitlab.freedesktop.org/slirp/libslirp
  pixman    MIT                 https://www.pixman.org/
  zstd      BSD-3-Clause        https://github.com/facebook/zstd

Each library's licence text is in licenses/.
NOTICE
	} >>"$STAGE/NOTICE.txt"
	mkdir -p "$STAGE/licenses"
	for f in "${BREW_LIBS[@]}"; do
		prefix="$(brew --prefix "$f")"
		mkdir -p "$STAGE/licenses/$f"
		for lic in "$prefix"/COPYING* "$prefix"/LICENSE* "$prefix"/LICENCE*; do
			[ -f "$lic" ] && cp "$lic" "$STAGE/licenses/$f/"
		done
	done
fi

# ---------------------------------------------------------------- verify + archive
step "Smoke test"
"$HERE/smoke-test.sh" "$STAGE" "$TARGET"

step "Archiving"
ARCHIVE="vmmbox-qemu-$QEMU_VERSION-r$BUNDLE_REV-$TARGET.tar.xz"
# COPYFILE_DISABLE stops macOS tar adding ._ files; -9e because users download these.
(cd "$STAGE" && COPYFILE_DISABLE=1 XZ_OPT='-9e' tar -cJf "$OUT/$ARCHIVE" .)
(cd "$OUT" && printf '%s  %s\n' "$(sha256_of "$ARCHIVE")" "$ARCHIVE" >"$ARCHIVE.sha256")
printf '\n%s\n' "$OUT/$ARCHIVE" >&2
cat "$OUT/$ARCHIVE.sha256" >&2
