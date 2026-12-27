#!/usr/bin/env bash
# Strata 0.4.0 独立第三方工具全量交叉验证脚本（WSL 执行）
# 用法：bash verify_v040.sh <verify_v040 输出镜像目录>
set -euo pipefail

OUT="${1:-./v040-check}"
TOOLS="${STRATA_FS_TOOLS:-}"
TSK="${STRATA_TSK_DIR:-}"

[ -n "$TOOLS" ] && export PATH="$TOOLS/sbin:$TOOLS/usr/sbin:$TOOLS/bin:$TOOLS/usr/bin:$PATH"
[ -n "$TSK" ] && export PATH="$TSK/usr/bin:$TSK/bin:$PATH"
[ -n "$TOOLS" ] && export LD_LIBRARY_PATH="$TOOLS/lib/x86_64-linux-gnu:$TOOLS/usr/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"
[ -n "$TSK" ] && export LD_LIBRARY_PATH="$TSK/usr/lib/x86_64-linux-gnu:${LD_LIBRARY_PATH:-}"

echo "=== [1/4] HFS+ / HFSX 格式化交叉验证 (fsck.hfsplus -n + blkid + sgdisk) ==="
for img in hfsplus_32m.img hfsx_32m.img; do
  echo "--> fsck.hfsplus -n $img"
  fsck.hfsplus -n "$OUT/$img"
  blkid "$OUT/$img"
done
for img in gpt_hfsplus.img gpt_hfsx.img; do
  sgdisk -v "$OUT/$img"
done

echo "=== [2/4] XFS v5 格式化交叉验证 (xfs_repair -n + xfs_db + blkid) ==="
for img in xfs_32m.img xfs_64m.img xfs_320m.img xfs_4kn_64m.img; do
  echo "--> xfs_repair -n $img"
  xfs_repair -n "$OUT/$img"
  xfs_db -r "$OUT/$img" -c "sb 0" -c "p magicnum blocksize sectsize dblocks agcount logblocks fname crc" -c "inode 96" -c "p core.mode core.version v3.crc"
  blkid "$OUT/$img"
done

echo "=== [3/4] ext2/3/4 离线文件写入交叉验证 (e2fsck -f -n + debugfs SHA-256 + fls) ==="
read -r EXP_README EXP_LARGE EXP_MULTI EXP_256K EXP_TAIL EXP_AFTER < <(python3 - << 'PY'
import hashlib
print(
    hashlib.sha256(b"Strata 0.4.0 ext write verification payload\n").hexdigest(),
    hashlib.sha256(bytes(((i * 73 + 11) & 0xFF) for i in range(150 * 1024 + 19))).hexdigest(),
    hashlib.sha256(bytes(((i * 19 + 5) & 0xFF) for i in range(72 * 1024))).hexdigest(),
    hashlib.sha256(bytes(((i * 37 + 3) & 0xFF) for i in range(256 * 1024 + 13))).hexdigest(),
    hashlib.sha256(bytes(((i * 53 + 17) & 0xFF) for i in range(8 * 1024 * 1024 + 511))).hexdigest(),
    hashlib.sha256(b"Written after ext4 offline grow to 200 MiB!\n").hexdigest(),
)
PY
)

check_ext_hash() {
  local img="$1" path="$2" exp="$3"
  local tmp="/tmp/strata_v040_verify.bin"
  rm -f "$tmp"
  debugfs -R "dump $path $tmp" "$img" 2>/dev/null
  local got
  got=$(sha256sum "$tmp" | awk '{print $1}')
  rm -f "$tmp"
  if [ "$got" != "$exp" ]; then
    echo "FAIL: SHA-256 mismatch on $img:$path (got=$got exp=$exp)"
    exit 1
  fi
  echo "  SHA-256 MATCH: $path ($got)"
}

for fs in ext2 ext3 ext4; do
  img="$OUT/${fs}_write.img"
  echo "--> e2fsck -f -n ${fs}_write.img"
  e2fsck -f -n "$img"
  check_ext_hash "$img" "/alpha/readme.txt" "$EXP_README"
  check_ext_hash "$img" "/beta/moved_sub/large.bin" "$EXP_LARGE"
  check_ext_hash "$img" "/multi.bin" "$EXP_MULTI"
  fls "$img" >/dev/null
done

echo "=== [4/4] ext2/3/4 无损扩容与收缩交叉验证 (e2fsck -f -n + debugfs SHA-256) ==="
for img in ext4_grow_200m.img ext4_shrink_reloc_32m.img ext4_drop_group_64m.img ext2_grow_160m.img ext2_shrink_64m.img ext3_grow_160m.img ext3_shrink_64m.img; do
  echo "--> e2fsck -f -n $img"
  e2fsck -f -n "$OUT/$img"
done
check_ext_hash "$OUT/ext4_grow_200m.img" "/keep/before_grow.bin" "$EXP_256K"
check_ext_hash "$OUT/ext4_grow_200m.img" "/keep/after_grow.txt" "$EXP_AFTER"
check_ext_hash "$OUT/ext4_shrink_reloc_32m.img" "/tail_payload.bin" "$EXP_TAIL"
check_ext_hash "$OUT/ext4_drop_group_64m.img" "/keep_dropg.bin" "$EXP_256K"
check_ext_hash "$OUT/ext2_grow_160m.img" "/keep.bin" "$EXP_256K"
check_ext_hash "$OUT/ext2_shrink_64m.img" "/keep.bin" "$EXP_256K"
check_ext_hash "$OUT/ext3_grow_160m.img" "/keep.bin" "$EXP_256K"
check_ext_hash "$OUT/ext3_shrink_64m.img" "/keep.bin" "$EXP_256K"

echo "ALL STRATA 0.4.0 CROSS-VERIFICATION CHECKS PASSED!"
