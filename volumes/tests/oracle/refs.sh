#!/usr/bin/env bash
# Requires the userspace tools of linux-refs v2.0.0-beta3, including
# the offline test utility refs-wstep. All writes target a new fixture
# directory. No mounts or kernel drivers are involved.
set -euo pipefail
for tool in mkfs.refs refs-wstep refs-info refs-ls refs-extract; do
  command -v "$tool" >/dev/null
done
cd -- "$1"
mkdir refs
cd refs
export LC_ALL=C.UTF-8
verify_tree(){
  refs-info --check --strict tree.img >check.log
  refs-ls -R tree.img >files.log
  refs-extract tree.img / expected >extract.log 2>&1
  tail -1 check.log
  tail -1 extract.log
}
generate(){
  local version=$1 cluster=$2 sector=$3
  local dir="v$version-$cluster-$sector"
  mkdir "$dir"
  (
    cd "$dir"
    mkfs.refs -V "$version" -c "$cluster" --sector-size "$sector" --size 1275068416 -L REFS-LAB seed.img
    printf 'mkdir\t/test\nmkdir\t/test/资料\ncreate\t/top.txt\t37\tAlpha\ncreate\t/test/first.bin\t16389\tBeta\ncreate\t/test/资料/长名称.bin\t153608\tGamma\ncreate\t/test/empty\t0\tZero\n' >ops.tsv
    refs-wstep --image seed.img --ops ops.tsv --out verify --save-image tree.img
    verify_tree
  )
}
generate 3.4 4096 4096
generate 3.7 4096 512
generate 3.14 4096 512
generate 3.14 65536 4096
mkdir advanced
cd advanced
{
  printf 'mkdir\t/many\ncreate\t/scattered.bin\t4096\tMix\n'
  for n in {1..72}; do
    printf 'mkdir\t/many/dir%02d\n' "$n"
    printf 'create\t/many/file%02d.bin\t%s\tF%s\n' "$n" "$((n*37+500))" "$n"
    if (( n <= 4 )); then printf 'append\t/scattered.bin\t4096\tMore%s\n' "$n"; fi
  done
} >ops.tsv
refs-wstep --image ../v3.7-4096-512/seed.img --ops ops.tsv --out verify --save-image tree.img
verify_tree
