"""Prepare one new lab image in userspace, without mounting anything in the OS."""
import ctypes as c, pathlib as p, stat, subprocess, shutil, sys
lib=c.CDLL('libntfs-3g.so.89',use_errno=True)
V=c.c_void_p; C=c.c_char_p; I=c.c_int
def fn(name,out,*args):
 f=getattr(lib,'ntfs_'+name); f.restype=out; f.argtypes=args; return f
open_image=fn("mount",V,C,c.c_ulong)
close_image=fn("umount",I,V,I)
get_inode=fn("pathname_to_inode",V,V,V,C)
close_inode=fn("inode_close",I,V)
create=fn("create",V,V,c.c_uint32,C,c.c_uint8,c.c_uint)
unlink=fn("delete",I,V,C,V,V,C,c.c_uint8)
src=p.Path("images/ntfs.img")
dst=p.Path("images/ntfs-delete.img")
if not src.is_file() or src.is_symlink():
 raise RuntimeError("regular test image required")
with src.open('rb') as source, dst.open('xb') as output:
 shutil.copyfileobj(source,output)
def open_vol():
 v=open_image(bytes(dst),0)
 assert v, c.get_errno()
 return v
def folder():
 v=open_vol()
 root=get_inode(v,None,b'/')
 assert root
 newdir=create(root,0,'sub'.encode('utf-16-le'),3,stat.S_IFDIR)
 assert newdir,c.get_errno()
 assert close_inode(newdir)==0
 assert close_inode(root)==0
 assert close_image(v,0)==0
folder()
for name,src in [('sub/notes.txt','tree/sub/readme.txt'),('sub/lost.bin','tree/pattern.bin'),('gone.txt','gone.txt')]:
 subprocess.run(['ntfscp',str(dst),src,'/'+name],check=True)
for parent,name in [('/sub','lost.bin'),('/','gone.txt')]:
 v=open_vol()
 path=(parent.rstrip('/')+'/'+name).encode()
 target=get_inode(v,None,path)
 directory=get_inode(v,None,parent.encode())
 assert target and directory
 assert unlink(v,path,target,directory,name.encode("utf-16-le"),len(name))==0,c.get_errno()
 assert close_image(v,0)==0
