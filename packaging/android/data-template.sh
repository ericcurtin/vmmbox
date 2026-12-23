#!/usr/bin/env bash
# Regenerate src/android/data-template.qcow2.z: an empty 8 GiB ext4 /data (Android
# will not format a blank disk; macOS/Windows lack mkfs.ext4). Needs mkfs.ext4, qemu-img.
set -euo pipefail
out="${1:-src/android/data-template.qcow2.z}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
truncate -s 8G "$tmp/data.raw"
SOURCE_DATE_EPOCH=1700000000 E2FSPROGS_FAKE_TIME=1700000000 mkfs.ext4 -q -F -b 4096 -L userdata \
	-U 5a7d2c1e-0b6f-4e43-9c1a-6f3b1d0a77aa \
	-E lazy_itable_init=1,lazy_journal_init=1,nodiscard,hash_seed=5a7d2c1e-0b6f-4e43-9c1a-6f3b1d0a77ab \
	-O ^resize_inode,uninit_bg "$tmp/data.raw"
qemu-img convert -f raw -O qcow2 -o cluster_size=65536 "$tmp/data.raw" "$tmp/data.qcow2"
python3 -c "import sys,zlib; sys.stdout.buffer.write(zlib.compress(open(sys.argv[1],'rb').read(), 9))" "$tmp/data.qcow2" >"$out"
ls -l "$out"
