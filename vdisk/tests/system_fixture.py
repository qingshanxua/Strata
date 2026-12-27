"""Optional Windows-style GPT layout test with real FAT32 and NTFS, no OS files.

The make step only creates a *new* test directory and regular files therein.
All tools operate on those files directly. No disk or partition is attached.
"""
from __future__ import annotations
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import uuid

MIB = 1 << 20
ESP = (1, 260)
MSR = (261, 16)
DATA = (277, 234)
TOTAL = 512 * MIB
NOTE = b"Strata virtual disk format test. No operating system included.\r\n"
TYPES = [
    'C12A7328-F81F-11D2-BA4B-00A0C93EC93B',
    'E3C9E316-0B5C-4DB8-817D-F92DF00215AE',
    'EBD0A0A2-B9E5-4433-87C0-68B6B72699C7',
]


def run(*args):
    return subprocess.run(args, check=True, capture_output=True).stdout


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def blank(path, size):
    with path.open('xb') as out:
        out.truncate(size)


def copy_bytes(inp, out, size):
    for _ in range(size):
        data=inp.read(MIB)
        if len(data)!=MIB:
            raise ValueError('Truncated fixture')
        if data.count(0)!=MIB:
            out.write(data)
        else:
            out.seek(MIB,1)


def make(root):
    root.mkdir(exist_ok=False)
    fixture=root/'system.raw'
    blank(fixture, TOTAL)
    args=['sgdisk','--clear']
    layout=[(ESP,'ef00','EFI system partition'),(MSR,'0c01','Microsoft reserved partition'),
            (DATA,'0700','Basic data partition')]
    for index, ((start,size),code,label) in enumerate(layout,1):
        args.extend([f'--new={index}:{start*2048}:{(start+size)*2048-1}',
                     f'--typecode={index}:{code}', f'--change-name={index}:{label}'])
    run(*args,fixture)
    note=root/'CHECK.TXT'
    with note.open('xb') as out:
        out.write(NOTE)
    esp=root/'esp.img'
    ntfs=root/'ntfs.img'
    blank(esp,ESP[1]*MIB)
    blank(ntfs,DATA[1]*MIB)
    run('mkfs.fat','--invariant','-F','32','-s','1','-S','512','-h',str(ESP[0]*2048),
        '-n','STRATAESP',esp)
    run('mcopy','-i',esp,note,'::CHECK.TXT')
    run('mkntfs','-F','-Q','-T','-s','512','-c','4096','-p',str(DATA[0]*2048),
        '-H','255','-S','63','-L','STRATANTFS',ntfs)
    run('ntfscp',ntfs,note,'/CHECK.TXT')
    with fixture.open('r+b') as stream:
        for (start,size),source in [(ESP,esp),(DATA,ntfs)]:
            stream.seek(start*MIB)
            with source.open('rb') as inp:
                copy_bytes(inp,stream,size)
    print('GPT/FAT32/MSR/NTFS fixture',TOTAL,'bytes, SHA256',digest(fixture),flush=True)


def verify(root):
    target=root/'system.vhdx'
    reference=root/'system.raw'
    result=root/'qemu-output'
    result.mkdir(exist_ok=False)
    recovered=result/'guest.raw'
    run('qemu-img','check','-f','vhdx',target)
    run('qemu-img','compare','-f','vhdx','-F','raw',target,reference)
    run('qemu-img','convert','-f','vhdx','-O','raw',target,recovered)
    if recovered.stat().st_size!=TOTAL or digest(reference)!=digest(recovered):
        raise ValueError('Guest capacity or SHA256 differs')
    check=run('sgdisk','--verify',recovered)
    print(check.decode(errors='replace').strip())
    table=json.loads(run('sfdisk','-J',recovered))['partitiontable']
    if table['label']!='gpt' or len(table['partitions'])!=3:
        raise ValueError('GPT partition count mismatch')
    for item,(start,size),kind in zip(table['partitions'],(ESP,MSR,DATA),TYPES):
        if item['start']!=start*2048 or item['size']!=size*2048 or uuid.UUID(item['type'])!=uuid.UUID(kind):
            raise ValueError('GPT partition type, start or length mismatch')
    esp=result/'esp.img'
    ntfs=result/'ntfs.img'
    with recovered.open('rb') as stream:
        stream.seek(MSR[0]*MIB)
        for _ in range(MSR[1]):
            if stream.read(MIB)!=bytes(MIB):
                raise ValueError('Unexpected data in MSR')
        for (start,size),dest in [(ESP,esp),(DATA,ntfs)]:
            stream.seek(start*MIB)
            with dest.open('xb') as out:
                copy_bytes(stream,out,size)
                out.truncate(size*MIB)
    run('fsck.fat','-n',esp)
    run('ntfsinfo','-m',ntfs)
    if run('mtype','-i',esp,'::CHECK.TXT').replace(b'\r\n',b'\n')!=NOTE.replace(b'\r\n',b'\n'):
        raise ValueError('FAT32 content differs')
    if run('ntfscat',ntfs,'/CHECK.TXT')!=NOTE:
        raise ValueError('NTFS content differs')
    print('QEMU, GPT, MSR, FAT32, NTFS file content OK, SHA256',digest(recovered),flush=True)


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('step',choices=['make','verify'])
    parser.add_argument('folder',type=Path)
    params=parser.parse_args()
    (make if params.step=='make' else verify)(params.folder.resolve())
