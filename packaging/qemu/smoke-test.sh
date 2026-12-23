#!/usr/bin/env bash
# Check that a QEMU install tree has what vmmbox needs and runs.
#
#   smoke-test.sh [--static-only | --runtime-only] <root> <target>
#
# Runs against the tree itself, so it proves the bundle is self-contained, not
# that the build host happened to have the libraries. The static checks read the
# binaries (otool, ldd, objdump); the runtime checks only run the bundle, and CI
# repeats them on a clean machine with no build dependencies.
#
# Targets are those of build.sh. Each must have its accelerator built in (hvf,
# kvm, whpx), even if this machine cannot use it. Linux builds have no TCG;
# macOS and Windows builds keep it.
#
# SMOKE_MIN_MACOS and SMOKE_MIN_GLIBC override the floors in VERSION, to test the
# checks on a machine newer than the floor.
#
# The aarch64 Linux bundle has no TCG, so its machine start needs a writable
# /dev/kvm; without one the check is SKIPPED (a warning, not a pass).
# SMOKE_REQUIRE_START=1 makes the skip a failure: set it on a KVM host.

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"
die() {
	printf 'smoke-test: FAIL: %s\n' "$*" >&2
	exit 1
}
ok() { printf 'smoke-test: ok: %s\n' "$*" >&2; }

phase=all
case "${1:-}" in
--static-only) phase=static; shift ;;
--runtime-only) phase=runtime; shift ;;
esac
[ $# -eq 2 ] || die "usage: $0 [--static-only | --runtime-only] <root> <target>"
root="$(CDPATH='' cd -- "$1" && pwd -P)"
target="$2"

MIN_MACOS="${SMOKE_MIN_MACOS:-$MIN_MACOS}"
MIN_GLIBC="${SMOKE_MIN_GLIBC:-$MIN_GLIBC}"

exe=""
extra_devices=""
ram_backend=""
case "$target" in
aarch64-apple-darwin) flavour=macos arch=aarch64 ;;
x86_64-unknown-linux-musl) flavour=linux arch=x86_64 ;;
aarch64-unknown-linux-musl) flavour=linux arch=aarch64 ;;
x86_64-pc-windows-msvc) flavour=windows arch=x86_64 ;;
*) die "unknown target: $target" ;;
esac
case "$flavour" in
macos) accels="hvf tcg" audio=coreaudio extra_devices=vhost-user-fs-pci ram_backend=memory-backend-shm ;;
linux) accels="kvm" audio=pa extra_devices="vhost-user-fs-pci virtio-gpu-rutabaga-pci" ram_backend=memory-backend-memfd ;;
windows) exe=.exe accels="whpx tcg" audio=dsound ;;
esac
case "$arch" in
x86_64)
	machine=q35
	firmware="bios-256k.bin kvmvapic.bin linuxboot_dma.bin"
	;;
aarch64)
	machine=virt
	firmware="edk2-aarch64-code.fd edk2-arm-vars.fd"
	;;
esac

qemu="$root/bin/qemu-system-$arch$exe"
img="$root/bin/qemu-img$exe"
[ -x "$qemu" ] || die_tree "$root" "missing $qemu"
[ -x "$img" ] || die_tree "$root" "missing $img"
[ -d "$root/share/qemu" ] || die_tree "$root" "missing $root/share/qemu"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# Output of the bundled QEMU, without Windows line endings. A QEMU that prints
# nothing must fail (nonempty), not pass a grep that matches nothing.
q() { { "$qemu" "$@" 2>&1 || true; } | tr -d '\r'; }
nonempty() {
	local what="$1" out="$2"
	[ -n "$out" ] || die "$what printed nothing"
}

# Whether dotted version $1 is newer than $2.
newer_than() { [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -n1)" = "$1" ]; }

check_version() {
	nonempty "$1 --version" "$2"
	case "$2" in
	*"$QEMU_VERSION"*) ok "$2" ;;
	*) die "$1: expected version $QEMU_VERSION, got: $2" ;;
	esac
}

# Whether process $1 is still running.
alive() { kill -0 "$1" 2>/dev/null; }

# Wait up to 5 s for process $1 to exit.
wait_gone() {
	local _
	for _ in $(seq 1 50); do
		alive "$1" || return 0
		sleep 0.1
	done
	return 1
}

# Start the machine paused (-S), with no monitor, serial or display (a stdio
# monitor mangles piped input on Windows), and require it to stay up for 3 s: a
# bad machine, firmware or device makes QEMU exit at once. Then end it.
start_paused() {
	local pid rc=0 _
	"$qemu" "$@" </dev/null >"$tmp/start.out" 2>&1 &
	pid=$!
	for _ in $(seq 1 30); do
		if ! alive "$pid"; then
			wait "$pid" || rc=$?
			die "could not start the $machine machine with its firmware (exit $rc): $(tr -d '\r' <"$tmp/start.out")"
		fi
		sleep 0.1
	done
	kill "$pid" 2>/dev/null || true
	wait_gone "$pid" || {
		kill -9 "$pid" 2>/dev/null || true
		wait_gone "$pid" || die "could not stop the $machine machine"
	}
	# Reap it; a killed process has a nonzero status.
	wait "$pid" 2>/dev/null || true
}

# A check that could not run is not a pass: say so loudly, and fail if
# SMOKE_REQUIRE_START=1.
skipped=""
skip_start() {
	[ "${SMOKE_REQUIRE_START:-}" != 1 ] || die "$1 (SMOKE_REQUIRE_START=1)"
	skipped="$1"
	printf 'smoke-test: SKIPPED: %s\n' "$1" >&2
	if [ -n "${GITHUB_ACTIONS:-}" ]; then printf '::warning::smoke-test SKIPPED: %s; run it on a KVM host with SMOKE_REQUIRE_START=1 before pinning\n' "$1"; fi
}

# ---------------------------------------------------------------- runtime
runtime_checks() {
	local out devices d f accel

	check_version qemu-system "$(q --version | sed -n 1p)"
	check_version qemu-img "$("$img" --version 2>&1 | tr -d '\r' | sed -n 1p)"

	out="$(q -machine help)"
	nonempty "-machine help" "$out"
	grep -q "^$machine " <<<"$out" || die "no $machine machine"
	ok "machine $machine"

	out="$(q -accel help)"
	nonempty "-accel help" "$out"
	for accel in $accels; do
		grep -qx "$accel" <<<"$out" || die "no $accel accelerator (-accel help said: $out)"
	done
	ok "accelerators: $accels"

	devices="$(q -device help)"
	nonempty "-device help" "$devices"
	for d in $extra_devices virtio-sound-pci virtio-blk-pci virtio-net-pci virtio-rng-pci; do
		grep -q "name \"$d\"" <<<"$devices" || die "missing device $d"
	done
	ok "devices: ${extra_devices:+$extra_devices, }sound, blk, net, rng"

	# gfxstream looks for SwiftShader and the Vulkan loader here.
	if [ "$flavour" = linux ]; then
		for f in lib64/vulkan/vk_swiftshader_icd.json lib64/vulkan/libvk_swiftshader.so lib64/vulkan/libvulkan.so.1; do
			[ -f "$root/bin/$f" ] || die "missing bin/$f"
		done
		ok "SwiftShader and the Vulkan loader in bin/lib64/vulkan"
	fi

	# Everything else that src/qemu.rs can ask for.
	"$HERE/check-devices.sh" "$qemu" "$target" || die "the QEMU lacks something vmmbox asks for (see above)"

	# virtio-fs shares guest RAM with the file server: memfd on Linux, POSIX shm on macOS.
	if [ -n "$ram_backend" ]; then
		out="$(q -object help)"
		grep -q "$ram_backend" <<<"$out" || die "no $ram_backend"
		ok "shared-memory backend $ram_backend"
	fi

	out="$(q -audiodev help)"
	grep -qx "$audio" <<<"$out" || die "no $audio audio driver"
	ok "audio driver $audio"

	"$img" create -f qcow2 -o compression_type=zstd "$tmp/t.qcow2" 1G >/dev/null || die "qcow2 with zstd compression unsupported"
	ok "qcow2 + zstd"

	for f in $firmware; do
		[ -f "$root/share/qemu/$f" ] || die "missing firmware share/qemu/$f"
	done
	[ -f "$root/share/qemu/efi-virtio.rom" ] || die "missing share/qemu/efi-virtio.rom (virtio-net loads it by default)"
	ok "firmware and ROMs"

	# QEMU must find its firmware relative to itself, not in the build prefix: start
	# a paused machine with the firmware looked up by name. Without TCG (Linux),
	# x86_64 uses the test accelerator (no guest runs) and aarch64 needs KVM.
	out="$(q -L help)"
	grep -Eq 'share[/\\]qemu' <<<"$out" || die "QEMU does not search the bundle's share/qemu (-L help said: $out)"
	local args=(-machine "$machine" -display none -nodefaults -S -monitor none -serial none)
	if [ "$arch" = aarch64 ]; then args+=(-bios edk2-aarch64-code.fd); fi
	case "$accels" in
	*tcg*)
		args+=(-accel tcg)
		if [ "$arch" = aarch64 ]; then args+=(-cpu max); fi
		;;
	*)
		if [ "$arch" = x86_64 ]; then
			args+=(-accel qtest)
		elif [ -w /dev/kvm ]; then
			args+=(-accel kvm -cpu host)
		else
			skip_start "no writable /dev/kvm: the $machine machine was not started"
			return 0
		fi
		;;
	esac
	start_paused "${args[@]}"
	ok "starts a $machine machine and finds its firmware in the bundle"
}

# ---------------------------------------------------------------- static
static_macos() {
	local bad newest f v major
	bad="$(external_deps "$qemu" "$img" "$root"/lib/*.dylib)"
	[ -z "$bad" ] || die "links outside the OS and the bundle: $bad"
	# The floor in VERSION must be true: nothing may need a newer macOS.
	newest=0
	for f in "$qemu" "$img" "$root"/lib/*.dylib; do
		v="$(otool -l "$f" | awk '/LC_BUILD_VERSION/ {b=1} b && /minos/ {print $2; exit}')"
		major="${v%%.*}"
		[ -z "$major" ] || [ "$major" -le "$newest" ] || newest="$major"
	done
	[ "$newest" -le "$MIN_MACOS" ] || die "the bundle needs macOS $newest, but VERSION says $MIN_MACOS"
	ok "needs macOS $newest or newer (VERSION says $MIN_MACOS)"
	codesign --verify --strict "$qemu" || die "invalid signature on qemu-system"
	codesign -d --entitlements - "$qemu" 2>/dev/null | grep -q com.apple.security.hypervisor || die "no Hypervisor entitlement"
	ok "self-contained, signed, HVF entitlement"
}

static_linux() {
	local tool
	for tool in ldd objdump readelf; do
		command -v "$tool" >/dev/null || die "$tool is needed for the static checks"
	done
	local f out name arrow path _ want newest v
	local files=("$qemu" "$img")
	for f in "$root"/lib/*.so*; do
		if [ -f "$f" ]; then files+=("$f"); fi
	done
	for f in "${files[@]}"; do
		out="$(env -u LD_LIBRARY_PATH ldd "$f")"
		if grep -q 'not found' <<<"$out"; then die "$f: $(grep 'not found' <<<"$out")"; fi
		while read -r name arrow path _; do
			[ "$arrow" = "=>" ] || continue
			case "$(readlink -f "$path")" in
			"$root"/*) ;;
			*) is_host_lib "$name" || die "$f resolves $name to $path, outside the bundle" ;;
			esac
		done <<<"$out"
		want="$RPATH_LIB"
		case "$f" in "$root"/bin/*) want="$RPATH_BIN" ;; esac
		out="$(readelf -d "$f" | grep -E '\((RUNPATH|RPATH)\)' || true)"
		case "$out" in
		*"[$want]"*) ;;
		*) die "$f has run path '$out', expected [$want]" ;;
		esac
	done
	ok "every library resolves inside the bundle (glibc and the loader excepted)"

	# glibc 2.41+ refuses libraries that want an executable stack.
	for f in "$root"/bin/lib64/vulkan/*.so*; do
		if readelf -lW "$f" | grep GNU_STACK | grep -q RWE; then die "$f needs an executable stack"; fi
	done

	# The floor in VERSION must be true: no symbol may need a newer glibc.
	newest=0
	for f in "${files[@]}"; do
		v="$(objdump -T "$f" | grep '\*UND\*' | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' | sort -V | tail -n1 || true)"
		if [ -n "$v" ] && newer_than "$v" "$newest"; then newest="$v"; fi
	done
	if newer_than "$newest" "$MIN_GLIBC"; then die "the bundle needs glibc $newest, but VERSION says $MIN_GLIBC"; fi
	ok "needs glibc $newest or newer (VERSION says $MIN_GLIBC)"
}

static_windows() {
	local f dll sys
	command -v objdump >/dev/null || die "objdump is needed for the static checks"
	sys="$(system32_dir)"
	for f in "$root"/bin/*.exe "$root"/bin/*.dll; do
		[ -f "$f" ] || continue
		while read -r dll; do
			[ -n "$dll" ] || continue
			if [ -f "$root/bin/$dll" ]; then continue; fi
			is_system_dll "$dll" "$sys" || die "$f needs $dll, which is neither in the bundle nor in $sys"
		done < <(pe_dlls "$f")
	done
	ok "every DLL is in the bundle or part of Windows"
	# WHPX being compiled in is checked at run time (-accel help).
}

if [ "$phase" != runtime ]; then
	case "$flavour" in
	macos) static_macos ;;
	linux) static_linux ;;
	windows) static_windows ;;
	esac
fi
if [ "$phase" != static ]; then
	runtime_checks
fi
if [ -n "$skipped" ]; then
	printf 'smoke-test: checks passed, but SKIPPED: %s\n' "$skipped" >&2
else
	printf 'smoke-test: all checks passed\n' >&2
fi
