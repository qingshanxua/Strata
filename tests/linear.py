"""Use only the extracted libldm public Windows fixture set documented by
vdisk/VALIDATION.md. Arguments: cli fixture-folder NEW-work-directory.
Does not attach volumes, invoke diskpart or open drive letters.
"""
from pathlib import Path
import hashlib,json,struct,subprocess,sys

def sha(b):
    return hashlib.sha256(b).hexdigest()
def test(exe,samples,out):
    out.mkdir()
    count=0
    def cli(*args,blocked=False):
        nonlocal count
        p=subprocess.run([exe,*map(str,args)],cwd=out,stdin=subprocess.DEVNULL,capture_output=True,timeout=90)
        count+=1
        if blocked:
            assert p.returncode and not Path(args[-1]).exists(),args[1:]
            return
        if p.returncode:raise ValueError(p.stderr.decode("utf8",errors="replace")[-380:])
        return json.loads(p.stdout)
    fixture=samples/"ldm-2003r2-simple-1.img"
    original=fixture.read_bytes()
    key=sha(original)
    assert key=="ba7d5fb7dbad2c27fb623303a1b97b058251f15dda14b71f887ea3cbfeef3131"
    lba=63
    size=96256
    start=lba*512
    end=(lba+size)*512
    known=original[start:end]
    assert known[3:11]==b"NTFS    " and known[:512]==known[-512:]
    def verify(path,name,scheme,ranges=1,other=None):
        dest=out/name
        before=sha(path.read_bytes())
        parts=cli("ldm-basic",path,scheme,dest)["partitions"]
        assert len(parts)==1+int(other is not None)
        table=cli("inspect",dest)
        assert table["table"]==scheme and len(table["partitions"])==len(parts)
        assert parts[0]["ranges"]==ranges and parts[0]["start_lba"]==63
        assert parts[0]["sha256"].lower()==sha(known)
        disk=dest.read_bytes()
        assert len(disk)==len(original) and disk[start:end]==known
        assert disk[6*512:6*512+8]!=b"PRIVHEAD" and b"VMDB" not in disk[-(1<<20):]
        if other:
            assert parts[1]["retained"] and disk[end:end+len(other)]==other
            assert disk[462+4]==7 and int.from_bytes(disk[462+8:462+12],"little")==end//512
        assert sha(path.read_bytes())==before
        print(name,ranges,len(known),sha(known))
    verify(fixture,"primary-mbr.img","MBR")
    verify(fixture,"primary-gpt.img","GPT")

    # All modifications are on private byte arrays. The test fixture uses
    # VMDB single-slot records of 128 bytes. The primary record has 71
    # available sectors beyond the end of the only simple volume.
    copy=bytearray(original)
    vm=copy.index(b"VMDB")
    assert struct.unpack_from(">II",copy,vm+8)==(128,512)
    def slot(n):return vm+n*128
    a=slot(29)
    b=slot(54)
    g=slot(28)
    assert copy[a+19]==0x33 and copy[g+19]==0x32 and copy[b+15]==0
    def head(i):
        j=i+24;j+=1+copy[j];j+=1+copy[j];return j
    j=head(g)
    num=j+copy[j]+1+1+4
    assert copy[num:num+2]==b"\x01\x01"
    copy[num+1]=2
    copy[b:b+128]=copy[a:a+128]
    struct.pack_into(">II",copy,b+4,54,0x7e)
    copy[b+25:b+27]=b"\x6f\x11"
    field=head(a)+12
    assert copy[field+16]==3
    first=49152
    second=size-first
    copy[field+17:field+20]=first.to_bytes(3,"big")
    field2=head(b)+12
    struct.pack_into(">QQ",copy,field2,first+64,first)
    copy[field2+17:field2+20]=second.to_bytes(3,"big")
    struct.pack_into(">I",copy,vm+141,13)
    mid=(lba+first)*512
    copy[mid+64*512:end+64*512]=original[mid:end]
    copy[mid:mid+64*512]=b"\xad"*(64*512)
    path=out/"separated.img"
    path.write_bytes(copy)
    verify(path,"linear-gpt.img","GPT",2)
    verify(path,"linear-mbr.img","MBR",2)
    struct.pack_into(">Q",copy,field2+8,first-1)
    bad=out/"overlap.img";bad.write_bytes(copy)
    cli("ldm-basic",bad,"GPT",out/"bad.img",blocked=True)

    mixed=bytearray(original)
    struct.pack_into("<I",mixed,446+12,size)
    other=bytes(range(256))*64
    mixed[462:478]=struct.pack("<B3sB3sII",0,b"\xfe\xff\xff",7,b"\xfe\xff\xff",end//512,32)
    mixed[end:end+len(other)]=other
    m=out/"hybrid.img";m.write_bytes(mixed)
    verify(m,"retained.img","MBR",other=other)
    cli("ldm-basic",m,"GPT",out/"skip.img",blocked=True)
    non_simple=sorted(k for k in samples.glob("ldm-*.img") if k.name!=fixture.name)
    assert len(non_simple)==18
    for k in non_simple:
        cli("ldm-basic",k,"MBR",out/"rejected.img",blocked=True)
    assert sha(fixture.read_bytes())==key
    print(json.dumps(dict(success=5,rejected=20,calls=count,exact=True)))
if __name__=="__main__":
    test(*[Path(v).resolve() for v in sys.argv[1:]])
