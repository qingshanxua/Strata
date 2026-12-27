#!/usr/bin/env bash
# Extra Linux filesystem layouts and 4 KiB logical-sector media.
set -eu
export LC_ALL=C.UTF-8
[ "$#" = 1 ] || { echo "usage: bash edges.sh FIXTURE_DIR"; exit 2; }
cd -- "$1"
mkdir -- edge
cp -r tree edge/data
cd edge
export TMPDIR="$PWD"
ln -s readme.txt data/sub/link.txt
ln data/pattern.bin data/pattern2.bin
python3 - <<'PY'
from pathlib import Path
Path("data/mid.txt").write_bytes(b"A"*104)
with Path("data/sparse.bin").open("xb") as f:
    f.truncate(12<<20)
    f.seek(13)
    f.write(b"abc")
    f.seek(9000001)
    f.write(b"xyz")
PY
for spec in 'ext2 1024 ^metadata_csum' 'ext3 1024 ^metadata_csum' \
    'ext4 1024 metadata_csum' 'ext4 4096 metadata_csum_seed' 'ext4 4096 inline_data' \
    'ext4 1024 meta_bg,^resize_inode' 'ext4 4096 64bit,sparse_super2' 'ext4 4096 bigalloc'; do
  set -- $spec
  i="$1-$2-$3.img"
  truncate -s 144M "$i"
  mke2fs -Fq -t "$1" -O "$3" -b "$2" -d data "$i"
done
truncate -s 96M ntfs4k.img
mkntfs -q -F -Q -s 4096 -c 4096 -L Test4096 ntfs4k.img
ntfscp ntfs4k.img data/pattern.bin /pattern.bin
truncate -s 320M fat4k.img
mkfs.fat -F 32 -S 4096 -s 1 -n 'LARGE' fat4k.img
mcopy -i fat4k.img data/pattern.bin ::/
