"""Generate fresh structural recovery inputs and validate byte-exact extractions.
Requires Python, Pillow, xlwt 1.3, olefile and ffmpeg with libvpx-vp9.
python tests/format-recovery.py ./target/release/strata-cli.exe
"""
from pathlib import Path
from io import BytesIO
from PIL import Image
import argparse, os, hashlib, json, olefile, shutil, subprocess, sys, tarfile, tempfile, xlwt

def sha(v):return hashlib.sha256(v).hexdigest()
def generate(root):
    wb=xlwt.Workbook()
    s=wb.add_sheet("离线样本")
    for j in range(600):s.write(j,0,f"测量组 {j:03d}");s.write(j,1,j*5)
    wb.save(str(root/"test.xls"))
    with olefile.OleFileIO(root/"test.xls") as ole:
        assert ole.exists("Workbook") and len(ole.openstream("Workbook").read())>4096
    pic1=Image.new("RGB",(31,29),(19,72,148))
    pic2=Image.new("RGB",(45,13),(25,156,90))
    pic1.save(root/"test.tif",compression="raw",save_all=True,append_images=[pic2])
    for fmt,enc in [("mkv","ffv1"),("webm","libvpx-vp9")]:
        subprocess.run(["ffmpeg","-nostdin","-v","error","-f","lavfi","-i","testsrc2=size=48x32:duration=1:rate=4","-an","-c:v",enc,"-threads","1","-n",str(root/("test."+fmt))],check=True)
    with tarfile.open(root/"test.tar","w",format=tarfile.USTAR_FORMAT) as arc:
        for i in range(3):
            text=(f"structure test {i}\n"*85).encode("ascii")
            name=tarfile.TarInfo(f"folder/test-{i}.txt")
            name.size=len(text)
            arc.addfile(name,BytesIO(text))
    files={}
    blob=bytearray(b"\xe1"*((2<<20)-3))
    for ext in ("xls","tif","mkv","webm","tar"):
        content=(root/("test."+ext)).read_bytes()
        if ext=="tif":
            # A TIFF has no mandatory physical EOF. Use the last referenced strip.
            with Image.open(BytesIO(content)) as image:
                assert image.n_frames==2
                image.seek(1)
                last=max(off+count for off,count in zip(image.tag_v2[273],image.tag_v2[279]))
                assert not any(content[last:])
                content=content[:last]
                with Image.open(BytesIO(content)) as recovered:
                    recovered.seek(1)
                    assert recovered.tobytes()==pic2.tobytes()
        if ext=="tar":
            # Logical EOF is the second null record; omit record-block padding.
            with tarfile.open(fileobj=BytesIO(content)) as arc:
                member=arc.getmembers()[-1]
                last=member.offset_data+((member.size+511)//512)*512
                content=content[:last+1024]
        files[ext]={"offset":len(blob),"length":len(content),"sha256":sha(content)}
        blob.extend(content)
        blob.extend(b"\x5d"*971)
    blob.extend(b"\x5d"*((-len(blob))%512))
    (root/"mix.img").write_bytes(blob)
    (root/"expected.json").write_text(json.dumps(files),encoding="utf8")
    return files
def main(exe,root):
    files=generate(root)
    if not exe:return
    def cli(*args):
        r=subprocess.run([str(exe),*map(str,args)],capture_output=True,stdin=subprocess.DEVNULL,timeout=120,cwd=root)
        if r.returncode:raise RuntimeError(r.stderr.decode("utf8","replace")[-300:])
        return json.loads(r.stdout)
    results=cli("carve",root/"mix.img",0,root/"scan.json")
    assert results["complete"]
    all_hits=json.loads((root/"scan.json").read_text(encoding="utf8"))["hits"]
    report=cli("carve-export",root/"mix.img",root/"scan.json",root)
    directory=Path(report["folder"])
    for ext,case in files.items():
        candidates=[h for h in all_hits if h["ext"]==ext]
        assert len(candidates)==1,(ext,candidates)
        found=candidates[0]
        assert (found["start"],found["len"])==(case["offset"],case["length"]),(ext,found,case)
        hits=list(directory.rglob("*."+ext))
        assert len(hits)==1 and sha(hits[0].read_bytes())==case["sha256"]
        print(ext,found["start"],found["len"],case["sha256"])
    print(json.dumps({"passed":len(files),"total":len(all_hits)}))
if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("cli",nargs="?",type=Path)
    p.add_argument("--create",type=Path)
    args=p.parse_args()
    exe=args.cli.resolve(strict=True) if args.cli else None
    if args.create:
        root=args.create.resolve();root.mkdir();main(exe,root)
    else:
        if not exe:p.error("CLI required unless --create is used")
        with tempfile.TemporaryDirectory() as t:main(exe,Path(t))
