"""End-to-end recovery, suggested titles and scratch-file tests.
Prepare STRATA_TEST_OFFICE and STRATA_TEST_POI as in README.md. STRATA_TEST_IO
must point to an existing local scratch directory on a healthy drive.
This test creates ~16 MiB of new temporary data plus up to 16 MiB of I/O.
Arguments: python tests/office-recovery.py path/to/strata-cli.exe
"""
import os
from pathlib import Path
import json
import subprocess
import tempfile
import hashlib
import sys
import zipfile
import io
def digest(data):
    return hashlib.sha256(data).hexdigest()
def main(exe,work,books,poi):
    calls=0
    def cli(*args,fail=False):
        nonlocal calls
        calls+=1
        p=subprocess.run([exe,*map(str,args)],cwd=work,stdin=subprocess.DEVNULL,capture_output=True,timeout=90)
        assert (p.returncode!=0)==fail, (args[0],p.stderr.decode("utf8",errors="replace")[:260])
        if not fail:return json.loads(p.stdout)
    samples=[(books/k).read_bytes() for k in ["shared.xlsx","inline.xlsx","notes.docx","slides.pptx","biff8.xls"]]
    samples.extend((poi/k).read_bytes() for k in ["simple.doc","test.doc","basic_test_ppt_file.ppt"])
    extras=io.BytesIO()
    with zipfile.ZipFile(extras,"w",zipfile.ZIP_STORED) as z:
        z.writestr("word/document.xml","<p><t>original body</t></p>")
        z.writestr("word/embeddings/book.xlsx",samples[0])
        z.writestr("docProps/core.xml","<root><title>../年度  档案：03\\test.exe</title></root>")
    samples.append(extras.getvalue())
    marker=work/"keep.txt"
    marker.write_text("untouched","utf8")
    source=work/"disk.img"
    image=bytearray(b"\x5d"*((2<<20)-2))
    reference={}
    for data,ext in zip(samples,["xlsx","xlsx","docx","pptx","xls","doc","doc","ppt","docx"],strict=True):
        expected=data
        # POI test.doc has 21 unused zero sectors after the last sector
        # referenced by its compound allocation chains. Treat the estimated
        # length separately from exact recovery. No unallocated tail is guessed.
        if data is samples[6]:
            assert len(data)==32768 and data[22016:]==bytes(10752)
            expected=data[:22016]
        reference[len(image)]=(len(expected),ext,digest(expected));image.extend(data);image.extend(b"\x5d"*231)
    image.extend(b"\x5d"*((-len(image))%512))
    source.write_bytes(image)
    scan=work/"state.scan"
    r=cli("carve",source,0,scan,"--types","doc,xls,ppt,docx,xlsx,pptx")
    assert r["complete"] and r["skipped"]==0
    state=json.loads(scan.read_bytes())
    hits={x["start"]:(x["len"],x["ext"])for x in state["hits"]}
    assert hits=={k:v[:2] for k,v in reference.items()}, (hits,{k:v[:2] for k,v in reference.items()})
    state_hash=digest(scan.read_bytes())
    for suggest in [False,True]:
        parent=work/("titles" if suggest else "normal");parent.mkdir()
        result=cli("carve-export",source,scan,parent,*(["--suggest-names"] if suggest else []))
        assert result["saved"]==len(samples) and not result["failed"]
        dest=Path(result["folder"])
        names=[]
        for offset,(size,ext,sha) in reference.items():
            f,=dest.rglob(f"*_{offset:012X}.{ext}")
            assert f.parent.name==ext and f.parent.parent==dest
            assert len(f.read_bytes())==size and digest(f.read_bytes())==sha
            names.append(f.name)
        if suggest:
            assert result["suggested_names"]>=8
            assert names[0].startswith("收支 核对_") and names[1].startswith("收支 核对_")
            assert names[2].startswith("核对 01_") and names[3].startswith("结尾页_")
            assert names[4].startswith("档案_")
            assert names[-1].startswith("年度 档案 03 test exe_")
            print(json.dumps({"carved":len(hits),"suggestions":result["suggested_names"],"exact_sha_verified":(len(names)-1)*2,"allocated_prefix_only":2,"unreferenced_zeros":10752}))
        else:assert all(n.startswith("恢复_") for n in names)
    assert digest(source.read_bytes())==digest(image) and digest(scan.read_bytes())==state_hash
    state["hits"][0]["ext"]="exe"
    bad=work/"invalid.scan"
    bad.write_text(json.dumps(state),"utf8")
    cli("carve-export",source,bad,work,fail=True)
    plan=work/"loads.json"
    spec=dict(mib=16,noise=True,write_through=False,limit_mib=8,seconds=1,loads=[
        dict(mode="read",kib=64,queue=4,threads=1,random=False),
        dict(mode="write",kib=256,queue=4,threads=1,random=False),
        dict(mode="mixed",kib=4,queue=8,threads=2,random=True)])
    plan.write_text(json.dumps(spec),"utf8")
    before=set(work.iterdir())
    r=cli("speed-file",work,plan)
    assert 16<<20<r["written_bytes"]<=32<<20 and r["verified_bytes"]==16<<20
    assert len(r["rows"])==3 and r["plan"]==spec
    for row in r["rows"]:
        for mode in ["read","write"]:
            t=row[mode]
            assert t["operations"]*row["load"]["kib"]*1024==t["bytes"]
            assert t["operations"]>0 if row["load"]["mode"] in ("mixed",mode) else t["operations"]==0
            assert t["p95_us"]<=t["worst_us"] and t["min_mib_s"]<=t["max_mib_s"]
    spec["loads"][0]["threads"]=0;plan.write_text(json.dumps(spec),"utf8")
    cli("speed-file",work,plan,fail=True)
    assert before==set(work.iterdir()) and marker.read_text("utf8")=="untouched"
    print(json.dumps(dict(cli_calls=calls,temporary_verified=r["verified_bytes"],written=r["written_bytes"],unchanged=True)))
if __name__=="__main__":
    base=Path(os.environ["STRATA_TEST_IO"]).resolve(strict=True)
    with tempfile.TemporaryDirectory(dir=base) as folder:
        main(Path(sys.argv[1]).resolve(strict=True),Path(folder),Path(os.environ["STRATA_TEST_OFFICE"]),Path(os.environ["STRATA_TEST_POI"]))
