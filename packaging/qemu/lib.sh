#!/usr/bin/env bash
# Helpers shared by the scripts in this directory: source it, do not run it.
# Sets HERE (this directory) and loads VERSION. Works in bash 3.2 and MSYS2.
# shellcheck disable=SC2034 # the variables are used by the scripts that source this

HERE="$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=VERSION
. "$HERE/VERSION"

die() {
	printf '%s: %s\n' "${0##*/}" "$*" >&2
	exit 1
}

# Fail with a listing of an install tree: "the file is missing" is not enough to
# fix a layout mistake from a CI log. Usage: die_tree <dir> <message>
die_tree() {
	local dir="$1"
	shift
	{
		printf '%s: %s\n' "${0##*/}" "$*"
		printf 'contents of %s (find -maxdepth 3):\n' "$dir"
		find "$dir" -maxdepth 3 | sort | sed 's/^/  /'
	} >&2
	exit 1
}

# Linux bundle run paths: programs look in ../lib, libraries beside themselves.
# shellcheck disable=SC2016 # literal: the loader expands $ORIGIN
RPATH_BIN='$ORIGIN/../lib' RPATH_LIB='$ORIGIN'

# Linux: libraries that come from the host, never bundled. libgcc_s is included
# because the host's Mesa, in the same process, needs its own version.
is_host_lib() {
	case "$1" in
	ld-linux*.so* | linux-vdso.so* | libc.so.* | libm.so.* | libdl.so.* | libpthread.so.* | librt.so.* | \
		libutil.so.* | libresolv.so.* | libanl.so.* | libnsl.so.* | libBrokenLocale.so.* | libnss_*.so.* | \
		libgcc_s.so.*)
		return 0
		;;
	*) return 1 ;;
	esac
}

# macOS: a library outside the OS, which must travel with the binaries.
is_external_dylib() {
	case "$1" in
	/opt/homebrew/* | /usr/local/* | /opt/local/*) return 0 ;;
	*) return 1 ;;
	esac
}

# The install names a Mach-O file links (for a dylib, its own name comes first).
macho_deps() { otool -L "$1" | tail -n +2 | awk '{print $1}'; }

# "file -> library" for every external library the given files still link.
external_deps() {
	local f dep
	for f in "$@"; do
		[ -f "$f" ] || continue
		while IFS= read -r dep; do
			if is_external_dylib "$dep"; then printf '%s -> %s\n' "$f" "$dep"; fi
		done < <(macho_deps "$f")
	done
}

# The DLLs a PE file imports.
pe_dlls() { objdump -p "$1" | awk '/DLL Name:/ {print $3}' | tr -d '\r'; }

system32_dir() { echo "$(cygpath -u "${SYSTEMROOT:-C:\\Windows}")/System32"; }

# Whether a DLL is part of Windows: an api-ms-win-* forwarder, or in System32 ($2).
is_system_dll() {
	case "$1" in
	api-ms-win-* | ext-ms-win-* | API-MS-WIN-* | EXT-MS-WIN-*) return 0 ;;
	esac
	[ -f "$2/$1" ]
}
