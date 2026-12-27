"""Open only the generated VHD/VHDX fixtures with Windows' metadata API. Never attach media."""
import ctypes as c
import hashlib
from pathlib import Path
import struct
import sys
import uuid


def get_size(path, kind):
    storage = c.create_string_buffer(struct.pack('<I', kind) + uuid.UUID(
        "ec984aec-a0f9-47e9-901f-71415a66345b").bytes_le)
    access_get_info = 0x80000
    no_parents = 1
    params = c.create_string_buffer(struct.pack('<II', 1, 1) + bytes(32))
    h = c.c_void_p()
    v = c.WinDLL('virtdisk')
    rc = v.OpenVirtualDisk(storage, c.c_wchar_p(str(path.resolve())), access_get_info,
                           no_parents, params, c.byref(h))
    if rc:
        raise RuntimeError(f'OpenVirtualDisk {path.name}, status 0x{rc & 0xffffffff:08x}')
    try:
        info = c.create_string_buffer(256)
        info[0] = 1  # GET_VIRTUAL_DISK_INFO_SIZE
        cap = c.c_uint32(256)
        rc = v.GetVirtualDiskInformation(h, c.byref(cap), info, None)
        if rc:
            raise RuntimeError(f'GetVirtualDiskInformation {path.name}, status 0x{rc & 0xffffffff:08x}')
        virtual, physical, block, sector = struct.unpack_from('<QQII', info, 8)
        return virtual, block, sector
    finally:
        c.WinDLL('kernel32').CloseHandle(h)


if __name__ == '__main__':
    root = Path(sys.argv[1])
    n = (root / 'fixture.raw').stat().st_size
    for suffix, kind in [('vpc', 2), ('fixed.vpc', 2), ('vhdx', 3)]:
        for name in ['rust', 'blank', 'compact', 'expanded']:
            p = root / f'{name}.{suffix}'
            want = n + (3*1024*1024+512 if name=='expanded' else 0)
            before = hashlib.sha256(p.read_bytes()).digest()
            size, block, sector = get_size(p, kind)
            if size != want or sector != 512 or before != hashlib.sha256(p.read_bytes()).digest():
                raise AssertionError(f'Windows size, sector or file hash mismatch for {p.name}')
            print(f'{p.name}: virtual={size}, block={block}, sector={sector}; file unchanged')
    p = root / 'native4k.vhdx'
    before = hashlib.sha256(p.read_bytes()).digest()
    size, block, sector = get_size(p, 3)
    if size != n // 4096 * 4096 or sector != 4096 or before != hashlib.sha256(p.read_bytes()).digest():
        raise AssertionError('Windows 4Kn image size or hash mismatch')
    print(f'{p.name}: virtual={size}, block={block}, sector={sector}; file unchanged')
