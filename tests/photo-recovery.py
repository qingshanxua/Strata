"""Generate and decode only synthetic pixels, compare boxed JPEG 2000/XL exports with their originals.
Run python tests/photo-recovery.py PATH_TO_STRATA-CLI PATH_TO_FFMPEG
Requires an FFmpeg distribution including the libjxl and libopenjpeg encoders.
"""
from pathlib import Path
import sys,subprocess,tempfile,hashlib,struct,json

def run(*cmd,data=b''):
    p=subprocess.run(cmd,input=data,stdout=subprocess.PIPE,stderr=subprocess.PIPE,
        timeout=100,creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0))
    if p.returncode:raise RuntimeError((str(cmd[1]),p.returncode,p.stderr[-340:]))
    return p.stdout

def box(name,data,wide=False):
    if wide:return struct.pack(">I4sQ",1,name,len(data)+16)+data
    return struct.pack(">I4s",len(data)+8,name)+data

def sha(b):return hashlib.sha256(b).hexdigest()

def case(path,cli,ffmpeg):
    frames=[]
    raw=bytes((i*17+i//4)%256 for i in range(216*144*3))
    base=[ffmpeg,"-nostdin","-loglevel","error","-threads","1"]
    for i,(coder,ext) in enumerate([("libopenjpeg","jp2"),("jpeg2000","jp2"),("libjxl","jxl")]):
        dest=path/f'{coder}.{ext}'
        run(*base,"-f","rawvideo","-pix_fmt","rgb24","-s","216x144","-i","pipe:0","-frames:v","1",
            "-c:v",coder,"-threads","1",dest,data=raw)
        blob=dest.read_bytes()
        if ext=="jp2":
            assert blob.startswith(b"\0\0\0\x0cjP  ") and blob.endswith(b"\xff\xd9")
            frames.append((ext,blob))
        else:
            assert blob.startswith(b"\xff\x0a")
            head=box(b"JXL ",b"\r\n\x87\n")+box(b"ftyp",b"jxl \0\0\0\0jxl ")
            frames.append((ext,head+box(b"jxlc",blob)))
            frames.append((ext,head+box(b"jxlc",blob,True)))
            part1=box(b"jxlp",b"\0\0\0\0"+blob[:500])
            part2=box(b"jxlp",b"\x80\0\0\x01"+blob[500:])
            frames.append((ext,head+part1+box(b"xml ",b"<image/>")+part2))
    source=bytearray(bytes((2<<20)-4))
    expected=[]
    # Direct adjacency, one signature also crosses the scanner's 2 MiB block.
    for i,(ext,content) in enumerate(frames):
        dst=path/f"demo{i}.{ext}"
        dst.write_bytes(content)
        decoded=run(*base,"-i",dst,"-frames:v","1","-pix_fmt","rgb24","-f","rawvideo","pipe:1")
        assert len(decoded)==len(raw)
        expected.append((len(source),len(content),ext,sha(content)))
        source.extend(content)
    bad_jp2=bytearray(frames[0][1])
    bad_jp2[-1]=0
    damaged=[bad_jp2,frames[1][1][:-32],head+part1,head+part2,
        head+b"\0\0\0\x01jxlc"+b"\xff"*8,head+box(b"jxlc",b"junk"),
        head+b"\0\0\0\0jxlc"+blob]
    for item in damaged:source.extend(bytes(256)+item)
    source.extend(bytes((-len(source))%512))
    img=path/"无分区镜像.img"
    img.write_bytes(source)
    for i,types in enumerate([['jp2','jxl','mp4'],['jp2'],['jxl']]):
        book=path/f"hits{i}.json"
        response=json.loads(run(cli,"carve",img,"0",book,"--types",",".join(types)))
        assert response['complete']
        records=json.loads(book.read_text("utf8"))
        got=[(q['start'],q['len'],q['ext'],sha(source[q["start"]:q["start"]+q["len"]]))for q in records["hits"]]
        want=[q for q in expected if q[2] in types]
        assert got==want,(got,want)
        assert records['skipped']==0
    summary=json.loads(run(cli,'carve-export',img,path/'hits0.json',path))
    assert summary["saved"]==len(frames) and summary['failed']==0
    exact=[sha(p.read_bytes())for p in Path(summary['folder']).rglob('*')if p.is_file()]
    assert sorted(exact)==sorted(row[3]for row in expected) and sha(img.read_bytes())==sha(source)
    print(json.dumps({"status":"passed","calls":4,"decoded":len(frames),"recovered":len(exact),
        "rejected":len(damaged),"types":["jp2","jxl"],"hash_matches":len(exact),
        "unmodified":True,"source_bytes":len(source),"artifacts":[dict(ext=x[2],size=x[1],sha256=x[3])for x in expected]}))

if __name__=='__main__':
    if not __debug__:raise RuntimeError("Please enable assertions")
    with tempfile.TemporaryDirectory(dir='.') as tmp:
        case(Path(tmp).resolve(),Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve())
