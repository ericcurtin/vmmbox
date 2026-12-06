#!/usr/bin/env bash
# Make a macOS QEMU install tree self-contained.
#
#   bundle-macos.sh <stage-dir> <hvf-entitlements.plist>
#
# QEMU links Homebrew's dylibs by absolute path. This copies each one (and,
# transitively, theirs) into <stage>/lib, makes every reference relative
# (@executable_path/../lib for programs, @loader_path for libraries), and
# re-signs everything: arm64 refuses to run a file whose signature the rewrite
# broke, and qemu-system needs the Hypervisor entitlement for HVF.
#
# bash 3.2 compatible (what macOS ships).

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"

[ $# -eq 2 ] || die "usage: $0 <stage-dir> <entitlements.plist>"
stage="$1"
entitlements="$2"
[ -d "$stage/bin" ] || die "no $stage/bin"
[ -f "$entitlements" ] || die "no such file: $entitlements"
libdir="$stage/lib"
mkdir -p "$libdir"

realpath_of() {
	python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$1"
}

queue=()
for f in "$stage"/bin/*; do
	[ -f "$f" ] && queue+=("$f")
done

i=0
while [ "$i" -lt "${#queue[@]}" ]; do
	file="${queue[$i]}"
	i=$((i + 1))
	case "$file" in
	"$stage"/bin/*) prefix='@executable_path/../lib' ;;
	*) prefix='@loader_path' ;;
	esac
	while IFS= read -r dep; do
		is_external_dylib "$dep" || continue
		name="$(basename "$dep")"
		if [ ! -e "$libdir/$name" ]; then
			cp "$(realpath_of "$dep")" "$libdir/$name"
			chmod u+w "$libdir/$name"
			install_name_tool -id "@loader_path/$name" "$libdir/$name" 2>/dev/null
			queue+=("$libdir/$name")
		fi
		install_name_tool -change "$dep" "$prefix/$name" "$file" 2>/dev/null
	done < <(macho_deps "$file")
done

leftover="$(external_deps "$stage"/bin/* "$libdir"/*.dylib)"
[ -z "$leftover" ] || die "still linked to external libraries:
$leftover"

# Re-sign, libraries first. Ad-hoc: HVF needs no Developer ID, and vmmbox
# fetches these itself, so they carry no quarantine flag.
for lib in "$libdir"/*.dylib; do
	codesign --force --sign - "$lib" 2>/dev/null
done
for bin in "$stage"/bin/*; do
	[ -f "$bin" ] || continue
	case "$(basename "$bin")" in
	qemu-system-*) codesign --force --sign - --entitlements "$entitlements" "$bin" 2>/dev/null ;;
	*) codesign --force --sign - "$bin" 2>/dev/null ;;
	esac
done

# An invalid signature makes arm64 kill the process silently: verify, do not trust signing.
for f in "$stage"/bin/* "$libdir"/*.dylib; do
	[ -f "$f" ] || continue
	codesign --verify --strict "$f" || die "invalid signature: $f"
done
for bin in "$stage"/bin/qemu-system-*; do
	[ -f "$bin" ] || continue
	if ! codesign -d --entitlements - "$bin" 2>/dev/null | grep -q 'com.apple.security.hypervisor'; then
		die "$bin lost the Hypervisor entitlement; HVF would not work"
	fi
done

printf 'bundled %d libraries into %s\n' "$(find "$libdir" -name '*.dylib' | wc -l | tr -d ' ')" "$libdir" >&2
