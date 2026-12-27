"""Verify recovery offsets, lengths and bytes using newly generated test data.
Run python tests/extra-recovery.py <cli.exe> <ffmpeg.exe>. No media input required.
"""
import hashlib,io,json,os,random,subprocess,sys,tempfile,zipfile
from pathlib import Path

def sha(data):
    return hashlib.sha256(data).hexdigest()

def run(argv,stdin=None,cwd=None):
    result=subprocess.run([str(s)for s in argv],input=stdin,capture_output=True,cwd=cwd,
        creationflags=getattr(subprocess,"CREATE_NO_WINDOW",0),timeout=240)
    assert result.returncode==0,(argv[1],result.stderr[-500:])
    return result.stdout

def package(items):
    bio=io.BytesIO()
    with zipfile.ZipFile(bio,"w",allowZip64=True) as z:
        for name,body in items:
            z.writestr(zipfile.ZipInfo(name,(2026,1,1,0,0,0)),body,zipfile.ZIP_STORED if name=="mimetype" else zipfile.ZIP_DEFLATED)
    return bio.getvalue()

def office():
    for ext,mime in (("odt","text"),("ods","spreadsheet"),("odp","presentation"),("odg","graphics")):
        text=('<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" '
              'xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" '
              'xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">'
              '<office:body><office:'+mime+'>')
        if ext=="ods":
            text+=('<table:table table:name="区域分布"><table:table-row><table:table-cell>'
                   '<text:p>区域</text:p></table:table-cell><table:table-cell><text:p>记录数</text:p></table:table-cell>'
                   '</table:table-row><table:table-row><table:table-cell><text:p>华东</text:p></table:table-cell>'
                   '<table:table-cell><text:p>2026</text:p></table:table-cell></table:table-row></table:table>')
        else:
            text+='<text:p>会议纪要与试验记录</text:p><text:p>第二段</text:p>'
        text+='</office:'+mime+'></office:body></office:document-content>'
        yield ext,package([("mimetype","application/vnd.oasis.opendocument."+mime),("META-INF/manifest.xml","<manifest/>"),("content.xml",text)])
    for ext,folder,file in (("docm","word","document.xml"),("xlsm","xl","workbook.xml"),("pptm","ppt","presentation.xml"),("xlsb","xl","workbook.bin"),("vsdx","visio","document.xml")):
        files=[(folder+"/"+file,b"<document/>"),("[Content_Types].xml",b"<Types/>")]
        if ext.endswith("m"): files.append((folder+"/vbaProject.bin",b""))
        yield ext,package(files)

def make(root,ffmpeg):
    noise=random.Random(82).randbytes(240000)
    audio=[
        ("mp3",["-c:a","libmp3lame","-b:a","128k"]),("mp3",["-ar","22050","-c:a","libmp3lame","-q:a","6","-id3v2_version","0"]),
        ("aac",["-c:a","aac","-f","adts"]),("opus",["-c:a","libopus"]),("aiff",["-c:a","pcm_s16be"]),
        ("flac",["-c:a","flac","-compression_level","8"]),("flac",["-c:a","flac","-sample_fmt","s32","-compression_level","0"]),
        ("flac",["-c:a","flac","-compression_level","5"]),
    ]
    for i,(ext,options) in enumerate(audio):
        path=root/("probe-%d.%s"%(i,ext))
        # Non-musical fixtures only. Use zeros, noise and a slow random walk.
        data=noise
        if i==5:
            data=bytes(88200)
        if i==6:
            value=0
            rng=random.Random(44)
            raw=bytearray()
            for _ in range(92000):
                value=(value+rng.randint(-90,90))%24000
                raw.extend(value.to_bytes(2,"little"))
            data=bytes(raw)
        if i==7:data=noise*19
        run([ffmpeg,"-nostdin","-hide_banner","-loglevel","error","-threads","1","-f","s16le","-ar","44100","-ac","2","-i","pipe:0","-map_metadata","-1",*options,path],data,root)
        yield ext,path.read_bytes()
    yield from office()

def test(root,cli,ffmpeg):
    items=list(make(root,ffmpeg))
    data=bytearray(b"\0"*((2<<20)-1))
    expected=[]
    for i,(ext,blob) in enumerate(items):
        if ext.startswith("od"):(root/("probe."+ext)).write_bytes(blob)
        expected.append((len(data),len(blob),ext,sha(blob)))
        data.extend(blob)
        data.extend(b"\x7b\0\x1d"*(137+i))
    bad=bytearray(items[5][1])
    bad[-1]^=0x20
    data.extend(bad)
    data.extend(b"ID3\x03\x00\x00\x7f\x7f\x7f\x7f\xff\xfb\x90\x64"+bytes(4096))
    data.extend(b"FORM"+(128).to_bytes(4,"big")+b"AIFF"+bytes(512))
    data.extend(b"\x00"*((-len(data))%512))
    raw=root/"结构扫描.img"
    raw.write_bytes(data)
    types=sorted({v[2] for v in expected})
    def scan(out,kinds):
        result=json.loads(run([cli,"carve",raw,0,out,"--types",",".join(kinds)],cwd=root))
        assert result["complete"]
        doc=json.loads(out.read_text("utf8"))
        got=[(x["start"],x["len"],x["ext"],sha(data[x["start"]:x["start"]+x["len"]])) for x in doc["hits"]]
        want=[r for r in expected if r[2] in kinds]
        assert got==want,("missing",list(set(want)-set(got))[:7],"extra",list(set(got)-set(want))[:7])
        assert doc["skipped"]==0
    result=root/"all.json"
    scan(result,types)
    scan(root/"select.json",["mp3","docm","ods","opus","aac","flac"])
    report=json.loads(run([cli,"carve-export",raw,result,root],cwd=root))
    assert report["failed"]==0 and report["saved"]==len(items)
    files=[p for p in Path(report["folder"]).rglob("*") if p.is_file()]
    assert sorted(sha(p.read_bytes()) for p in files)==sorted(h for a,b,e,h in expected)
    assert sha(raw.read_bytes())==sha(data)
    print(json.dumps({"status":"passed","calls":3,"count":len(expected),"types":types,"bytes":sum(len(x[1]) for x in items),"hash_matches":len(files),"no_source_changes":True}))

if __name__=="__main__":
    if not __debug__:raise RuntimeError("Enable assertions")
    if len(sys.argv)>3:
        root=Path(sys.argv[3]).resolve()
        root.mkdir(exist_ok=False)
        test(root,Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve())
    else:
        with tempfile.TemporaryDirectory(dir=".") as temp:
            test(Path(temp).resolve(),Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve())
