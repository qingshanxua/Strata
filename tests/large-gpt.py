"""Exercise 3 TiB sparse GPT files. Never use disks or mount images.
Windows: python tests/large-gpt.py make NEW_DIRECTORY path/to/strata-cli.exe [none exFAT NTFS]
Linux with DrvFS: python3 tests/large-gpt.py check DIRECTORY
Use a local NTFS scratch volume that supports sparse files. Tools that copy the
files without sparse support could expand them to their full logical size.
"""
import hashlib, json, os, stat, struct, subprocess, sys, zlib
from pathlib import Path

MIB=1<<20
LEN=3<<40
def run(*args,code=0):
    result=subprocess.run(list(map(str,args)),stdin=subprocess.DEVNULL,capture_output=True,
        timeout=360,env=dict(os.environ,LC_ALL="C"),
        creationflags=subprocess.CREATE_NO_WINDOW if os.name=='nt' else 0)
    if result.returncode!=code:
        raise RuntimeError((str(args[0]),result.returncode,result.stdout[-700:],result.stderr[-700:]))
    return result.stdout.decode('utf8','replace')

def ranges(src):
    import ctypes as C,msvcrt
    from ctypes import wintypes as W
    op=C.WinDLL('kernel32',use_last_error=True).DeviceIoControl
    op.argtypes=[W.HANDLE,W.DWORD,C.c_void_p,W.DWORD,C.c_void_p,W.DWORD,C.POINTER(W.DWORD),C.c_void_p]
    op.restype=W.BOOL
    extent=struct.pack("<qq",0,os.fstat(src.fileno()).st_size)
    buf=C.create_string_buffer(1<<18)
    n=W.DWORD()
    if not op(msvcrt.get_osfhandle(src.fileno()),0x000940cf,extent,len(extent),buf,len(buf),C.byref(n),None):
        raise C.WinError(C.get_last_error())
    assert n.value>0 and n.value%16==0
    parts=list(struct.iter_unpack('<qq',buf.raw[:n.value]))
    assert 0<sum(size for _,size in parts)<(640<<20),parts[:4]
    return parts

def set_empty_length(out,length):
    # Some CRT truncate implementations extend the file by writing zeros.
    # Only extend an empty, confirmed sparse scratch file via Windows.
    import ctypes as C,msvcrt
    from ctypes import wintypes as W
    info=os.fstat(out.fileno())
    assert info.st_size==0 and info.st_file_attributes & stat.FILE_ATTRIBUTE_SPARSE_FILE
    lib=C.WinDLL('kernel32',use_last_error=True)
    move=lib.SetFilePointerEx
    move.argtypes=[W.HANDLE,C.c_longlong,C.POINTER(C.c_longlong),W.DWORD]
    move.restype=W.BOOL
    end=lib.SetEndOfFile
    end.argtypes=[W.HANDLE]
    end.restype=W.BOOL
    h=msvcrt.get_osfhandle(out.fileno())
    if not move(h,length,None,0) or not end(h) or not move(h,0,None,0):
        raise C.WinError(C.get_last_error())
    assert os.fstat(out.fileno()).st_size==length

def slice_sparse(disk,dst,offset,length):
    """Copy allocated intersections only. Bounds and all output names are fixed."""
    import ctypes as C,msvcrt
    from ctypes import wintypes as W
    op=C.WinDLL('kernel32',use_last_error=True).DeviceIoControl
    op.argtypes=[W.HANDLE,W.DWORD,C.c_void_p,W.DWORD,C.c_void_p,W.DWORD,C.POINTER(W.DWORD),C.c_void_p]
    op.restype=W.BOOL
    n=W.DWORD()
    assert offset>=0 and length>0 and offset+length<=disk.stat().st_size
    with disk.open("rb") as src,dst.open("xb+",buffering=0) as out:
        parts=ranges(src)
        if not op(msvcrt.get_osfhandle(out.fileno()),0x000900c4,None,0,None,0,C.byref(n),None):
            raise C.WinError(C.get_last_error())
        assert dst.stat().st_file_attributes & stat.FILE_ATTRIBUTE_SPARSE_FILE
        set_empty_length(out,length)
        for base,count in parts:
            a=max(base,offset)
            b=min(base+count,offset+length)
            if b<=a: continue
            out.seek(a-offset)
            src.seek(a)
            while a<b:
                data=src.read(min(b-a,2*MIB))
                assert data
                assert out.write(data)==len(data)
                a+=len(data)
    assert dst.stat().st_size==length

def header(src,lba):
    src.seek(lba*512)
    h=bytearray(src.read(512))
    assert h[:8]==b'EFI PART'
    revision,length,crc=struct.unpack_from('<III',h,8)
    assert revision==65536 and 92<=length<=512
    h[16:20]=bytes(4)
    assert zlib.crc32(h[:length])==crc
    here,other,lower,upper=struct.unpack_from('<QQQQ',h,24)
    assert here==lba and other==(LEN//512-1 if lba==1 else 1)
    location,n,size,entries_crc=struct.unpack_from('<QIII',h,72)
    assert (n,size)==(128,128)
    src.seek(location*512)
    raw=src.read(n*size)
    assert len(raw)==n*size and zlib.crc32(raw)==entries_crc
    assert any(raw[:16]) and not any(raw[size:])
    start,last=struct.unpack_from('<QQ',raw,32)
    assert lower<=start==2048 and last==upper==LEN//512-34 and last-start+1>0xffffffff
    return (start,last,hashlib.sha256(raw).hexdigest(),h[56:72].hex())

def checks(p):
    assert p.stat().st_size==LEN
    with p.open("rb") as f:
        f.seek(446)
        mbr=f.read(66)
        assert mbr[4]==0xee and mbr[-2:]==b"\x55\xaa"
        assert struct.unpack_from("<II",mbr,8)==(1,0xffffffff)
        first=header(f,1)
        second=header(f,LEN//512-1)
        assert first==second
        f.seek(2<<40)
        assert f.read(4096)==bytes(4096)
    return first

def create(d,cli,filesystems):
    assert os.name=="nt"
    d.mkdir()
    assert 1<=len(filesystems)<=3 and len(set(filesystems))==len(filesystems)
    assert all(x in ('none','exFAT','NTFS') for x in filesystems)
    calls=[]
    def invoke(*args,code=0):
        calls.append(args[0])
        out=run(cli,*args,code=code)
        if not code: return json.loads(out)
    probe=d/'initial.img'
    invoke('create',probe,32,'GPT',1,'none','--sparse')
    assert probe.stat().st_file_attributes & stat.FILE_ATTRIBUTE_SPARSE_FILE
    with probe.open('rb') as f:assert sum(n for _,n in ranges(f))<2*MIB
    prior=hashlib.sha256(probe.read_bytes()).digest()
    invoke('create',probe,64,'GPT',1,'none','--sparse',code=2)
    assert prior==hashlib.sha256(probe.read_bytes()).digest()
    invoke('create',d/'reject.img',32,'GPT',1,'ext4','--sparse',code=2)
    assert not (d/'reject.img').exists()
    summary={}
    for kind in filesystems:
        disk=d/(kind+".img")
        desc=invoke('create',disk,LEN//MIB,'GPT',1,kind,'--sparse')
        assert disk.stat().st_file_attributes & stat.FILE_ATTRIBUTE_SPARSE_FILE
        assert desc["table"]=="GPT" and desc['bytes']==LEN and not desc['warnings']
        assert len(desc["partitions"])==1
        assert invoke('inspect',disk)==desc
        part=desc["partitions"][0]
        start,last,entries,identity=checks(disk)
        nbytes=(last-start+1)*512
        assert part['bytes']==nbytes
        with disk.open("rb") as f:
            allocation=sum(length for _,length in ranges(f))
        if kind!="none":
            assert part['fs'].lower()==kind.lower()
            boot=invoke('boot-check',disk,1)
            assert boot["primary_valid"] and boot["backup_valid"] and boot["identical"],boot
            catalogue=invoke('list',disk,1)
            assert not [r for r in catalogue['entries'] if not r['directory'] and not r['path'].lstrip('/').startswith('$')]
            slice_sparse(disk,d/(kind+'-vol.img'),start*512,nbytes)
        summary[kind]=dict(start=start,last=last,part_bytes=nbytes,disk_bytes=LEN,
                           entries_sha256=entries,disk_guid=identity,allocated_ranges_bytes=allocation)
        print(kind,allocation,flush=True)
    with cli.open('rb') as f:hashval=hashlib.file_digest(f,"sha256").hexdigest()
    obj=dict(cli_sha256=hashval,calls=len(calls),cases=summary)
    (d/'large.json').write_text(json.dumps(obj),'utf8')
    return obj

def check(d):
    obj=json.loads((d/'large.json').read_text('utf8'))
    for kind,row in obj["cases"].items():
        assert kind in ("none","exFAT","NTFS")
        disk=d/(kind+'.img')
        result=run('sgdisk','-v',disk)
        assert "No problems found" in result,result
        start,last,entries,identity=checks(disk)
        assert (start,last,entries,identity)==(row['start'],row['last'],row['entries_sha256'],row['disk_guid'])
        row['sgdisk']=True
        vol=d/(kind+'-vol.img')
        if kind=='exFAT':
            assert vol.stat().st_size==row["part_bytes"]
            run("fsck.exfat","-n",vol)
            row["fsck.exfat"]=True
        elif kind=='NTFS':
            assert vol.stat().st_size==row["part_bytes"]
            run("ntfsfix","-n",vol)
            row["ntfsfix"]=True
    (d/'verified.json').write_text(json.dumps(obj),'utf8')
    return obj

if __name__=="__main__":
    if not __debug__:raise RuntimeError("Run without -O")
    d=Path(sys.argv[2]).resolve()
    if sys.argv[1]=='make':
        out=create(d,Path(sys.argv[3]).resolve(strict=True),sys.argv[4:] or ["none","exFAT","NTFS"])
    elif sys.argv[1]=='check':
        out=check(d)
    else:raise ValueError(sys.argv[1])
    print(json.dumps(out))
