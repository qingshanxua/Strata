"""Run on Linux with gdisk, dosfstools, exfatprogs, ntfs-3g and Sleuth Kit.
Pass the directory written by extend.py --keep. No device access or mounts.
"""
from pathlib import Path
import json, hashlib, subprocess, tempfile, sys, re
root=Path(sys.argv[1]).resolve(strict=True)
cases=json.loads((root/"ranges.json").read_text("ascii"))
def run(*args):
    result=subprocess.run([str(x) for x in args],stdout=subprocess.PIPE,stderr=subprocess.STDOUT,stdin=subprocess.DEVNULL,timeout=120)
    text=result.stdout.decode("utf8","replace")
    assert result.returncode==0,(args,text[-1000:])
    return text
checked=0
for name,parts in cases.items():
    assert re.fullmatch("[a-z0-9-]+",name)
    disk=root/(name+".img")
    assert disk.is_file() and not disk.is_symlink()
    with disk.open("rb")as f:start=hashlib.file_digest(f,"sha256").digest() if hasattr(hashlib,"file_digest") else None
    assert "No problems found" in run("sgdisk","-v",disk)
    for idx,(off,n) in enumerate(parts):
        assert off>0 and n>0 and off+n<disk.stat().st_size
        with tempfile.TemporaryDirectory() as t:
            tmp=Path(t)/"partition.img"
            with tmp.open("xb")as out,disk.open("rb")as src:
                src.seek(off)
                remaining=n
                while remaining:
                    block=src.read(min(1048576,remaining))
                    assert block
                    out.write(block)
                    remaining-=len(block)
            if idx==0:run("fsck.fat","-n",tmp)
            elif idx==1:
                run("ntfsfix","-n",tmp)
                run("ntfsresize","--info","--no-action",tmp)
            else:run("fsck.exfat","-n",tmp)
            listing=run("fls","-r","-p",tmp)
            assert listing.strip()
            checked+=1
            print(name,idx+1,n,"PASS",flush=True)
    if start is not None:
        with disk.open("rb")as after:assert hashlib.file_digest(after,"sha256").digest()==start
assert checked==18
print(checked,"partition checks,",len(cases),"GPT checks")
