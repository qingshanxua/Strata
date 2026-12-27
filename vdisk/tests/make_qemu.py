"""Build independent fixtures in a new directory using QEMU 8+."""
from pathlib import Path
import random
import subprocess
import sys

base = Path(sys.argv[1])
base.mkdir(exist_ok=False)
rand = random.Random(43)
with (base / 'fixture.raw').open('xb') as f:
    f.truncate(23*1024*1024+17*512)
    for offset, size in [(0, 341423), (3*1024*1024-900, 260611),
                         (14*1024*1024+512, 1025), (23*1024*1024-511, 17*512+511)]:
        f.seek(offset)
        f.write(rand.randbytes(size))

for fmt, dest, opts in [
        ('vpc', 'orig.vpc', ['-o', 'force_size=on']),
        ('vpc', 'orig-fixed.vpc', ['-o', 'subformat=fixed,force_size=on']),
        ('vhdx', 'orig.vhdx', ['-o', 'block_size=2097152']),
        ('vdi', 'orig.vdi', []),
        ('vmdk', 'orig.vmdk', []),
        ('vmdk', 'orig-compressed.vmdk', ['-o', 'subformat=streamOptimized']),
        ('vmdk', 'orig-split.vmdk', ['-o', 'subformat=twoGbMaxExtentSparse']),
        ('qcow2', 'orig.qcow2', []),
        ('qcow2', 'orig-compressed.qcow2', ['-c']),
        ('qcow2', 'orig-extended.qcow2', ['-o', 'extended_l2=on']),
        ('qcow2', 'orig-old.qcow2', ['-o', 'compat=0.10']),
        ('parallels', 'orig.parallels', []),
]:
    subprocess.run(['qemu-img', 'convert', '-f', 'raw', '-O', fmt, *opts, 'fixture.raw', dest],
                   cwd=base, check=True)

for fmt, parent_fmt, parent, dest, opts in [
        ('qcow2','raw','fixture.raw','delta.qcow2',[]),
        ('qcow2','qcow2','orig.qcow2','delta-extended.qcow2',['-o','extended_l2=on']),
        ('vmdk','vmdk','orig.vmdk','delta.vmdk',[]),
]:
    subprocess.run(['qemu-img','create','-f',fmt,'-F',parent_fmt,'-b',parent,*opts,dest],
                   cwd=base,check=True)
    subprocess.run(['qemu-io','-f',fmt,'-c','write -P 0x5a 1536 4096',
                    '-c','write -z 65536 65536',dest],cwd=base,check=True)
