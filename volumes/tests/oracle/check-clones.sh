#!/usr/bin/env bash
# Independent checks of the new, ordinary image files written by oracle.rs.
set -euo pipefail
export LC_ALL=C.UTF-8
[ "$#" = 2 ] || { echo "usage: bash check-clones.sh FIXTURE_DIR CLONE_DIR"; exit 2; }
for i in "$2"/fat*.img; do fsck.fat -n "$i"; done
for i in "$2"/exfat*.img; do fsck.exfat -n "$i"; done
for i in "$2"/ext*.img; do e2fsck -fn "$i"; done
for i in "$2"/ntfs*.img; do
  ntfsfix -n "$i"
  ntfscat "$i" /pattern.bin | cmp - "$1/tree/pattern.bin"
done
isoinfo -i "$2/joliet.iso" -J -x /pattern.bin | cmp - "$1/tree/pattern.bin"
echo "All clone checks passed."
