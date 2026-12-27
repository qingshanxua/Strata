"""Execute only the reviewed, image-only CLI example block. No script interpretation.
On Windows run python tests/check-manual.py <extracted-portable-folder> [README.md] with Python 3.11 or newer.
The program and sample must come from a trusted local copy of Strata.
Allow 2 GiB of temporary space. The exact 25-line block is pinned below."""
import hashlib, json, pathlib, re, shutil, subprocess, sys, tempfile
P=pathlib.Path
work=P(__file__).resolve().parent
if not __debug__ or len(sys.argv) not in (2,3):raise SystemExit(__doc__)
build=P(sys.argv[1]).resolve(strict=True)
guide=(P(sys.argv[2]) if len(sys.argv)==3 else build/'README.md').read_text(encoding='utf8')
commands=guide.split('## 命令行示例')[1].split('```powershell\n')[1].split('```')[0].strip().splitlines()
allow="help inspect verify list mkdir recover html carve carve-export ntfs-index load-index import-dir rescue-start rescue-info rescue-csv verify backup label backup verify restore-to compare extend convert compare".split()
if len(allow)!=len(commands) or hashlib.sha256('\n'.join(commands).encode('utf8')).hexdigest()!='fcecaeef5afdfe955725a47fa58dc05663b2da0f3b535c184088ac47e8f1ea09':
    raise ValueError('Review the changed manual before testing any of its commands.')
def sha(p):
    with p.open('rb')as w:return hashlib.file_digest(w,'sha256').hexdigest()
with tempfile.TemporaryDirectory(prefix='cli-examples-',dir=work) as t:
    root=P(t)
    for f in ['strata-cli.exe','practice.sdi']:
        shutil.copyfile(build/f,root/f)
    assert sha(root/'practice.sdi')=='6d8f31834083db89f2da3f4e2bb3c18cc09a4bc07fb6fe07661bb9fb90804f85'
    for step,(example,name)in enumerate(zip(commands,allow,strict=True)):
        if name=='mkdir':
            assert example==r'New-Item -ItemType Directory -Path .\Recovered'
            (root/'Recovered').mkdir()
            continue
        args=example.split()
        assert all(re.fullmatch(r'[-a-zA-Z0-9_.\\/,]+',v) and '..'not in v for v in args)
        assert args[0]==r'.\strata-cli.exe'and args[1]==name
        p=subprocess.run([str(root/'strata-cli.exe'),*args[1:]],cwd=root,stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,stderr=subprocess.PIPE,timeout=240,creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0))
        print('example',step+1,name,p.returncode,flush=True)
        if p.returncode:
            print(p.stderr.decode('utf8',errors='replace')[:320],flush=True)
            raise RuntimeError(name)
        if name!='help':json.loads(p.stdout.decode('utf8'))
    got=[x for x in (root/'Recovered').rglob('*') if x.is_file()]
    known='1c9a8220b7cd94c0428a1019e04a0ed2661a385fb481537464e9ece00f752528'
    assert len(got)==3
    assert any(sha(p)==known and p.stat().st_size==111 for p in got)
    assert all((root/n).stat().st_size>0 for n in ('Tree.html','Types.json','Scan.nscan','Copy.img','Copy.srs','Ranges.csv','Work.sdi','Delta.sdi','Expanded.img','Practice.vhdx'))
    assert sha(root/'Updated.img')==sha(root/'Restored.img')
    assert sha(root/'practice.sdi')==sha(build/'practice.sdi')
    print(json.dumps(dict(commands=len(allow)-1,files_recovered=len(got),hash_matches=True,restore_matches=True,source_unchanged=True,cli_sha256=sha(root/'strata-cli.exe'))))
