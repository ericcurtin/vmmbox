#!/usr/bin/env bash
# Make a Linux QEMU install tree self-contained, except for glibc.
#
#   bundle-linux.sh <stage-dir>
#
# Copies every shared library the programs need (and, transitively, theirs) into
# <stage>/lib, except glibc and the loader: those must be the host's, so the
# bundle's floor is the glibc it was built against (MIN_GLIBC in VERSION).
# Then sets run paths so nothing outside the bundle is searched, and records each
# library's Debian package, version and copyright file for the licence notice.
# Debian and Ubuntu only.

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"

[ $# -eq 1 ] || die "usage: $0 <stage-dir>"
stage="$1"
[ -d "$stage/bin" ] || die "no $stage/bin"
libdir="$stage/lib"
licdir="$stage/licenses"
mkdir -p "$libdir" "$licdir"

: >"$libdir/.origin"
queue=()
for f in "$stage"/bin/*; do
	[ -f "$f" ] && queue+=("$f")
done

i=0
while [ "$i" -lt "${#queue[@]}" ]; do
	file="${queue[$i]}"
	i=$((i + 1))
	out="$(ldd "$file")"
	if grep -q 'not found' <<<"$out"; then
		die "$file needs a library that is not installed here:
$(grep 'not found' <<<"$out")"
	fi
	# "	libz.so.1 => /lib/x86_64-linux-gnu/libz.so.1 (0x...)"
	while read -r name arrow path _; do
		[ "$arrow" = "=>" ] || continue
		is_host_lib "$name" && continue
		[ -e "$libdir/$name" ] && continue
		cp -L "$path" "$libdir/$name"
		chmod u+w "$libdir/$name"
		printf '%s\t%s\n' "$name" "$path" >>"$libdir/.origin"
		queue+=("$libdir/$name")
	done <<<"$out"
done

command -v patchelf >/dev/null || die "patchelf is needed"
for f in "$stage"/bin/*; do
	if [ -f "$f" ]; then patchelf --set-rpath "$RPATH_BIN" "$f"; fi
done
for f in "$libdir"/*.so*; do
	if [ -f "$f" ]; then patchelf --set-rpath "$RPATH_LIB" "$f"; fi
done

# dpkg -S does not follow merged-usr's /lib -> /usr/lib symlink, so try the path
# under both and the real path of a symlink.
owner() {
	local p real
	p="$1"
	real="$(readlink -f "$p")"
	for candidate in "$p" "$real" "${real#/usr}" "/usr${real}"; do
		if dpkg -S "$candidate" 2>/dev/null | head -n1 | cut -d: -f1 | grep .; then return 0; fi
	done
	return 1
}
: >"$licdir/PACKAGES.txt"
while IFS=$'\t' read -r name path; do
	pkg="$(owner "$path" || true)"
	[ -n "$pkg" ] || die "$path (bundled as $name) belongs to no Debian package, so its licence cannot be shipped"
	echo "$pkg" >>"$licdir/.pkgs"
done <"$libdir/.origin"
sort -u "$licdir/.pkgs" | while read -r pkg; do
	mkdir -p "$licdir/$pkg"
	cp "/usr/share/doc/$pkg/copyright" "$licdir/$pkg/copyright" || die "no copyright file for $pkg"
	printf '  %-24s %s\n' "$pkg" "$(dpkg-query -W -f='${Version}' "$pkg")" >>"$licdir/PACKAGES.txt"
done
rm -f "$licdir/.pkgs" "$libdir/.origin"

printf 'bundled %d libraries into %s\n' "$(find "$libdir" -name '*.so*' | wc -l | tr -d ' ')" "$libdir" >&2
