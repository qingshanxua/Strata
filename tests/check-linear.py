"""Run with Python 3 on Linux. Input is the output of tests/linear.py.
Uses util-linux, gdisk, ntfs-3g and Sleuth Kit on regular files only."""
from pathlib import Path
import sys,json,tempfile,hashlib,subprocess,os
root=Path(sys.argv[1]).resolve(strict=True)
def command(*cmd):
    res=subprocess.run(list(map(str,cmd)),env={**os.environ,"LC_ALL":"C"},stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=90)
    text=res.stdout.decode("utf8",errors="replace")
    assert res.returncode==0,(cmd[0],text[-750:])
    return text
def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()
checks=0
for name in ["primary-mbr","primary-gpt","linear-mbr","linear-gpt","retained"]:
    p=root/(name+".img")
    assert p.is_file() and not p.is_symlink()
    before=sha(p)
    table=json.loads(command("sfdisk","--json",p))["partitiontable"]
    entries=table["partitions"]
    assert len(entries)==(2 if name=="retained" else 1)
    assert entries[0]["start"]==63 and entries[0]["size"]==96256
    if name=="retained":assert entries[1]["start"]==96319 and entries[1]["size"]==32
    if name.endswith("gpt"):
        assert table["label"]=="gpt"
        assert "No problems found" in command("sgdisk","-v",p)
    else:assert table["label"]=="dos"
    with tempfile.TemporaryDirectory() as d:
        dest=Path(d)/"partition.img"
        with p.open("rb") as f:
            f.seek(63*512)
            dest.write_bytes(f.read(96256*512))
        if checks==0:reference=sha(dest)
        else:assert sha(dest)==reference
        assert "NTFS" in command("ntfsfix","-n",dest)
        assert "NTFS" in command("ntfsresize","--info","--no-action",dest)
        files=command("fls","-f","ntfs",dest)
        assert "$MFT" in files
        assert sha(dest)==reference
    assert sha(p)==before
    print(name,table["label"],len(entries),reference)
    checks+=1
print("external NTFS and partition checks:",checks)
