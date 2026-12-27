#!/usr/bin/env bash
# Create and cross-check APFS and UDF regular files in a fresh subdirectory.
set -euo pipefail
cd -- "$1"
test -f tree/pattern.bin && test -f tree/sub/readme.txt
mkdir media
mkdir media/home
export LC_ALL=C.UTF-8
export HOME="$PWD/media/home"
truncate -s 128M media/empty.apfs
mkapfs -L EVIDENCE media/empty.apfs
apfsck media/empty.apfs
genisoimage -quiet -udf -V VOLUDF -o media/wide.udf tree
udfinfo media/wide.udf >media/wide.info
7z x -tUdf -omedia/udf-restored media/wide.udf >media/udf.extract
diff -r tree media/udf-restored
for b in 512 4096; do
  f=media/empty$b.udf
  truncate -s 32M "$f"
  mkudffs --blocksize="$b" --media-type=hd --udfrev=2.01 --label="UDF$b" "$f" >"media/empty$b.log"
  udfinfo "$f" >"media/empty$b.info"
done
# This user's-space implementation uses 8-bit names for this fixture.
# The separate ISO/UDF hybrid above verifies UTF-16BE names.
mkdir -p media/stage/sub
cp tree/pattern.bin media/stage/
cp tree/sub/readme.txt media/stage/sub/
cp tree/sub/中文文件测试.txt media/stage/sub/long.txt
cp media/empty512.udf media/inline.udf
printf 'ls\nquit\n' | udfclient -b 512 media/inline.udf >media/list.log 2>&1
rootname=$(awk '/^drwxrwxrwx/ {print $NF;exit}' media/list.log)
test -n "$rootname"
printf 'cd %s\nput media/stage/pattern.bin pattern.bin\nput media/stage/sub sub\nls\nquit\n' "$rootname" |
  udfclient -b 512 -W media/inline.udf >media/put.log 2>&1
7z x -tUdf -omedia/inline-out media/inline.udf >media/inline.extract
diff -r media/stage media/inline-out
echo 'Verified APFS and UDF fixtures.'
