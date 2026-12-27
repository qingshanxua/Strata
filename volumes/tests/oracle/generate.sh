#!/usr/bin/env bash
# Build test images only inside a brand-new directory; no block devices or mounts.
set -eu
export LC_ALL=C.UTF-8
scripts=$(cd "$(dirname "$0")" && pwd)
[ "$#" = 1 ] || { echo "usage: bash generate.sh NEW_FIXTURE_DIR"; exit 2; }
mkdir -- "$1"
cd -- "$1"
export TMPDIR="$PWD"
mkdir -p tree/sub images
printf 'Hello • Café 文件系统 2026\n' > tree/sub/readme.txt
printf 'Gone but still recoverable\n' > gone.txt
python3 - <<'PY'
from pathlib import Path
Path("tree/pattern.bin").write_bytes(bytes([(x*3+11)%251 for x in range(0x23456)]))
Path("tree/sub/中文文件测试.txt").write_bytes(b"Hello from long name")
PY
for f in 12 16 32; do
  case "$f" in 12) size=1440K;; 16) size=24M;; 32) size=96M;; esac
  i="images/fat$f.img"
  truncate -s "$size" "$i"
  mkfs.fat -F "$f" -n "FAT$f" "$i"
  mcopy -s -i "$i" tree/* ::/
  mcopy -i "$i" gone.txt "::/sub/Long Lost Filename.txt"
  mdel -i "$i" "::/sub/Long Lost Filename.txt"
done
for f in 2 3 4; do
  i="images/ext$f.img"
  truncate -s 32M "$i"
  mke2fs -t "ext$f" -b 4096 -d tree -L "EXT$f" -Fq "$i"
  debugfs -w -R 'write gone.txt /sub/gone.txt' "$i"
  debugfs -w -R 'rm /sub/gone.txt' "$i"
done
i=images/ext4inline.img
truncate -s 48M "$i"
mke2fs -t ext4 -O inline_data -b 4096 -d tree -L "INLINE" -Fq "$i"
i=images/exfat.img
truncate -s 64M "$i"
mkfs.exfat -L ExfatDemo "$i"
python3 "$scripts/exfat_fixture.py"
i=images/ntfs.img
truncate -s 64M "$i"
mkntfs -q -F -Q -L VolumeLab "$i"
ntfscp "$i" tree/sub/readme.txt /readme.txt
ntfscp "$i" tree/pattern.bin /pattern.bin
ntfscp "$i" tree/sub/中文文件测试.txt /中文文件测试.txt
ntfscp -N Extra "$i" gone.txt /pattern.bin
python3 "$scripts/ntfs_fixture.py"
genisoimage -q -J -r -V 'ISOLAB' -o images/joliet.iso tree
printf 'Test fixture directory: %s\n' "$PWD"
