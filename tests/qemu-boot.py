"""Only for the synthetic samples from examples/firmware_samples.rs.
Run python3 tests/qemu-boot.py SAMPLES --firmware /usr/share/OVMF.
Supply --qemu and --data if QEMU is not installed into the system.
No networking, KVM, interactive display, host disks or persistent writes.
"""
from pathlib import Path
import argparse, hashlib, shutil, subprocess, tempfile, json
def sha(p):
    with p.open("rb") as stream:
        h=hashlib.sha256()
        for b in iter(lambda:stream.read(1<<20),b""):
            h.update(b)
        return h.hexdigest()
def run(args):
    src=args.samples.resolve(strict=True)
    items=[("bios", name+".img", "raw") for name in ("fdd","zip","hdd","rebuilt")]
    items+= [("uefi","esp.img","raw"),("uefi","uefi-media.img","raw"),("uefi","uefi.vhd","vpc"),("uefi","uefi.qcow2","qcow2")]
    for fmt in ["vmdk","vdi","vhdx"]:
        paths=list(src.glob("Strata-*/System."+fmt))
        if len(paths)!=1: raise RuntimeError("missing or ambiguous export "+fmt)
        items.append(("uefi",str(paths[0].relative_to(src)),fmt))
    items=[(*c,None,["OK"]) for c in items]
    if (src/"selection.img").exists():
        items+=[("uefi","selection.img","raw",v,marks) for (v,marks) in [
                ("priority.fd",["A1"]),("once.fd",["B2","A1"]),("reverse.fd",["B2"]),("remove.fd",["A1"])]]
    results=[]
    for mode,name,fmt,varset,markers in items:
        image=(src/name).resolve(strict=True)
        if not image.is_relative_to(src) or not image.is_file() or image.stat().st_size>(160<<20):
            raise RuntimeError("Unexpected input")
        before=sha(image)
        with tempfile.TemporaryDirectory(prefix="strata-test-") as path:
            directory=Path(path)
            args0=[args.qemu,"-machine","pc,accel=tcg","-cpu","max","-m","256M","-smp","1","-nodefaults",
                "-display","none","-nic","none","-monitor","none","-serial","none","-no-reboot",
                "-device","isa-debug-exit,iobase=0xf4,iosize=0x04","-debugcon","file:"+str(directory/"log"),"-global","isa-debugcon.iobase=0xe9"]
            if args.data:args0+=["-L",str(args.data.resolve(strict=True))]
            if mode=="uefi":
                fw=args.firmware.resolve(strict=True)
                source=(src/varset).resolve(strict=True) if varset else fw/"OVMF_VARS_4M.fd"
                if varset and (not source.is_relative_to(src) or not source.is_file() or source.stat().st_size>(16<<20)):
                    raise RuntimeError("Unexpected VARS file")
                shutil.copyfile(source,directory/"vars.fd")
                args0+=["-drive","if=pflash,format=raw,unit=0,readonly=on,file="+str(fw/"OVMF_CODE_4M.fd"),
                        "-drive","if=pflash,format=raw,unit=1,file="+str(directory/"vars.fd")]
            if name=="fdd.img":
                attach="if=floppy";order="a"
            elif name=="uefi-media.img":
                attach="id=stick,if=none";order="c"
                args0+=["-device","qemu-xhci","-device","usb-storage,drive=stick,bootindex=1,removable=on"]
            else:attach="if=ide";order="c"
            args0+=["-drive",attach+",format="+fmt+",snapshot=on,file="+str(image).replace(",",",,")]
            if name!="uefi-media.img":args0+=["-boot","order="+order]
            for cycle,expected in enumerate(markers,1):
                (directory/"log").unlink(missing_ok=True)
                try:
                    task=subprocess.run(args0,capture_output=True,timeout=40,stdin=subprocess.DEVNULL)
                    code=task.returncode
                    msg=task.stderr.decode(errors="replace")[-400:]
                except subprocess.TimeoutExpired:
                    code="timeout";msg=""
                log=(directory/"log").read_bytes() if (directory/"log").exists() else b""
                marker="STRATA-"+mode.upper()+"-"+expected
                ok=code==67 and marker.encode() in log and sha(image)==before
                row={"file":name,"vars":varset,"cycle":cycle,"observed":log[:48].decode(errors="replace"),"firmware":mode,"format":fmt,"exit":code,"marker":marker if marker.encode() in log else None,"message":msg,"ok":ok,"sha256":before}
                print(json.dumps(row),flush=True)
                results.append(ok)
    if not all(results):raise SystemExit(1)
    print(json.dumps({"passed":len(results)}))
if __name__=="__main__":
    c=argparse.ArgumentParser(description=__doc__)
    c.add_argument("samples",type=Path)
    c.add_argument("--qemu",default="qemu-system-x86_64")
    c.add_argument("--data",type=Path)
    c.add_argument("--firmware",type=Path,default=Path("/usr/share/OVMF"))
    run(c.parse_args())
