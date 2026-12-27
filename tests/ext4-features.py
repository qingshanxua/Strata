"""Never mount a volume. In Linux use 'make FRESH_DIR', Windows 'test DIR CLI',
then Linux 'check DIR'. Requires e2fsprogs with orphan_file and ea_inode.
Every output lives in a newly created test directory. Binary and file digests
link the independent checks to the Windows program that made each backup.
"""
from pathlib import Path
import hashlib, json, os, re, subprocess, sys

def sha(p):
    with p.open('rb') as src:
        return hashlib.file_digest(src, "sha256").hexdigest()

def call(d,*args):
    r=subprocess.run([str(a) for a in args],cwd=d, capture_output=True,timeout=100,
        env=dict(os.environ,LC_ALL="C"),creationflags=subprocess.CREATE_NO_WINDOW if os.name=="nt" else 0)
    if r.returncode:
        raise RuntimeError((args[0],r.returncode,r.stdout[-900:],r.stderr[-900:]))
    return r.stdout.decode('utf-8','replace')

def prepare(d,bs):
    d.mkdir()
    (d/'content').write_bytes(hashlib.shake_256(b'strata plain file').digest(81157))
    # debugfs 1.47.0 caps ea_set -f input at one block. A whole block of
    # payload plus its name and header do not fit a single xattr block.
    (d/'value').write_bytes(hashlib.shake_256(b'ea inode fixture').digest(int(bs)))
    with (d/'source.img').open("xb") as stream:
        stream.truncate(64<<20)
    call(d,"mke2fs","-q","-F","-t","ext4","-b",bs,"-O","ea_inode,orphan_file,64bit",
        "-E","nodiscard,lazy_itable_init=0,lazy_journal_init=0","-L","EXT_TEST","source.img")
    for line in ["mkdir /nested","write content /nested/read.bin",
                 "ea_set -f value /nested/read.bin user.example",
                 "symlink /alias /nested/read.bin"]:
        call(d,"debugfs","-w","-R",line,"source.img")
    # e2fsprogs 1.47.0 debugfs can omit an EA block from i_blocks.
    # Normalize this newly generated image only, before freezing its digest.
    rc=subprocess.run(["e2fsck","-fy","source.img"],cwd=d,capture_output=True,timeout=100)
    assert rc.returncode in (0,1),rc.stdout[-1200:]
    test_linux(d,"source.img","before")
    return sha(d/"source.img")

def test_linux(d,image,name):
    before=sha(d/image)
    report=call(d,"dumpe2fs","-h",image)
    flags=next(x for x in report.splitlines() if x.startswith("Filesystem features:")).split()
    assert {"orphan_file","ea_inode","64bit"}.issubset(flags),flags
    assert "Orphan file inode" in report
    call(d,"e2fsck","-fn",image)
    assert "symlink" in call(d,"debugfs","-R","stat /alias",image)
    # Walk the small set of allocated test inodes, checking the actual
    # EA_INODE flag and length independently of the superblock feature.
    ea=0
    for i in range(12,20):
        info=call(d,"debugfs","-R",f"stat <{i}>",image)
        found=re.search(r'Flags:\s*(0x[0-9A-Fa-f]+)',info)
        if found and int(found.group(1),16)&0x00200000:
            assert int(re.search(r'\bSize:\s+(\d+)',info).group(1))==(d/'value').stat().st_size
            ea=i
            break
    assert ea>0
    for kind,cmd,expected in [
        ("plain","dump /nested/read.bin {}","content"),
        ("ea","ea_get -f {} /nested/read.bin user.example","value")]:
        filename=name+"_"+kind
        assert not (d/filename).exists()
        call(d,"debugfs","-R",cmd.format(filename),image)
        assert sha(d/filename)==sha(d/expected),kind
    assert before==sha(d/image)
    return {"unchanged":True,"fsck_exit":0,"ea_inode":ea,"ea_bytes":(d/"value").stat().st_size,
        "xattr_hash":sha(d/"value"),"symlink":True,"image_hash":before}

def test_win(d,cli,original):
    calls=[]
    def run(*args):
        calls.append(args[0])
        return json.loads(call(d,cli,*args))
    assert not (d/"result.img").exists()
    assert sha(d/"source.img")==original
    meta=run('inspect','source.img')
    assert meta["bytes"]==64<<20
    names=run('list','source.img',1)
    item=next(x for x in names['entries'] if x['path'].endswith('/read.bin') and x['readable'])
    assert not item['deleted']
    assert not [x for x in names['entries'] if x["bytes"]==(d/"value").stat().st_size and not x["directory"]]
    run('extract','source.img',1,item["index"],'out.bin')
    assert sha(d/'out.bin')==sha(d/'content')
    backup=run('backup','source.img',1,'used.sdi','--allocated')
    assert backup["bytes"]==64<<20,backup
    run('verify','used.sdi')
    run('clone','used.sdi',0,'result.img')
    assert sha(d/'source.img')==original
    return dict(calls=len(calls),commands=calls,content_hash=sha(d/'out.bin'),
                source=original,result=sha(d/'result.img'))

if __name__=='__main__':
    if not __debug__:raise RuntimeError("Run without -O")
    task=sys.argv[1]
    base=Path(sys.argv[2]).resolve()
    sizes=('1024','4096')
    if task=='make':
        base.mkdir()
        data={n:prepare(base/n,n) for n in sizes}
        (base/'fixtures.json').write_text(json.dumps(data),'utf8')
        print(json.dumps(data))
    elif task=='test':
        orig=json.loads((base/'fixtures.json').read_text('utf8'))
        cli=Path(sys.argv[3]).resolve(strict=True)
        result={n:test_win(base/n,cli,orig[n]) for n in sizes}
        result.update(cli_sha256=sha(cli),calls=sum(row['calls'] for row in result.values()))
        (base/'win.json').write_text(json.dumps(result),'utf8')
        print(json.dumps(result))
    elif task=='check':
        result=json.loads((base/'win.json').read_text('utf8'))
        for n in sizes:
            row=result[n]
            row["independent"]=test_linux(base/n,"result.img","after")
            assert row["independent"]["image_hash"]==row["result"]
            assert sha(base/n/"source.img")==row["source"]
        print(json.dumps(result))
        (base/'verified.json').write_text(json.dumps(result),'utf8')
    else:
        raise ValueError(task)
