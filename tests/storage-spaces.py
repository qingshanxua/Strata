"""Synthetic, offline-only Windows Storage Spaces acceptance suite.
Use python tests/storage-spaces.py path/to/strata-cli.exe practice.sdi
Independently writes sparse members and a pair of GPT headers. Only newly
created files in a private temporary folder are written. No mounts or devices.
These are layout tests, not captures from Windows or evidence of OS support.
"""
from pathlib import Path
import argparse, hashlib, os, struct, uuid, zlib, json, subprocess, tempfile

UNIT=1<<28
MiB=1<<20
pool=uuid.UUID("5faea057-ea0c-4371-9bc5-59c96b35b5bc")
drives=[uuid.UUID("2e059030-ba6b-4df6-9ebf-ddabe43b60d1"),uuid.UUID("a430b8c8-71ad-41d3-9e6d-c5bf42999615")]
space=uuid.UUID("15151515-3f21-4a38-a56d-63c06c5d832d")
def field(v):
    n=(v.bit_length()+7)//8
    return bytes([n])+v.to_bytes(n,'big')
def text(v):
    b=v.encode('utf-16be')
    return struct.pack('>H',len(b)//2)+b

def records(version,disk,name="档案副本",mirrors=2,damage=None):
    slabs=4 if version=='2019' else 1
    factor=1 if version in ("8.1","2012","2016") else 16
    amount=slabs*factor
    if damage=="gap":amount*=2
    group=pool if damage!="other" else uuid.UUID(int=4)
    bank=[(1,field(1)+field(0)+group.bytes_le)]
    for i,d in enumerate(drives):
        bank.append((2,field(3+i)+field(1)+d.bytes_le+text(f"工位 {i} 测试磁盘")+bytes(6)+field(50)))
    bank.append((3,field(7)+field(5)+space.bytes_le+text(name)+text("只读 · 结构测试与恢复验证")+bytes(3)+field(amount)))
    for i in range(mirrors):
        column=1 if damage=="parity" else 0
        args=[1,0,100+i]
        if version not in ("2012","8.1"):args.extend([0,0])
        args.extend([7,0,column])
        if version not in ("2012","8.1"):args.extend([i,0])
        args.extend([3+i,60 if damage=="outside" else i])
        bank.append((4,b''.join(map(field,args))))
    chunks=[]
    for index,(code,body) in enumerate(bank):
        raw=struct.pack(">B3xI",code,len(body))+body
        n=(len(raw)+47)//48
        for part in range(n):
            chunks.append((part,index,n,raw[48*part:48*(part+1)]))
    chunks.sort()
    raw=bytearray(4608)
    raw[:8]=b"SPACEDB "
    pos=16 if version in ("8.1","2012") else 32
    raw[pos:pos+32]=group.bytes_le+drives[disk].bytes_le
    raw[4096:4104]=b"SDBC    "
    raw[4112:4128]=group.bytes_le
    struct.pack_into(">II",raw,4096+36,64,8+len(chunks))
    struct.pack_into(">Q",raw,4096+72,1535006000 if damage!="time" else 981)
    for n,(part,key,total,data) in enumerate(chunks):
        if damage=="fragment" and part:part+=1
        raw.extend(struct.pack(">4sIIHH48s",b"SDBB",n+8,key+8,part,total,data))
    return raw,slabs

def gpt(f,ss,base,length):
    # Create a protective MBR, primary & backup entry arrays, and both GPTs.
    end=base+length+2*MiB
    f.truncate(end)
    last=end//ss-1
    f.seek(446)
    f.write(struct.pack("<B3sB3sII",0,b"\0\2\0",0xee,b"\xff\xff\xff",1,last))
    f.seek(510)
    f.write(b"\x55\xaa")
    entries=bytearray(128*128)
    tid=uuid.UUID("e75caf8f-f680-4cee-afa3-b001e56efc2d")
    disk=uuid.UUID("42919edf-1a48-41a0-9c4e-7e5f188aac0f")
    entry=uuid.UUID("f8b1d623-20ff-483e-b223-14a94397341d")
    struct.pack_into("<16s16sQQQ",entries,2*128,tid.bytes_le,entry.bytes_le,base//ss,(base+length)//ss-1,0)
    k=len(entries)//ss
    for header,other,array in [(1,last,2),(last,1,last-k)]:
        h=bytearray(struct.pack("<8sIIIIQQQQ16sQIII",b"EFI PART",0x10000,92,0,0,header,other,
                2+k,last-k-1,disk.bytes_le,array,128,128,zlib.crc32(entries)))
        struct.pack_into("<I",h,16,zlib.crc32(h))
        f.seek(header*ss)
        f.write(h)
        f.seek(array*ss)
        f.write(entries)
def sparse(f):
    if os.name=='nt':
        import msvcrt,ctypes as c
        from ctypes import wintypes as w
        n=w.DWORD()
        result=c.windll.kernel32.DeviceIoControl(w.HANDLE(msvcrt.get_osfhandle(f.fileno())),0x900c4,None,0,None,0,c.byref(n),None)
        if not result:raise c.WinError()
def member(path,which,version="10",base=0,ss=512,source=None,**kwargs):
    header,slabs=records(version,which,**kwargs)
    length=(slabs+which+2)*UNIT
    with path.open("xb") as f:
        sparse(f)
        if base:gpt(f,ss,base,length)
        else:f.truncate(length)
        f.seek(base)
        f.write(header)
        start=base+(which+2)*UNIT
        if source:
            with source.open("rb") as g:
                for j in range(256):
                    data=g.read(MiB)
                    assert len(data)==MiB
                    if data!=bytes(MiB):
                        f.seek(start+j*MiB)
                        f.write(data)
    return start
def digest(p):
    with p.open("rb")as f:return hashlib.file_digest(f,"sha256").hexdigest().lower()
def run(exe,practice,root):
    calls=0
    def cli(*args,fail=False):
        nonlocal calls
        calls+=1
        r=subprocess.run([str(exe),*map(str,args)],cwd=root,timeout=150,capture_output=True,stdin=subprocess.DEVNULL)
        assert r.returncode==(2 if fail else 0),(args,r.returncode,r.stderr.decode('utf8','replace')[-420:])
        if fail:return r.stderr.decode('utf8','replace')
        return json.loads(r.stdout)
    for v in ("8.1","2012","10","11","2016","2019"):
        request=root/f"member-{v}.img"
        member(request,0,v,mirrors=1)
        summary=cli("pool-info",v,request)
        vol=summary["volumes"][0]
        assert vol["size"]==UNIT*(4 if v=="2019" else 1)
        assert vol["name"]=="档案副本" and vol["guid"]==str(space) and vol["reason"] is None
    original=root/"reference.img"
    cli("clone",practice,0,original)
    sha=digest(original)
    a=root/"disk-A.img"
    b=root/"disk-B.img"
    member(a,0,base=3*MiB,source=original)
    start=member(b,1,base=7*MiB,ss=4096,source=original)
    snap=[digest(p) for p in (a,b)]
    info=cli("pool-info",10,b,a)
    assert info["pool"]==str(pool) and info["volumes"][0]["replicas"]==2
    assert [m["base"] for m in info["members"]]==[3*MiB,7*MiB]
    assert cli("pool-info",10,b)["volumes"][0]["unavailable"]==1
    assert cli("pool-hash",10,7,b)["sha256"].lower()==sha
    out=root/"assembled.img"
    result=cli("pool-save",10,7,out,b,a)
    assert result["verified_output"] and result["sha256"].lower()==sha==digest(out)
    assert cli("inspect",out)["table"]=="GPT"
    assert [digest(p) for p in (a,b)]==snap
    cli("pool-save",10,7,out,b,a,fail=True)
    cli("pool-info",10,a,a,fail=True)
    cli("pool-info",8,a,fail=True)
    cli("pool-info",10,original,fail=True)
    for problem in ("other","time","fragment","gap","parity","outside"):
        p=root/("problem-"+problem+".img")
        member(p,1,damage=problem)
        if problem in ("other","time","fragment"):
            cli("pool-info",10,a,p,fail=True)
        else:
            assert cli("pool-info",10,p)["volumes"][0]["reason"]
            cli("pool-hash",10,7,p,fail=True)
    # Only this generated replica is intentionally damaged, after all hash checks.
    with b.open("r+b")as f:
        f.seek(start+19*MiB+13)
        val=f.read(1)[0];f.seek(-1,1);f.write(bytes([val^0x71]))
    bad=root/"rejected.img"
    error=cli("pool-save",10,7,bad,b,a,fail=True)
    assert not bad.exists()and "副本" in error and digest(out)==sha
    print(json.dumps(dict(passed=True,calls=calls,profiles=6,reconstructed=sha,bytes=out.stat().st_size,
                          headers=[512,4096],before_damage_unchanged=2)))
if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument("cli",type=Path)
    ap.add_argument("practice",type=Path)
    opt=ap.parse_args()
    with tempfile.TemporaryDirectory(prefix="strata-test-")as root:run(opt.cli.resolve(),opt.practice.resolve(),Path(root))
