#!/usr/bin/env bash
# Create independent reference files or check the output of examples/resize.rs.
# Usage: bash examples/verify_resize.sh prepare NEW_DIR
#        ... run the Rust example twice, once for each file ...
#        bash examples/verify_resize.sh verify NEW_DIR
set -euo pipefail

workdir=$2
case $1 in
  prepare)
    mkdir -- "$workdir"
    cd -- "$workdir"
    printf 'NTFS relocation test\n' > payload.txt
    truncate -s 64M ntfs-linux.img
    mkntfs -F -Q -L LINUXNTFS -s 512 -c 4096 ntfs-linux.img
    ntfscp ntfs-linux.img payload.txt /hello.txt
    truncate -s 64M exfat-linux.img
    mkfs.exfat -L LINUXEXFAT exfat-linux.img
    ;;
  verify)
    cd -- "$workdir"
    count=0
    for volume in nt/NTFS-*.img ; do
      test -f "$volume"
      ntfsfix -n "$volume"
      ntfsresize --info --no-action "$volume"
      ntfscat "$volume" /hello.txt | cmp - payload.txt
      ((++count))
    done
    test "$count" = 4
    count=0
    for volume in ex/exFAT-*.img ; do
      test -f "$volume"
      fsck.exfat -n "$volume"
      ((++count))
    done
    test "$count" = 4
    ;;
  *)
    printf 'Expected prepare or verify, followed by a directory\n' >&2
    exit 2
    ;;
esac
