"""Optional Windows x64 interoperability test using CreateVirtualDisk on new files only.

Supply the QEMU/Rust test folder already populated by tests/interop.rs.
No disk is attached or enumerated. SourcePath is always NULL.
"""
import ctypes as c
import hashlib
from pathlib import Path
import sys
import uuid

class Guid(c.Structure):
    _fields_=[('a',c.c_uint32),('b',c.c_uint16),('c',c.c_uint16),('d',c.c_uint8*8)]


class Storage(c.Structure):
    _fields_=[('device',c.c_uint32),('vendor',Guid)]


class CreateV2(c.Structure):
    _fields_=[
        ('version',c.c_uint32),('padding',c.c_uint32),
        ('unique',Guid),('size',c.c_uint64),
        ('block',c.c_uint32),('sector',c.c_uint32),('physical',c.c_uint32),
        ('parent',c.c_wchar_p),('source',c.c_wchar_p),('open_flags',c.c_uint32),
        ('parent_type',Storage),('src_type',Storage),('resiliency',Guid),
    ]


def make(destination: Path, device: int, sector: int, parent: Path | None):
    if c.sizeof(c.c_void_p)!=8 or CreateV2.parent.offset!=48:
        raise RuntimeError('Windows x64 required')
    if destination.exists():
        raise FileExistsError(destination)
    vendor=Guid.from_buffer_copy(uuid.UUID('ec984aec-a0f9-47e9-901f-71415a66345b').bytes_le)
    storage=Storage(device,vendor)
    params=CreateV2()
    params.version=2
    params.sector=sector
    params.physical=4096 if device==3 else 512
    flags=0
    if parent:
        params.parent=str(parent)
        params.parent_type=storage
    else:
        params.size=8 << 20
        flags=1  # full physical allocation, fixed-size test image
    handle=c.c_void_p()
    create=c.WinDLL('virtdisk').CreateVirtualDisk
    create.argtypes=[c.POINTER(Storage),c.c_wchar_p,c.c_uint32,c.c_void_p,c.c_uint32,c.c_uint32,
                     c.POINTER(CreateV2),c.c_void_p,c.POINTER(c.c_void_p)]
    create.restype=c.c_uint32
    rc=create(c.byref(storage),str(destination),0,None,flags,0,c.byref(params),None,c.byref(handle))
    if rc:
        raise RuntimeError(f'CreateVirtualDisk {destination.name}: 0x{rc:08x}')
    c.WinDLL('kernel32').CloseHandle(handle)
    print('Created',destination.name,destination.stat().st_size,flush=True)


def build(source: Path):
    root=source.resolve(strict=True)
    if not root.is_dir() or str(root).startswith('\\\\'):
        raise ValueError('Select a local generated test directory')
    output=root/'windows-test'
    output.mkdir(exist_ok=False)
    make(output/'fixed.vhdx',3,512,None)
    for name,source_name,device,sector in [
        ('vhd','rust.vpc',2,512),
        ('vhdx','rust.vhdx',3,512),
        ('4k.vhdx','native4k.vhdx',3,4096),
    ]:
        parent=output/f'base.{name}'
        child=output/f'child.{name}'
        raw=(root/source_name).read_bytes()
        if device==2 and not (raw.startswith(b'conectix') and raw[28:32]==b'STRT'
                               and raw[60:64]==b'\0\0\0\3'):
            raise ValueError('Expected generated dynamic VHD')
        if device==3 and not (raw.startswith(b'vhdxfile'+'Strata'.encode('utf-16-le'))
                               and raw[(3<<20)+65540:(3<<20)+65544]==bytes(4)):
            raise ValueError('Expected generated dynamic VHDX')
        before=hashlib.sha256(raw).digest()
        with parent.open('xb') as out:
            out.write(raw)
        make(child,device,sector,parent)
        if before != hashlib.sha256(parent.read_bytes()).digest():
            raise RuntimeError(f'Unexpected parent modification in {name}')


if __name__=='__main__':
    build(Path(sys.argv[1]))
