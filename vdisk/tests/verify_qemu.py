"""Independent verification under Linux/WSL. Supply the path to the generated fixtures."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def invoke(*args):
    return subprocess.check_output(args, text=True)


def digest(p):
    with p.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def verify(base):
    fixture = base / 'fixture.raw'
    n = fixture.stat().st_size
    extra = 3*1024*1024+512
    expected = {'rust': digest(fixture), 'blank': hashlib.sha256(bytes(n)).hexdigest(),
                'compact': digest(fixture),
                'expanded': hashlib.sha256(fixture.read_bytes()+bytes(extra)).hexdigest()}
    print(invoke('qemu-img', '--version').splitlines()[0])
    print(f'Exact virtual length {n} bytes')
    with tempfile.TemporaryDirectory(dir=base) as tmp:
        compressed = base / 'deflate.qcow2'
        raw = Path(tmp) / 'deflated.raw'
        reference = base / 'compressible.raw'
        invoke('qemu-img', 'check', '-f', 'qcow2', compressed)
        invoke('qemu-img', 'convert', '-f', 'qcow2', '-O', 'raw', compressed, raw)
        if raw.stat().st_size != reference.stat().st_size or digest(raw) != digest(reference):
            raise AssertionError('Compressed QCOW2 mismatch')
        print(f'DEFLATE QCOW2: {reference.stat().st_size} -> {compressed.stat().st_size} bytes, '
              f'check OK, SHA256 {digest(raw)}')
        for suffix in ('fixed.vpc', 'vpc', 'vhdx', 'vdi', 'vmdk', 'qcow2', 'parallels', 'raw'):
            fmt = suffix.split('.')[-1]
            for stem in expected:
                size = n + (extra if stem == 'expanded' else 0)
                name = f'{stem}.{suffix}'
                p = base / name
                raw = Path(tmp) / f'{name}.raw'
                header = json.loads(invoke('qemu-img', 'info', '--output=json', '-f', fmt, p))
                if header['virtual-size'] != size:
                    raise AssertionError(f'{name} size {header["virtual-size"]} != {size}')
                check = subprocess.run(['qemu-img', 'check', '-f', fmt, p], capture_output=True)
                if check.returncode not in (0, 63):  # 63 = check unsupported by format driver
                    raise RuntimeError(f'{name} check failed: {check.stdout!r}, {check.stderr!r}')
                checked = 'OK' if check.returncode == 0 else 'n/a'
                invoke('qemu-img', 'convert', '-f', fmt, '-O', 'raw', p, raw)
                val = digest(raw)
                if raw.stat().st_size != size or val != expected[stem]:
                    raise AssertionError(f'{name} mismatch: {val} != {expected[stem]}')
                print(f'{name}: exact bytes OK, check {checked}, SHA256 {val}', flush=True)


if __name__ == '__main__':
    verify(Path(sys.argv[1]))
