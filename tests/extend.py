"""Independent GPT and per-file checks for transfers in both directions.
Run: python tests/extend.py target/release/strata-cli.exe practice.sdi
Pass --keep NEW-FOLDER to retain test outputs for the optional Linux checks.
Only new regular files are created. No volume is mounted.
"""
import hashlib, json, struct, subprocess, tempfile, argparse, zlib
from pathlib import Path
MiB=1<<20
def sha(p):
    with p.open("rb")as f:return hashlib.file_digest(f,'sha256').hexdigest()
def read_table(path):
    sectors=path.stat().st_size//512
    tables=[]
    with path.open("rb")as f:
        for at,alt in ((1,sectors-1),(sectors-1,1)):
            f.seek(at*512)
            block=bytearray(f.read(512))
            assert block[:8]==b"EFI PART"
            size,crc=struct.unpack_from("<II",block,12)
            assert 92<=size<=512 and struct.unpack_from("<QQ",block,24)==(at,alt)
            block[16:20]=bytes(4)
            assert zlib.crc32(block[:size])==crc
            loc,num,step,checksum=struct.unpack_from("<QIII",block,72)
            assert 3<=num<=256 and step==128
            f.seek(loc*512)
            entries=f.read(num*step)
            assert zlib.crc32(entries)==checksum
            table=[]
            for i in range(0,num*step,step):
                e=entries[i:i+step]
                if e[:16]==bytes(16):continue
                first,last=struct.unpack_from("<QQ",e,32)
                table.append((first*512,(last+1-first)*512,(e[:32]+e[48:]).hex()))
            tables.append((block[56:72].hex(),table))
    assert tables[0]==tables[1] and len(tables[0][1])==3
    return tables[0]
def validate(app,sample,root):
    calls=0
    def cli(*args,code=0):
        nonlocal calls
        calls+=1
        result=subprocess.run([str(app),*map(str,args)],capture_output=True,cwd=root,stdin=subprocess.DEVNULL,timeout=160)
        assert result.returncode==code,(args,code,result.returncode,result.stderr.decode("utf8","replace")[-360:])
        if code==0:return json.loads(result.stdout)
    def manifest(path):
        listing={}
        for n in (1,2,3):
            for row in cli("list",path,n)["entries"]:
                if row["deleted"]:continue
                key=(n,row["path"])
                assert key not in listing
                if row["directory"]:
                    listing[key]=(None,row["modified"])
                else:
                    assert row["readable"]
                    out=root/("item-%d.bin"%calls)
                    cli("extract",path,n,row["index"],out)
                    listing[key]=(out.stat().st_size,row["modified"],sha(out))
                    out.unlink()
        return listing
    input_sha=sha(sample)
    raw=root/"initial.img"
    cli("clone",sample,0,raw)
    old_sha=sha(raw)
    disk_id,original=read_table(raw)
    inventory=manifest(raw)
    assert len(inventory)>=6
    results={}
    # First two volumes are immediately followed by another partition. All
    # capacity transfers below are simulated by offset equations independent
    # of the program's partition table parser.
    tail=f"gap@{(original[-1][0]+original[-1][1])//512}"
    for key,to,src,amount in [
        ('right-side-source',1,3,8),('left-side-source',3,1,8),
        ('adjacent-before',2,1,4),('adjacent-after',1,2,4),
        ('tail-through-two-volumes',1,tail,10),('tail-adjacent',3,tail,4),
    ]:
        print('checking',key,flush=True)
        out=root/(key+".img")
        result=cli("extend",sample,to,src,amount,out)
        guid,current=read_table(out)
        assert guid==disk_id and out.stat().st_size==raw.stat().st_size
        assert [p["fs"] for p in result["partitions"]]==["FAT16","NTFS","exFAT"]
        donor=src if isinstance(src,int) else 4
        for number,((at,size,ref),(after,n,check)) in enumerate(zip(original,current),1):
            shift=int(to<number<=donor)-int(donor<number<=to)
            delta=int(number==to)-int(number==donor)
            assert after==at+shift*amount*MiB and n==size+delta*amount*MiB and ref==check,(key,number)
        assert manifest(out)==inventory,key
        results[key]=[[off,length]for off,length,_ in current]
    for i,(to,donor,amount) in enumerate([(1,1,4),(1,3,0),(1,3,60),(2,1,90),(2,"gap@2048",1),(3,tail,42),(4,2,1),(2,9,2)]):
        bad=root/f"bad-{i}.img"
        cli("extend",sample,to,donor,amount,bad,code=2)
        assert not bad.exists()
    cli("extend",sample,1,3,4,raw,code=2)
    assert sha(raw)==old_sha and sha(sample)==input_sha
    (root/"ranges.json").write_text(json.dumps(results),encoding="ascii")
    print(json.dumps({"status":"passed","calls":calls,"layouts":len(results),"checks_per_layout":len(inventory),
                      "refusals":9,"unchanged":2,"disk_sha":old_sha}))
if __name__=="__main__":
    ap=argparse.ArgumentParser(description=__doc__)
    ap.add_argument('cli',type=Path)
    ap.add_argument('practice',type=Path)
    ap.add_argument('--keep',type=Path)
    opt=ap.parse_args()
    args=(opt.cli.resolve(strict=True),opt.practice.resolve(strict=True))
    if opt.keep:
        opt.keep.mkdir()
        validate(*args,opt.keep.resolve())
    else:
        with tempfile.TemporaryDirectory(prefix='strata-test-') as folder:
            validate(*args,Path(folder))
