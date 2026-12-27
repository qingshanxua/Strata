"""Windows x64. Run in a directory for temporary data.
python tests/practice-network.py PATH_TO_PORTABLE_Strata.exe
Counts sockets owned by this program only. Does not retain addresses or unrelated rows.
Positive control binds two loopback sockets per family and immediately closes them.
Polling can miss short connections and cannot prove general offline behavior.
"""
import ctypes as c,struct,socket,subprocess,os,tempfile,time,sys,json,hashlib
from pathlib import Path
from contextlib import ExitStack
api=c.WinDLL("iphlpapi",use_last_error=True)
def table(name):
    f=getattr(api,name)
    f.argtypes=[c.c_void_p,c.POINTER(c.c_uint32),c.c_int,c.c_uint32,c.c_int,c.c_uint32]
    f.restype=c.c_uint32
    return f
tcp=table("GetExtendedTcpTable")
udp=table("GetExtendedUdpTable")
# For these OWNER_PID structures the last field is a DWORD with the PID.
kinds=[("tcp4",tcp,2,5,24),("tcp6",tcp,23,5,56),("udp4",udp,2,1,12),("udp6",udp,23,1,28)]
def count(pid,f,family,kind,stride):
    cap=65536
    for _ in range(5):
        buf=c.create_string_buffer(cap)
        length=c.c_uint32(cap)
        status=f(buf,c.byref(length),False,family,kind,0)
        if status==122:
            cap=length.value+8192
            if cap>16<<20:break
            continue
        if status:raise OSError(status,"IP Helper")
        n=struct.unpack_from("<I",buf)[0]
        if n*stride+4>cap:raise ValueError("truncated socket table")
        return sum(1 for i in range(n) if struct.unpack_from("<I",buf,(i+1)*stride)[0]==pid)
    raise ValueError("socket table changed too quickly")
def sample(pid):
    return {k:count(pid,*a) for k,*a in kinds}
def control():
    with ExitStack()as stack:
        for fam,ip in [(socket.AF_INET,"127.0.0.1"),(socket.AF_INET6,"::1")]:
            for typ in (socket.SOCK_STREAM,socket.SOCK_DGRAM):
                s=stack.enter_context(socket.socket(fam,typ))
                s.bind((ip,0))
                if typ==socket.SOCK_STREAM:s.listen(1)
        probed=sample(os.getpid())
        assert all(n>0 for n in probed.values()),"Positive control not detected"
    return sorted(probed)
def check(exe):
    assert exe.is_file()and (exe.parent/'practice.sdi').is_file()
    result={"sha256":hashlib.sha256(exe.read_bytes()).hexdigest(),"positive_control":control(),"sessions":[]}
    tests=[("overview",0,()),("thumbnails",2,("--panel","1")),("deleted",3,("--preview","找回我.txt")),("shortcuts",0,("--search","分区"))]
    with tempfile.TemporaryDirectory(dir='.')as base:
        for name,page,flags in tests:
            dest=Path(base).resolve()/(name+".png")
            args=[exe,"--snapshot",dest,"--practice","--page",str(page),*flags]
            p=subprocess.Popen(args,cwd=exe.parent,stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,creationflags=subprocess.CREATE_NO_WINDOW)
            maximum={k:0 for k,*a in kinds}
            start=time.monotonic()
            times=0
            try:
                while p.poll()is None and time.monotonic()-start<100:
                    reading=sample(p.pid)
                    times+=1
                    for k,v in reading.items():maximum[k]=max(maximum[k],v)
                    time.sleep(.025)
            finally:
                if p.poll()is None:p.terminate()
                p.wait(timeout=12)
            assert p.returncode==0 and dest.is_file() and dest.stat().st_size>30_000 and times>=3,(name,p.returncode,times)
            result["sessions"].append(dict(name=name,samples=times,elapsed_ms=round((time.monotonic()-start)*1000),max_counts=maximum))
    result["matched"]=sum(sum(v["max_counts"].values())for v in result["sessions"])
    print(json.dumps(result),flush=True)
if __name__=='__main__':
    if not __debug__:raise RuntimeError("Enable assertions")
    check(Path(sys.argv[1]).resolve())
