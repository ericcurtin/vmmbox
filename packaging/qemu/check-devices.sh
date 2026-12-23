#!/usr/bin/env bash
# Check that a QEMU build has every device, object, machine, accelerator, CPU
# model, audio driver, network and character backend that vmmbox can ask it for.
#
#   check-devices.sh <qemu-system-binary> <target>
#
# The names are read out of src/qemu.rs, src/qmp.rs and src/android/launch.rs
# (the program text, not the unit tests), so a name added there that devices/
# lacks fails here, not when a user starts a VM. Targets are those of build.sh.
#
# Names in OPTIONAL are used only when the build has them: the host GPU needs
# libraries the bundle leaves out, and HDA is the fallback for a QEMU without
# virtio-sound. virtio-fs is optional on Windows (no file server there) and
# the Android guest's rutabaga GPU exists in the Linux bundles only.

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"
fail() {
	printf 'check-devices: FAIL: %s\n' "$*" >&2
	exit 1
}
ok() { printf 'check-devices: ok: %s\n' "$*" >&2; }

[ $# -eq 2 ] || fail "usage: $0 <qemu-system-binary> <target>"
qemu="$1"
target="$2"
[ -x "$qemu" ] || fail "$qemu is not executable"

OPTIONAL=" virtio-gpu-gl-pci intel-hda hda-duplex egl-headless pipewire alsa wasapi "

case "$target" in
aarch64-apple-darwin) os=Mac arch=Aarch64 accel=hvf ;;
x86_64-unknown-linux-musl) os=Linux arch=X86_64 accel=kvm ;;
aarch64-unknown-linux-musl) os=Linux arch=Aarch64 accel=kvm ;;
x86_64-pc-windows-msvc) os=Windows arch=X86_64 accel=whpx ;;
*) fail "unknown target: $target" ;;
esac
# No virtio-fs on Windows: vhost-user is not built there.
if [ "$os" = Windows ]; then OPTIONAL="${OPTIONAL}vhost-user-fs-pci "; fi
if [ "$os" != Linux ]; then OPTIONAL="${OPTIONAL}virtio-gpu-rutabaga-pci "; fi

# A source file without its unit tests (they come last), on one line.
code() { sed '/^#\[cfg(.*test/,$d' "$1" | tr -s '[:space:]' ' '; }
src="$(code "$HERE/../../src/qemu.rs") $(code "$HERE/../../src/qmp.rs") $(code "$HERE/../../src/android/launch.rs")"
[ "${#src}" -gt 1000 ] || fail "found no source in $HERE/../../src"

# The names after the last quote of every match of regex $1 in the source
# (not "help": that is vmmbox asking QEMU what it has).
names() { { grep -Eo "$1" <<<"$src" || true; } | sed -E 's/^.*"//; s/[^a-z0-9_.-].*$//' | grep -vx help | sort -u || true; }

# Output of the QEMU, without Windows line endings and indentation.
q() { { "$qemu" "$@" 2>&1 </dev/null || true; } | tr -d '\r' | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//'; }

# Whether $1 is a name that need not exist.
optional() { case "$OPTIONAL" in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
# Whether QEMU knows the device or object $2 of option $1 (-device, -object):
# it lists the properties, but exits 0 and complains on stderr if there is none.
# Not `q | grep -q`: grep exits at the first line and the writer, still
# writing, gets SIGPIPE, which pipefail turns into a failure now and then.
has_options() {
	local out
	out="$(q "$1" "$2,help")"
	grep -q ' options:$' <<<"$out"
}
# Whether the listing $2 has $1 as a line of its own.
listed() { grep -Fxq -- "$1" <<<"$2"; }

missing=""
# need <kind> <name> <1 if the build has it, else 0>
need() {
	if [ "$3" = 1 ]; then return 0; fi
	if optional "$2"; then
		printf 'check-devices: note: no %s %s in this build (optional)\n' "$1" "$2" >&2
	else
		missing="$missing
  $1 $2"
	fi
}

# check_listed <kind> <listing> <names>: each name must be a line of the listing.
check_listed() {
	local n have
	[ -n "$3" ] || fail "found no $1 names in the source: this script needs updating"
	for n in $3; do
		if listed "$n" "$2"; then have=1; else have=0; fi
		need "$1" "$n" "$have"
	done
}

# ---- devices: -device NAME, has_device("NAME"), the GPU's String::from("NAME-pci")
# and GPU_DEVICE, and the Android guest's MMIO "virtio-*-device"
devices="$(
	{
		names '"-device", (format!\( *)?"[a-z][a-z0-9_.-]*'
		names 'has_device\("[a-z][a-z0-9_.-]*'
		names 'String::from\("[a-z][a-z0-9_-]*-pci'
		names 'GPU_DEVICE: &str = "[a-z][a-z0-9_-]*'
		names '"virtio-[a-z]+-device'
	} | sort -u
)"
# Flash drives for the UEFI firmware are a device of their own (aarch64 guests only).
if [ "$arch" = Aarch64 ] && grep -Fq 'if=pflash' <<<"$src"; then devices="$devices
cfi.pflash01"; fi
[ -n "$devices" ] || fail "found no -device names in src/qemu.rs: this script needs updating"
present=""
for d in $devices; do
	if has_options -device "$d"; then have=1; present="$present $d"; else have=0; fi
	need device "$d" "$have"
done
ok "devices:$present"

# ---- objects: the shareable RAM backends, one per OS (Windows has no virtio-fs)
objects="$(names '"memory-backend-[a-z]+')"
[ -n "$objects" ] || fail "found no memory-backend names in src/qemu.rs: this script needs updating"
case "$os" in Linux) want_object=memory-backend-memfd ;; Mac) want_object=memory-backend-shm ;; *) want_object="" ;; esac
if [ -n "$want_object" ]; then
	listed "$want_object" "$objects" || fail "src/qemu.rs no longer names $want_object for $os: this script needs updating"
	if has_options -object "$want_object"; then have=1; else have=0; fi
	need object "$want_object" "$have"
	ok "object: $want_object"
fi

# ---- machine, accelerator and CPU model: "<arch> <machine> <accel> <cpu>"
triples="$(
	{
		{ grep -Eo 'Arch::[A-Za-z0-9_]+, Accel::[A-Za-z]+\) => \("[a-z0-9]+", "[a-z]+[^"]*", "[A-Za-z0-9]+"\)' <<<"$src" || true; } |
			sed -E 's/Arch::([A-Za-z0-9_]+), Accel::[A-Za-z]+\) => \("([a-z0-9]+)", "([a-z]+)[^"]*", "([A-Za-z0-9]+)"\)/\1 \2 \3 \4/'
		# The WHPX profiles of x86_64 guests.
		{ grep -Eo 'WhpxProfile::[A-Za-z]+ => \("[a-z0-9]+", "whpx[^"]*", "[A-Za-z0-9]+"\)' <<<"$src" || true; } |
			sed -E 's/WhpxProfile::[A-Za-z]+ => \("([a-z0-9]+)", "([a-z]+)[^"]*", "([A-Za-z0-9]+)"\)/X86_64 \1 \2 \3/'
	} | sort -u
)"
[ -n "$triples" ] || fail "found no machine/accelerator/CPU triples in src/qemu.rs: this script needs updating"
machines=""
cpus=""
while read -r a m x c; do
	[ "$a" = "$arch" ] || continue
	machines="$machines $m"
	if [ "$x" = "$accel" ]; then cpus="$cpus $c"; fi
done <<<"$triples"
[ -n "$machines" ] || fail "src/qemu.rs has no machine for $arch"
machines="$(tr ' ' '\n' <<<"$machines" | sort -u | grep . | tr '\n' ' ')"
check_listed machine "$(q -machine help | awk '{print $1}')" "$machines"
ok "machines: ${machines% }"
check_listed accelerator "$(q -accel help)" "$accel"
ok "accelerator: $accel"
cpu_help="$(q -cpu help | tr -s '[:space:]' '\n')"
for c in $cpus; do
	# host is what the accelerator provides, which -accel help vouched for.
	if [ "$c" = host ]; then continue; fi
	if listed "$c" "$cpu_help"; then have=1; else have=0; fi
	need cpu "$c" "$have"
done
ok "cpu models:$cpus"

# ---- audio: at least one of the OS's backends
audio_help="$(q -audiodev help)"
backends="$({ grep -Eo "Os::$os => &\[[^]]*\]" <<<"$src" || true; } | { grep -Eo '"[a-z]+"' || true; } | tr -d '"')"
[ -n "$backends" ] || fail "found no audio backends for $os in src/qemu.rs: this script needs updating"
found=""
for b in $backends; do
	if listed "$b" "$audio_help"; then found="$found $b"; fi
done
if [ -n "$found" ]; then
	ok "audio backends:$found"
else
	missing="$missing
  an audio backend (one of: $(tr '\n' ' ' <<<"$backends"))"
fi

# ---- displays, network and character backends
check_listed display "$(q -display help)" "$(names '"-display", (format!\( *)?"[a-z-]+')"
# These two listings need a machine and an accelerator: the empty machine on the
# test accelerator is always there, even where KVM or a default machine is not.
check_listed netdev "$(q -machine none -accel qtest -netdev help)" "$(names '"-netdev", format!\( *"[a-z]+')"
check_listed chardev "$(q -machine none -accel qtest -chardev help)" "$(names 'format!\( *"(socket|file),id=')"
ok "display, netdev and chardev backends"

if [ -n "$missing" ]; then
	fail "this QEMU lacks what vmmbox asks for (add it to devices/, or to OPTIONAL here if vmmbox copes without it):$missing"
fi
printf 'check-devices: every name that src/qemu.rs uses is available\n' >&2
