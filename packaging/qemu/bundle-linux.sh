#!/usr/bin/env bash
# Make a Linux QEMU install tree self-contained, except for glibc.
#
#   bundle-linux.sh <stage-dir> [<gfx-prefix>]
#
# Copies every shared library the programs need (and, transitively, theirs) into
# <stage>/lib, except glibc and the loader: those must be the host's, so the
# bundle's floor is the glibc it was built against (MIN_GLIBC in VERSION).
# Then sets run paths so nothing outside the bundle is searched, and records each
# library's Debian package, version and copyright file for the licence notice.
# Debian and Ubuntu only.
#
# <gfx-prefix> is gfx.sh's install tree: those libraries are built from source, so
# their licences come from <gfx-prefix>/licenses.

set -euo pipefail

# shellcheck source=lib.sh
. "$(dirname -- "$0")/lib.sh"

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  die "usage: $0 <stage-dir> [<gfx-prefix>]"
fi
stage="$1"
gfx="${2:-}"
[ -d "$stage/bin" ] || die "no $stage/bin"
libdir="$stage/lib"
licdir="$stage/licenses"
mkdir -p "$libdir" "$licdir"

: >"$libdir/.origin"
queue=()
for f in "$stage"/bin/*; do
	[ -f "$f" ] && queue+=("$f")
done

# gfxstream looks for <program dir>/lib64/vulkan/vk_swiftshader_icd.json.
vkdir="$stage/bin/lib64/vulkan"
if [ -n "$gfx" ]; then
	mkdir -p "$vkdir"
	cp "$gfx/lib/swiftshader/libvk_swiftshader.so" "$gfx/lib/swiftshader/vk_swiftshader_icd.json" "$vkdir/"
	queue+=("$vkdir/libvk_swiftshader.so")
	# gfxstream prefers a loader here, so a host without libvulkan1 still renders.
	loader="$(ldconfig -p | awk '/libvulkan\.so\.1 / {print $NF; exit}')"
	[ -f "$loader" ] || die "libvulkan.so.1 (libvulkan1) is not installed here"
	cp -L "$loader" "$vkdir/libvulkan.so.1"
	chmod u+w "$vkdir/libvulkan.so.1"
	printf 'libvulkan.so.1\t%s\n' "$loader" >>"$libdir/.origin"
	queue+=("$vkdir/libvulkan.so.1")
fi

i=0
while [ "$i" -lt "${#queue[@]}" ]; do
	file="${queue[$i]}"
	i=$((i + 1))
	# No run path yet, so point ldd at <gfx-prefix>/lib.
	out="$(LD_LIBRARY_PATH="${gfx:+$gfx/lib}" ldd "$file")"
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
# shellcheck disable=SC2016 # literal: the loader expands $ORIGIN
if [ -n "$gfx" ]; then
	for f in "$vkdir"/*.so*; do patchelf --set-rpath '$ORIGIN/../../../lib' "$f"; done
fi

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
	if [ -n "$gfx" ]; then
		case "$(readlink -f "$path")" in
		"$(readlink -f "$gfx")"/lib/*) continue ;; # built from source: its licences are copied below
		esac
	fi
	pkg="$(owner "$path" || true)"
	[ -n "$pkg" ] || die "$path (bundled as $name) belongs to no Debian package, so its licence cannot be shipped"
	echo "$pkg" >>"$licdir/.pkgs"
done <"$libdir/.origin"
sort -u "$licdir/.pkgs" | while read -r pkg; do
	mkdir -p "$licdir/$pkg"
	cp "/usr/share/doc/$pkg/copyright" "$licdir/$pkg/copyright" || die "no copyright file for $pkg"
	printf '  %-24s %s\n' "$pkg" "$(dpkg-query -W -f='${Version}' "$pkg")" >>"$licdir/PACKAGES.txt"
done
if [ -n "$gfx" ]; then
	# gfx.sh's licences/<name>/ and SOURCES.txt (name, commit).
	cp -R "$gfx/licenses/." "$licdir/"
	cat "$licdir/SOURCES.txt" >>"$licdir/PACKAGES.txt"
	rm -f "$licdir/SOURCES.txt"
fi
rm -f "$licdir/.pkgs" "$libdir/.origin"

printf 'bundled %d libraries into %s\n' "$(find "$libdir" -name '*.so*' | wc -l | tr -d ' ')" "$libdir" >&2
