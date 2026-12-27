#!/usr/bin/env bash
# Additional regular-file fixtures. No kernel mount is used.
set -euo pipefail
cd -- "$1"
test -f tree/pattern.bin && test -f tree/sub/readme.txt
mkdir extra
export LC_ALL=C.UTF-8
{
  printf 'dummy\n0 0\nd--755 0 0\npattern.bin ---644 0 0 tree/pattern.bin\n'
  printf 'sub d--755 0 0\nreadme.txt ---644 0 0 tree/sub/readme.txt\n'
  printf '中文文件测试.txt ---644 0 0 tree/sub/中文文件测试.txt\n$\n'
  printf 'link l--777 0 0 sub/readme.txt\nblock d--755 0 0\n'
  for i in {1..40}; do echo "item$i ---644 0 0 tree/sub/readme.txt"; done
  printf '$\nleaf d--755 0 0\n'
  for i in {1..190}; do echo "item$i ---644 0 0 tree/sub/readme.txt"; done
  printf '$\n$\n'
} > extra/proto
{
  printf 'dummy\n0 0\nd--755 0 0\n'
  for i in {1..900}; do printf 'item%0120d ---644 0 0 tree/sub/readme.txt\n' "$i"; done
  echo '$'
} > extra/proto_tree
for p in xfs5 xfs4 xfs-tree; do
  args=()
  proto=extra/proto
  if [[ $p == xfs4 ]]; then args=(-m crc=0 -i sparse=0 -n ftype=0); fi
  if [[ $p == xfs-tree ]]; then proto=extra/proto_tree; fi
  truncate -s 320M "extra/$p.img"
  mkfs.xfs -L VOLXFS "${args[@]}" -f -p "$proto" "extra/$p.img" >"extra/$p.log" 2>&1
  xfs_repair -n -m 128 "extra/$p.img" >"extra/$p.check.log" 2>&1
  ino=$(xfs_db -r -c 'sb 0' -c 'p rootino' "extra/$p.img" |awk '{print $3}')
  xfs_db -r -c "inode $ino" -c 'p core.format core.size core.nextents' "extra/$p.img"
done
for c in crc32c xxhash sha256 blake2; do
  p=btrfs-$c
  if [[ $c == crc32c ]]; then p=btrfs; fi
  truncate -s 128M "extra/$p.img"
  mkfs.btrfs -L VOLBTRFS -f --csum "$c" -r tree "extra/$p.img" >"extra/$p.log" 2>&1
  btrfs check --readonly "extra/$p.img" >"extra/$p.check.log" 2>&1
  mkdir "extra/$p.out"
  btrfs restore "extra/$p.img" "extra/$p.out"
  diff -r tree "extra/$p.out"
done
xorriso -outdev extra/hybrid.iso -hfsplus on -volid ISOIMAGE -map tree / -commit -end >extra/hybrid.log 2>&1
xorriso -indev extra/hybrid.iso -report_system_area plain >extra/hybrid.apm 2>&1
unit=$(awk '/APM block size/{print $NF}' extra/hybrid.apm)
read -r skip count < <(awk '/APM partition type/ {is_hfs=($NF=="Apple_HFS")} /APM start and size/ && is_hfs {print $(NF-1),$NF; exit}' extra/hybrid.apm)
dd if=extra/hybrid.iso of=extra/hybrid.img bs="$unit" skip="$skip" count="$count" status=none
7z x -oextra/hybrid-out extra/hybrid.img >extra/hybrid.extract
diff -r tree extra/hybrid-out/ISOIMAGE
echo "Extra XFS, Btrfs and HFS+ fixtures verified."
