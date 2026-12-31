#!/usr/bin/env bash
# Build the Android guest's host graphics stack for the Linux bundles: gfxstream,
# rutabaga_gfx_ffi (linked by QEMU's virtio-gpu-rutabaga) and SwiftShader (software Vulkan).
# No macOS bundle: gfxstream's GLES side would need libEGL/libGLESv2 built from ANGLE.
#
#   packaging/qemu/gfx.sh <prefix> [--work DIR] [--jobs N]
#
# Installs under <prefix> (lib/, include/, lib/swiftshader/). Run it in the ubuntu:22.04
# container after deps-linux.sh; sources are fetched at the commits VERSION pins, unpatched.
set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"
# shellcheck source=/dev/null
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
step() { printf '\n==> %s\n' "$*" >&2; }

PREFIX=""
WORK="$PWD/build/gfx"
JOBS="${JOBS:-$(nproc)}"
while [ $# -gt 0 ]; do
	case "$1" in
	--work) WORK="${2:?}"; shift 2 ;;
	--jobs) JOBS="${2:?}"; shift 2 ;;
	-h | --help) sed -n '2,/^set /p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
	-*) die "unknown option: $1" ;;
	*) [ -z "$PREFIX" ] || die "one prefix only"; PREFIX="$1"; shift ;;
	esac
done
[ -n "$PREFIX" ] || die "usage: $0 <prefix> (see --help)"
[ "$(uname -s)" = Linux ] || die "this builds the Linux bundles' graphics stack (see the header for macOS)"
mkdir -p "$PREFIX" "$WORK"
PREFIX="$(CDPATH='' cd -- "$PREFIX" && pwd)"
WORK="$(CDPATH='' cd -- "$WORK" && pwd)"

# fetch <name> <url> <commit>: a shallow checkout of exactly that commit.
fetch() {
	local name="$1" url="$2" commit="$3" dir="$WORK/$1"
	if [ -d "$dir/.git" ] && [ "$(git -C "$dir" rev-parse HEAD)" = "$commit" ]; then return 0; fi
	rm -rf "${dir:?}"
	mkdir -p "$dir"
	git -C "$dir" init -q
	git -C "$dir" remote add origin "$url"
	git -C "$dir" fetch -q --depth 1 origin "$commit"
	git -C "$dir" checkout -q FETCH_HEAD
	[ "$(git -C "$dir" rev-parse HEAD)" = "$commit" ] || die "$name is not at $commit"
}

# ---------------------------------------------------------------- gfxstream
step "gfxstream $GFXSTREAM_COMMIT"
fetch gfxstream "$GFXSTREAM_URL" "$GFXSTREAM_COMMIT"
# Static C++ runtime: the host's Mesa loads into the same process and needs its own
# (newer) libstdc++, not a bundled older one. -fno-math-errno is crosvm's recipe.
STATIC_ARGS=(-Dcpp_link_args=-static-libstdc++ -Dc_link_args=-static-libgcc)
RECONFIGURE=()
[ ! -f "$WORK/gfxstream-build/build.ninja" ] || RECONFIGURE=(--reconfigure)
meson setup "$WORK/gfxstream-build" "$WORK/gfxstream" ${RECONFIGURE[@]+"${RECONFIGURE[@]}"} \
	--prefix="$PREFIX" --libdir=lib --buildtype=release -Dc_args=-fno-math-errno -Dcpp_args=-fno-math-errno \
	"${STATIC_ARGS[@]}"
# An existing build dir keeps its old options.
meson configure "$WORK/gfxstream-build" "${STATIC_ARGS[@]}"
ninja -C "$WORK/gfxstream-build" -j"$JOBS"
ninja -C "$WORK/gfxstream-build" install

# ---------------------------------------------------------------- rutabaga
step "rutabaga_gfx_ffi $RUTABAGA_COMMIT"
fetch rutabaga "$RUTABAGA_URL" "$RUTABAGA_COMMIT"
(
	cd "$WORK/rutabaga"
	# GFXSTREAM_PATH links just -lgfxstream_backend; the pkg-config route adds libstdc++.
	GFXSTREAM_PATH="$PREFIX/lib" CARGO_TARGET_DIR="$WORK/rutabaga-target" \
		cargo build --release --locked -p rutabaga_gfx_ffi --features gfxstream -j"$JOBS" \
		|| GFXSTREAM_PATH="$PREFIX/lib" CARGO_TARGET_DIR="$WORK/rutabaga-target" \
			cargo build --release -p rutabaga_gfx_ffi --features gfxstream -j"$JOBS"
)
# Cargo, not upstream's meson recipe (needs Meson 1.3, re-downloads every crate).
mkdir -p "$PREFIX/include/rutabaga_gfx" "$PREFIX/lib/pkgconfig"
cp "$WORK/rutabaga/ffi/src/include/rutabaga_gfx_ffi.h" "$PREFIX/include/rutabaga_gfx/"
cp "$WORK/rutabaga-target/release/librutabaga_gfx_ffi.so" "$PREFIX/lib/librutabaga_gfx_ffi.so.0"
ln -sf librutabaga_gfx_ffi.so.0 "$PREFIX/lib/librutabaga_gfx_ffi.so"
cat >"$PREFIX/lib/pkgconfig/rutabaga_gfx_ffi.pc" <<EOF
prefix=$PREFIX
libdir=\${prefix}/lib
includedir=\${prefix}/include
Name: rutabaga_gfx_ffi
Description: C FFI bindings to Rutabaga VGI
Version: $(sed -n 's/^version = "\(.*\)"/\1/p' "$WORK/rutabaga/ffi/Cargo.toml" | head -n1)
Libs: -L\${libdir} -lrutabaga_gfx_ffi
Cflags: -I\${includedir}
EOF

# ---------------------------------------------------------------- SwiftShader
step "SwiftShader $SWIFTSHADER_COMMIT"
fetch swiftshader "$SWIFTSHADER_URL" "$SWIFTSHADER_COMMIT"
(
	cd "$WORK/swiftshader"
	# Skip llvm-project, tests, benchmarks.
	git -c protocol.file.allow=always submodule update --init --depth 1 \
		third_party/cppdap third_party/json third_party/libbacktrace/src third_party/glslang
)
# Vulkan only (host Mesa does GLES); noexecstack because glibc 2.41 refuses otherwise.
# gfxstream maps only page-aligned device memory into the guest; the default is 256.
cmake -S "$WORK/swiftshader" -B "$WORK/swiftshader-build" -G Ninja -DCMAKE_BUILD_TYPE=Release \
	-DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ \
	-DCMAKE_CXX_FLAGS=-DSWIFTSHADER_DEVICE_MEMORY_ALLOCATION_ALIGNMENT=4096 \
	-DSWIFTSHADER_BUILD_TESTS=OFF -DSWIFTSHADER_BUILD_BENCHMARKS=OFF -DSWIFTSHADER_BUILD_PVR=OFF \
	-DSWIFTSHADER_BUILD_WSI_XCB=OFF -DSWIFTSHADER_BUILD_WSI_WAYLAND=OFF -DSWIFTSHADER_BUILD_CPPDAP=OFF \
	-DSWIFTSHADER_BUILD_EGL=OFF -DSWIFTSHADER_BUILD_GLESv2=OFF -DSWIFTSHADER_WARNINGS_AS_ERRORS=OFF \
	"-DCMAKE_SHARED_LINKER_FLAGS=-Wl,-z,noexecstack -static-libstdc++ -static-libgcc"
ninja -C "$WORK/swiftshader-build" -j"$JOBS" vk_swiftshader
sd="$PREFIX/lib/swiftshader"
mkdir -p "$sd"
cp "$WORK/swiftshader-build/Linux/libvk_swiftshader.so" "$WORK/swiftshader-build/Linux/vk_swiftshader_icd.json" "$sd/"
strip --strip-unneeded "$sd/libvk_swiftshader.so" "$PREFIX/lib/librutabaga_gfx_ffi.so.0" "$PREFIX/lib/libgfxstream_backend.so.0.1.2"

# For bundle-linux.sh's licence notice.
lic="$PREFIX/licenses"
rm -rf "${lic:?}"
mkdir -p "$lic/gfxstream" "$lic/rutabaga_gfx" "$lic/swiftshader"
cp "$WORK/gfxstream/LICENSE" "$lic/gfxstream/"
cp "$WORK/rutabaga/LICENSE" "$lic/rutabaga_gfx/"
[ ! -f "$WORK/rutabaga/ffi/LICENSE" ] || cp "$WORK/rutabaga/ffi/LICENSE" "$lic/rutabaga_gfx/LICENSE.ffi"
cp "$WORK/swiftshader/LICENSE.txt" "$lic/swiftshader/"
for d in llvm-10.0 SPIRV-Tools SPIRV-Headers marl subzero astc-encoder; do
	for f in "$WORK/swiftshader/third_party/$d"/LICENSE* "$WORK/swiftshader/third_party/$d"/llvm/LICENSE*; do
		[ -f "$f" ] && cp "$f" "$lic/swiftshader/LICENSE.$d.$(basename "$f")"
	done
done
cat >"$lic/SOURCES.txt" <<EOF
  gfxstream                $GFXSTREAM_COMMIT  ($GFXSTREAM_URL)
  rutabaga_gfx_ffi         $RUTABAGA_COMMIT  ($RUTABAGA_URL; Rust crates statically linked, MIT or Apache-2.0)
  swiftshader              $SWIFTSHADER_COMMIT  ($SWIFTSHADER_URL)
EOF

step "Installed into $PREFIX"
ls -la "$PREFIX/lib" "$sd" >&2
