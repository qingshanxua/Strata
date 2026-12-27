"""Add live, fragmented, deleted and partially initialized entries to mkfs.exfat output."""
from pathlib import Path
from struct import pack_into,unpack_from
source=Path("images/exfat.img")
dst=Path("images/exfat-data.img")
assert source.is_file() and not dst.exists()
b=bytearray(source.read_bytes())
def u32(i):return unpack_from('<I',b,i)[0]
sector=1<<b[108]
cluster=sector<<b[109]
fat=u32(80)*sector
data=u32(88)*sector
addr=lambda c:data+(c-2)*cluster
root=addr(u32(96))
entries=[i for i in range(root,root+cluster,32) if b[i]==0x81]
bitmap=addr(u32(entries[0]+20))
nextslot=next(i for i in range(root,root+cluster,32) if not b[i])
def mark(c):
 b[bitmap+(c-2)//8]|=1<<((c-2)%8)
def csum(buf):
 x=0
 for byte in buf:
  x=(((x>>1)|((x&1)<<15))+byte)&65535
 return x
def add(name,content,clusters,*,fragmented=False,deleted=False,valid=None):
 global nextslot
 assert len(content)<=len(clusters)*cluster and len(content)>(len(clusters)-1)*cluster
 for j,c in enumerate(clusters):
  piece=content[j*cluster:(j+1)*cluster]
  b[addr(c):addr(c)+len(piece)]=piece
  if not deleted: mark(c)
  if fragmented:
   pack_into('<I',b,fat+c*4,clusters[j+1] if j+1<len(clusters) else 0xffffffff)
 names=name.encode('utf-16-le')
 n=(len(names)+29)//30
 slots=bytearray((2+n)*32)
 slots[0]=0x85;slots[1]=1+n;slots[4]=0x20
 slots[32]=0xc0;slots[33]=1 if fragmented else 3
 slots[35]=len(names)//2
 pack_into('<H',slots,36,csum(name.upper().encode('utf-16-le')))
 pack_into('<Q',slots,40,len(content) if valid is None else valid)
 pack_into('<I',slots,52,clusters[0])
 pack_into('<Q',slots,56,len(content))
 for j in range(n):
  off=64+j*32
  slots[off]=0xc1
  piece=names[j*30:(j+1)*30]
  slots[off+2:off+2+len(piece)]=piece
 pack_into('<H',slots,2,csum(slots[:2]+slots[4:]))
 if deleted:
  for j in range(0,len(slots),32):slots[j]&=127
 b[nextslot:nextslot+len(slots)]=slots
 nextslot+=len(slots)
pattern=Path("tree/pattern.bin").read_bytes()
n=(len(pattern)+cluster-1)//cluster
add('pattern.bin',pattern,list(range(20,20+n)))
add('碎片测试 fragmented.bin',pattern,list(range(100,100+n*2,2)),fragmented=True)
add('Gone Forever Long Filename.txt',Path('gone.txt').read_bytes(),[350],deleted=True)
add('uninitialized.bin',b'HEADSECRET',[351],valid=4)
with dst.open('xb') as f:f.write(b)
