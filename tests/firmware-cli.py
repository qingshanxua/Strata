"""Exercise offline UEFI management against synthetic examples/firmware_samples outputs.
Usage: python tests/firmware-cli.py strata-cli.exe sample_directory OVMF_VARS_4M.fd
The source VARS must be a pristine, unused template with no existing Boot entries.
"""
from pathlib import Path
import json, hashlib, tempfile, sys, subprocess, os

def sha(p):
    h=hashlib.sha256()
    with p.open("rb") as rd:
        for data in iter(lambda:rd.read(1<<20),b""):
            h.update(data)
    return h.hexdigest()

def main(exe,folder,original):
    image=folder/"selection.img"
    assert original.is_file() and image.is_file()
    inputs=[original,image]+[folder/(stem+".fd") for stem in ("priority","once","reverse","remove")]
    before=[sha(p) for p in inputs]
    windows=Path(os.environ["SYSTEMROOT"])
    env=dict(os.environ,PATH=os.pathsep.join([str(windows/"System32"),str(windows)]))
    calls=0
    def run(*args,code=0):
        nonlocal calls
        r=subprocess.run([str(exe),*map(str,args)],env=env,stdin=subprocess.DEVNULL,capture_output=True,timeout=60,creationflags=subprocess.DETACHED_PROCESS)
        assert r.returncode==code,(args[0],r.returncode,r.stderr.decode("utf8","replace")[-300:])
        calls+=1
        return json.loads(r.stdout) if r.stdout else None
    with tempfile.TemporaryDirectory(prefix="vars-check-") as tmp:
        tmp=Path(tmp)
        a,b,c,d,e,u,v=[tmp/(x+".fd") for x in ("第一项","二","名称","次序","删除","未写出","截断")]
        assert run("uefi-list",original)["entries"]=={}
        assert run("uefi-add",original,image,1,"/EFI/BOOT/ONE.EFI","第一个",a)["order"]==[0]
        assert run("uefi-add",a,image,1,"/efi/boot/two.efi","Second",b)["order"]==[0,1]
        assert run("uefi-title",b,"0001","第二项",c)["entries"]["1"]["title"]=="第二项"
        m=run("uefi-set",c,"0001,0000","0000","7",d)
        assert m["order"]==[1,0] and m["timeout"]==7 and m["next"]==0 and m==run("uefi-list",d)
        m=run("uefi-remove",d,"0000",e)
        assert m["order"]==[1] and m["next"] is None and m["entries"]["1"]["file"].upper()==r"\EFI\BOOT\TWO.EFI"
        for reason,index,path in [("invalid partition",2,"/EFI/BOOT/ONE.EFI"),("missing file",1,"/NONE.EFI"),("traversal",1,"/../ONE.EFI")]:
            run("uefi-add",e,image,index,path,reason,u,code=2)
            assert not u.exists()
        for bad in ["0000,0000","1234","a"]:
            run("uefi-set",c,bad,"-","0",u,code=2)
            assert not u.exists()
        run("uefi-remove",e,"0000",u,code=2)
        assert not u.exists()
        run("uefi-title",e,"0001","覆盖",a,code=2)
        assert run("uefi-list",a)["entries"]["0"]["title"]=="第一个"
        v.write_bytes(original.read_bytes()[:1234])
        run("uefi-list",v,code=2)
        for path,order,n in zip(inputs[2:],[[0,1],[0,1],[1,0],[0]],[None,1,None,None]):
            view=run("uefi-list",path)
            assert view["order"]==order and view["next"]==n
    assert before==[sha(p) for p in inputs]
    print(json.dumps({"status":"passed","calls":calls,"unmodified_sources":len(before)}))
if __name__=="__main__":
    main(*(Path(v).resolve(strict=True) for v in sys.argv[1:]))
