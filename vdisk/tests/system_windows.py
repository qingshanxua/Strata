"""Independent Windows native conversion of the generated system.vhdx.
Only two local regular file copies in a new test subdirectory are used by
CreateVirtualDisk. The original files remain untouched. Never attaches disks.
"""
import ctypes as c
import hashlib
from pathlib import Path
import shutil
import sys
import uuid

sys.dont_write_bytecode=True
from make_windows import CreateV2, Guid, Storage
from verify_windows import get_size
from system_fixture import digest, TOTAL


def verify(root):
    root=root.resolve(strict=True)
    if not root.is_dir() or str(root).startswith('\\\\'):
        raise ValueError('Select a generated local test directory only')
    image=root/'system.vhdx'
    raw=root/'system.raw'
    if image.is_symlink() or not image.is_file() or raw.stat().st_size!=TOTAL:
        raise ValueError('Expected local 512 MiB test fixture')
    with image.open('rb') as f:
        h=f.read(4<<20)
    start=(3<<20)+65536
    if (not h.startswith(b'vhdxfile'+'Strata'.encode('utf-16-le')) or
            h[start+4:start+8]!=bytes(4) or int.from_bytes(h[start+8:start+16],'little')!=TOTAL):
        raise ValueError('Unexpected test VHDX header')
    dest=root/'native-output'
    dest.mkdir(exist_ok=False)
    src=dest/'source.vhdx'
    target=dest/'native.vhd'
    with image.open('rb') as inp,src.open('xb') as out:
        shutil.copyfileobj(inp,out,1<<20)
    before=digest(src)
    size,block,sector=get_size(src,3)
    if (size,block,sector)!=(TOTAL,2<<20,512):
        raise ValueError('Unexpected Windows VHDX geometry')
    vendor=Guid.from_buffer_copy(uuid.UUID('ec984aec-a0f9-47e9-901f-71415a66345b').bytes_le)
    storage=Storage(2,vendor)
    params=CreateV2()
    params.version=2
    params.source=str(src)
    params.src_type=Storage(3,vendor)
    params.sector=512
    params.physical=512
    handle=c.c_void_p()
    create=c.WinDLL('virtdisk').CreateVirtualDisk
    create.argtypes=[c.POINTER(Storage),c.c_wchar_p,c.c_uint32,c.c_void_p,c.c_uint32,c.c_uint32,
                     c.POINTER(CreateV2),c.c_void_p,c.POINTER(c.c_void_p)]
    create.restype=c.c_uint32
    rc=create(c.byref(storage),str(target),0,None,1,0,c.byref(params),None,c.byref(handle))
    if rc:
        raise RuntimeError(f'CreateVirtualDisk native fixed VHD status 0x{rc:08x}')
    c.WinDLL('kernel32').CloseHandle(handle)
    if before!=digest(src) or before!=digest(image):
        raise RuntimeError('VHDX file hash differs')
    if target.stat().st_size!=TOTAL+512 or get_size(target,2)!=(TOTAL,0,512):
        raise ValueError('Unexpected native fixed VHD size')
    recovered=hashlib.sha256()
    with target.open('rb') as f:
        for _ in range(TOTAL>>20):
            recovered.update(f.read(1<<20))
        if f.read(8)!=b'conectix':
            raise ValueError('Native output is missing a VHD footer')
    if recovered.hexdigest()!=digest(raw):
        raise ValueError('Native Windows conversion changed guest bytes')
    print('Windows OpenVirtualDisk and CreateVirtualDisk OK, source unchanged')
    print('Guest SHA256',recovered.hexdigest())


if __name__=='__main__':
    verify(Path(sys.argv[1]))
