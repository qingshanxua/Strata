#!/usr/bin/env bash
# Verify the independently decoded files from tests/apfs.rs.
set -euo pipefail
cd -- "$1/media"
test -f known128.apfs
test ! -e apfs-checked
apfsck known128.apfs
7z x -oapfs-checked known128.apfs >known128.extract
python3 - <<'PY'
from pathlib import Path
p = Path('apfs-checked')
assert (p/'子目录/中文样本.bin').read_bytes() == bytes((71*x+13) & 255 for x in range(1_070_943))
assert (p/'test.txt').read_bytes() == (p/'copy.txt').read_bytes() == b'Hello from APFS\n'
assert str((p/'symbolic').readlink()) == 'test.txt'
print('All four files or link targets match.')
PY
