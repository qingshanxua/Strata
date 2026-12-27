"""Verify recovery with Unicode and long paths on an isolated Windows fixture.
Usage: python tests/long-path.py target/release/strata-cli.exe practice.sdi
"""
import hashlib, json, os, shutil, subprocess, sys, tempfile
from pathlib import Path

def hash_file(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def check(cli,sample,root):
    assert root.is_dir() and not list(root.iterdir())
    items=["分区管理 资料导出 试验记录 "+str(i) for i in range(19)]
    nested=root.joinpath(*items)
    assert len(str(nested))>300
    extended=Path("\\\\?\\"+str(nested))
    extended.mkdir(parents=True)
    shutil.copyfile(sample,extended/"练习 镜像.sdi")
    trace=[]
    def run(*args,expected=0):
        r=subprocess.run([str(cli),*map(str,args)],capture_output=True,timeout=90,cwd=root,
            creationflags=getattr(subprocess,"CREATE_NO_WINDOW",0))
        assert r.returncode==expected,(r.returncode,r.stderr[-450:])
        trace.append(r.returncode)
        return json.loads(r.stdout) if r.stdout and not expected else None
    image=nested/"练习 镜像.sdi"
    payload="找回我.txt"
    actual=extended/payload
    text="STRATA RECOVERY • 2026\r\n这段文字来自示例卷的一条已删除记录。\r\n校验标记 5BD9-071E-87AF\r\n".encode()
    entries=run("list",image,2)["entries"]
    idx=next(x["index"] for x in entries if x["deleted"] and x["path"].endswith(payload))
    run("extract",image,2,idx,nested/payload)
    assert actual.read_bytes()==text
    run("extract",image,2,idx,nested/payload,expected=2)
    assert actual.read_bytes()==text
    run("backup",image,1,nested/"卷备份.sdi","--level","fast")
    result=run("verify",nested/"卷备份.sdi")
    assert len(result["sha256"])==64
    assert hash_file(sample)==hash_file(extended/image.name)
    print(json.dumps(dict(calls=len(trace),status="passed",unicode_length=len(str(image)),bytes=len(text),protected=True,sha256=hash_file(actual))))

if __name__=="__main__":
    if not __debug__ or os.name!="nt":raise RuntimeError("Requires Windows and enabled assertions")
    with tempfile.TemporaryDirectory(dir=".") as td:
        check(Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve(),Path(td).resolve())
