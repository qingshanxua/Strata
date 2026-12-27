#!/usr/bin/env bash
# Generate isolated regular files or compare the recovered volumes to originals.
set -euo pipefail
dir=$2
case $1 in
  prepare)
    mkdir -- "$dir"
    cd -- "$dir"
    for fs in FAT32 exFAT NTFS; do truncate -s 64M "$fs.img"; done
    mkfs.fat -F 32 -n LINUXFAT FAT32.img
    mkfs.exfat -L LINUXEXFAT exFAT.img
    mkntfs -F -Q -L LINUXNTFS -s 512 -c 4096 NTFS.img
    ;;
  verify)
    cd -- "$dir"
    for fs in FAT32 exFAT NTFS; do
      for side in main backup; do
        img="restored/$fs-$side.img"
        [[ -f "$img" && ! -L "$img" ]]
        echo "Repaired $img"
        cmp "$fs.img" "$img"
        case $fs in
          FAT32) fsck.fat -n "$img" ;;
          exFAT) fsck.exfat -n "$img" ;;
          NTFS) ntfsfix -n "$img" ;;
        esac
      done
    done
    ;;
  *) exit 2 ;;
esac
