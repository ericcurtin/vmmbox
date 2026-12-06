#!/usr/bin/env bash
# Make a Windows QEMU install tree self-contained.
#
#   bundle-windows.sh <stage-dir>
#
# Run in the MSYS2 UCRT64 shell the programs were built in, on the tree build.sh
# installed (programs in bin/, data in share/qemu/). Copies every DLL the
# programs need (and, transitively, theirs) from $MINGW_PREFIX/bin into
# <stage>/bin, where Windows looks first. A DLL not in $MINGW_PREFIX/bin must be
# part of Windows itself, or it is an error. Also copies each owning package's
# licence files into <stage>/licenses and lists the packages for the notice.

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"

[ $# -eq 1 ] || die "usage: $0 <stage-dir>"
stage="$1"
bindir="$stage/bin"
[ -d "$stage" ] || die "no $stage"
for f in bin/qemu-system-x86_64.exe bin/qemu-img.exe; do
	[ -f "$stage/$f" ] || die_tree "$stage" "no $f in the install tree"
done
[ -d "$stage/share/qemu" ] || die_tree "$stage" "no share/qemu in the install tree"
: "${MINGW_PREFIX:?run this in an MSYS2 UCRT64 shell}"
sys="$(system32_dir)"
licdir="$stage/licenses"
mkdir -p "$licdir"

queue=()
for f in "$bindir"/*.exe; do
	queue+=("$f")
done

copied=()
i=0
while [ "$i" -lt "${#queue[@]}" ]; do
	file="${queue[$i]}"
	i=$((i + 1))
	while read -r dll; do
		[ -n "$dll" ] || continue
		[ -e "$bindir/$dll" ] && continue
		if [ -f "$MINGW_PREFIX/bin/$dll" ]; then
			cp "$MINGW_PREFIX/bin/$dll" "$bindir/$dll"
			strip --strip-unneeded "$bindir/$dll" 2>/dev/null || true
			copied+=("$dll")
			queue+=("$bindir/$dll")
			continue
		fi
		is_system_dll "$dll" "$sys" || die "$file needs $dll, which is neither in $MINGW_PREFIX/bin nor part of Windows"
	done < <(pe_dlls "$file")
done

: >"$licdir/PACKAGES.txt"
pkgs=()
for dll in "${copied[@]}"; do
	pkg="$(pacman -Qoq "$MINGW_PREFIX/bin/$dll" 2>/dev/null | head -n1 || true)"
	[ -n "$pkg" ] || die "$dll belongs to no MSYS2 package, so its licence cannot be shipped"
	pkgs+=("$pkg")
done
# One entry per package (the GCC runtime DLLs share one); its licence files are
# whatever it installs under share/licenses.
while read -r pkg; do
	[ -n "$pkg" ] || continue
	short="${pkg#"$MINGW_PACKAGE_PREFIX"-}"
	mkdir -p "$licdir/$short"
	n=0
	while read -r lic; do
		[ -f "$lic" ] || continue
		cp "$lic" "$licdir/$short/"
		n=$((n + 1))
	done < <(pacman -Ql "$pkg" | awk '{print $2}' | grep "^$MINGW_PREFIX/share/licenses/" || true)
	if [ "$n" -eq 0 ]; then
		printf 'bundle-windows.sh: warning: %s installs no licence files\n' "$pkg" >&2
	fi
	printf '  %-24s %s\n' "$short" "$(pacman -Q "$pkg" | awk '{print $2}')" >>"$licdir/PACKAGES.txt"
done < <(printf '%s\n' "${pkgs[@]}" | sort -u)

printf 'bundled %d DLLs into %s\n' "${#copied[@]}" "$bindir" >&2
