#!/usr/bin/env bash
set -euo pipefail
[ "$#" = 1 ] || { echo "usage: bash check-edges.sh EDGE_CLONE_DIR"; exit 2; }
for image in "$1"/ext*.img; do e2fsck -fn "$image"; done
fsck.fat -n "$1/fat4k.img"
ntfsfix -n "$1/ntfs4k.img"
echo "All edge checks passed."
