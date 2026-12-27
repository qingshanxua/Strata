"""Export controlled fixtures on Windows, independently verify them on Linux.
Only regular files in a fresh folder. No device paths, drivers or mounts.
Windows    python tests/roundtrip.py make STRATA-CLI.EXE practice.sdi NEW_DIR
Linux      python3 tests/roundtrip.py check NEW_DIR
Tools for check: qemu-img, sgdisk, fsck.fat, fsck.exfat, ntfsfix, ntfsresize, fls, icat.
"""
from pathlib import Path
import sys,json,hashlib,subprocess,tempfile,os,re

FORMATS={"hdd":("parallels",0,b"WithouFreSpacExt"),"qcow2":("qcow2",0,b"QFI\xfb"),
    "vdi":("vdi",64,bytes.fromhex("7f10dabe")),"vhd":("vpc",-512,b"conectix"),
    "vhdx":("vhdx",0,b"vhdxfile"),"vmdk":("vmdk",0,b"KDMV")}
VOLUMES={"FAT16":(32,"fsck.fat"),"FAT32":(128,"fsck.fat"),"exFAT":(96,"fsck.exfat"),"NTFS":(64,"ntfsfix")}

def sha(path):
    h=hashlib.sha256()
    with path.open("rb") as f:
        for data in iter(lambda:f.read(1048576),b""):h.update(data)
    return h.hexdigest()

def command(*args):
    result=subprocess.run(list(map(str,args)),stdin=subprocess.DEVNULL,capture_output=True,timeout=360,
        creationflags=getattr(subprocess,"DETACHED_PROCESS",0))
    assert result.returncode==0,(args,(result.stdout+result.stderr)[-600:])
    return result.stdout

def read_at(path,off,n):
    with path.open("rb") as f:
        f.seek(off,2 if off<0 else 0)
        block=f.read(n)
        assert len(block)==n
        return block

def make(cli,sample,out):
    assert os.name=="nt" and sample.is_file() and cli.is_file()
    out.mkdir()
    def run(*args):return json.loads(command(cli,*args))
    digest=sha(sample)
    raw=out/"start.raw"
    run("clone",sample,0,raw)
    fixtures=dict(input_sha256=digest,cli_sha256=sha(cli),reference=sha(raw),size=raw.stat().st_size,disks={},files={},versions={})
    assert fixtures["size"]==256<<20
    for extension,(fmt,off,signature) in FORMATS.items():
        disk=out/("disk."+extension)
        run("convert",sample,extension,disk)
        assert read_at(disk,off,len(signature))==signature
        assert run("compare",disk,raw)["equal"]
        fixtures["disks"][extension]={"sha256":sha(disk),"bytes":disk.stat().st_size}
    point=run("history-add",sample,1,out,"初始")
    later=run("history-add",sample,1,out,"相同内容")
    assert point["bytes"]>0 and later["packed"]==0
    for item in run("history-files",out,point['id']):
        if not item["dir"]:
            fixtures["files"][item["path"]]=item["sha256"].lower()
    assert len(fixtures["files"])==5
    for name,(mib,_) in VOLUMES.items():
        dest=out/(name+".img")
        run("history-image",out,later["id"],mib,name,dest)
        info=run("inspect",dest)
        assert info["bytes"]==mib<<20 and info["table"]=="GPT" and not info["warnings"]
        part=info["partitions"][0]
        assert part["fs"]==name
        fixtures["versions"][name]={"start":part["start"],"bytes":part["bytes"],"sha256":sha(dest)}
    assert sha(sample)==digest
    (out/"roundtrip.json").write_text(json.dumps(fixtures,sort_keys=True,indent=2),encoding="ascii")
    print("Prepared",len(FORMATS),"containers and",len(VOLUMES),"restored GPT images",flush=True)

def check(root):
    assert os.name=="posix"
    def origin(name):
        p=root/name
        assert p.is_file() and not p.is_symlink() and p.resolve().parent==root
        return p
    facts=json.loads(origin("roundtrip.json").read_text("ascii"))
    result={"qemu":command("qemu-img","--version").decode().splitlines()[0],"cli_sha256":facts["cli_sha256"],"reference":facts["reference"],"containers":{},"volumes":{}}
    raw=origin("start.raw")
    assert sha(raw)==facts["reference"] and raw.stat().st_size==facts["size"]
    for ext,(fmt,off,signature) in FORMATS.items():
        source=origin("disk."+ext)
        digest=facts["disks"][ext]["sha256"]
        assert sha(source)==digest
        assert read_at(source,off,len(signature))==signature
        info=json.loads(command("qemu-img","info","--output=json","-f",fmt,source))
        assert info["format"]==fmt and info["virtual-size"]==facts["size"]
        command("qemu-img","compare","-q","-f",fmt,"-F","raw",source,raw)
        assert sha(source)==digest
        result["containers"][ext]={"qemu_format":fmt,"header":signature.hex(),"file_sha256":digest,"logical_bytes":info["virtual-size"],"matched":True}
        print(ext,"QEMU verified all logical sectors",flush=True)
    for name,(mib,tool) in VOLUMES.items():
        source=origin(name+".img")
        row=facts["versions"][name]
        assert sha(source)==row["sha256"] and source.stat().st_size==mib<<20
        assert b"No problems found" in command("sgdisk","-v",source)
        entry=read_at(source,2*512,128)
        off=int.from_bytes(entry[32:40],"little")*512
        end=(int.from_bytes(entry[40:48],"little")+1)*512
        assert off>0 and off<end<source.stat().st_size and off==row["start"] and end-off==row["bytes"]
        with tempfile.TemporaryDirectory() as folder:
            partition=Path(folder)/"volume.img"
            with source.open("rb") as f,partition.open("xb") as out:
                f.seek(off)
                remaining=end-off
                while remaining:
                    block=f.read(min(1<<20,remaining))
                    assert block
                    out.write(block)
                    remaining-=len(block)
            command(tool,"-n",partition)
            if name=="NTFS":command("ntfsresize","--info","--no-action",partition)
            listing=command("fls","-r","-p","-u",partition).decode("utf8","replace")
            extracted={}
            for line in listing.splitlines():
                m=re.search(r'(\d+(?:-\d+)*):\s+(.+)$',line)
                if m and "/"+m.group(2) in facts["files"]:
                    data=command("icat",partition,m.group(1))
                    extracted["/"+m.group(2)]=hashlib.sha256(data).hexdigest()
            assert extracted==facts["files"],(extracted,listing[:1080])
            result["volumes"][name]={"tool":tool,"size_mib":mib,"bytes":row["bytes"],"files_verified":len(extracted),"disk_sha256":row["sha256"]}
        assert sha(source)==row["sha256"]
        print(name,"GPT, filesystem and",len(extracted),"hashes verified",flush=True)
    assert sha(raw)==facts["reference"]
    print(json.dumps(result,sort_keys=True),flush=True)

if __name__=="__main__":
    if not __debug__:raise RuntimeError("Run without -O")
    if sys.argv[1]=="make" and len(sys.argv)==5:make(*(Path(s).resolve()for s in sys.argv[2:]))
    elif sys.argv[1]=="check" and len(sys.argv)==3:check(Path(sys.argv[2]).resolve(strict=True))
    else:raise SystemExit(__doc__)
