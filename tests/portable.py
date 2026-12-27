"""End-to-end, offline verification. Work only in a disposable, empty subdirectory.
Usage on Windows: python tests/portable.py target/release/strata-cli.exe [practice.sdi]
"""
import json, sys, subprocess, tempfile, hashlib, os, shutil, time
from pathlib import Path

def sha(path):
    with path.open("rb") as stream:
        result = hashlib.sha256()
        for block in iter(lambda: stream.read(2**20), b""):
            result.update(block)
        return result.hexdigest().upper()

def exercise(app, root, example=None):
    assert root.is_dir() and not list(root.iterdir())
    assert app.is_file()
    # Exercise the standalone exe without Rust, external Unix utilities or development DLLs.
    target = root / "盘序 命令行.exe"
    shutil.copyfile(app, target)
    env = os.environ.copy()
    windows=os.environ["SYSTEMROOT"]
    env["PATH"] = os.pathsep.join([str(Path(windows) / "System32"),windows])
    env.update(TMP=str(root), TEMP=str(root))
    trace=[]
    def run(*args, code=0):
        start=time.monotonic()
        task=subprocess.run([str(target),*map(str,args)],cwd=root,env=env,capture_output=True,timeout=360,creationflags=subprocess.DETACHED_PROCESS)
        assert task.returncode==code, (args,task.returncode,task.stderr.decode("utf-8","replace")[-600:])
        info={"operation":args[0],"exit":task.returncode,"seconds":round(time.monotonic()-start,3)}
        trace.append(info)
        print(json.dumps(info),flush=True)
        return json.loads(task.stdout) if task.stdout else None
    sample=root/"中文 练习盘.sdi"
    if example:
        shutil.copyfile(example, sample)
    else:
        run("sample",sample)
    original=sha(sample)
    assert run("--version")=={"name":"Strata","version":"0.4.0"}
    meta=run("inspect",sample)
    assert meta["table"]=="GPT" and not meta["warnings"] and meta["bytes"]==256<<20
    assert [a["fs"] for a in meta["partitions"]]==["FAT16","NTFS","exFAT"]
    assert [a["label"] for a in meta["partitions"]]==["WORK","NOTES","ARCHIVE"]
    digest=run("verify",sample)["sha256"]
    for index, filename in enumerate(["山间日落.png","找回我.txt","资料.zip"],1):
        entries=run("list",sample,index)["entries"]
        item=next(x for x in entries if x["path"].endswith(filename))
        assert item["deleted"]==(index==2) and item["readable"]
        target_file=root/filename
        report=run("extract",sample,index,item["index"],target_file)
        assert report["bytes"]==target_file.stat().st_size==item["bytes"]
    assert (root/"山间日落.png").read_bytes().startswith(b"\x89PNG\r\n\x1a\n")
    lost="STRATA RECOVERY • 2026\r\n这段文字来自示例卷的一条已删除记录。\r\n校验标记 5BD9-071E-87AF\r\n".encode()
    assert (root/"找回我.txt").read_bytes()==lost
    import zipfile
    with zipfile.ZipFile(root/"资料.zip") as z:
        assert '欢迎使用盘序'.encode() in z.read("Notes.txt")
    index_file=root/"扫描记录.nscan"
    first=run("ntfs-index",sample,2,index_file)
    resumed=run("load-index",sample,2,index_file)
    assert first["catalog_sha256"]==resumed["catalog_sha256"] and first["entries"]==resumed["entries"]
    assert any(r["deleted"] and r["readable"] and r["path"].endswith("找回我.txt") for r in resumed["entries"])
    assert lost not in index_file.read_bytes()
    run("load-index",sample,1,index_file,code=2)
    incoming=root/"导入材料"
    (incoming/"空目录").mkdir(parents=True)
    (incoming/"子目录").mkdir()
    (incoming/"子目录"/"说明书.txt").write_bytes(lost)
    dest=root/"目录已导入.img"
    run("import-dir",sample,3,incoming,"/演示",dest)
    disk_items=run("list",dest,3)["entries"]
    assert any(r["path"].endswith("/演示/空目录") and r["directory"] for r in disk_items)
    check=next(r for r in disk_items if r["path"].endswith("/演示/子目录/说明书.txt"))
    run("extract",dest,3,check["index"],root/"说明书导出.txt")
    assert (root/"说明书导出.txt").read_bytes()==lost
    tree=run("tree-export",dest,3,root)
    copied=Path(tree["folder"])
    assert tree["saved"]==sum(p.is_file() for p in copied.rglob("*"))
    assert tree["directories"]==sum(p.is_dir() for p in copied.rglob("*"))>=3
    assert tree["failed"]==0 and not tree["cancelled"] and not tree["errors"]
    assert (copied/"演示/空目录").is_dir() and (copied/"演示/子目录/说明书.txt").read_bytes()==lost
    # Two source generations plus an unchanged third. Extract old and new,
    # resize a data disk, replace one volume on a copy, and test rollback.
    store=root/"历史目录"
    store.mkdir()
    h1=run("history-add",sample,3,store,"第一份")
    h2=run("history-add",dest,3,store,"新增资料")
    h3=run("history-add",dest,3,store,"无变化")
    assert h1["files"]>=1 and h2["added"]==len(lost) and h3["packed"]==0
    assert [p["id"] for p in run("history-list",store)]==[h3["id"],h2["id"],h1["id"]]
    diff=run("history-compare",store,h1["id"],h2["id"])
    assert sorted(diff["added"])==sorted(["/演示","/演示/子目录","/演示/子目录/说明书.txt","/演示/空目录"]) and not diff["removed"] and not diff["changed"]
    assert run("history-compare",store,h2["id"],h3["id"])==dict(changed=[],removed=[],added=[])
    assert run("history-verify",store,h2["id"])["complete"]
    files=run("history-files",store,h2["id"])
    assert any(r["path"]=="/演示/空目录" and r["dir"] for r in files)
    member=next(r for r in files if r["path"]=="/演示/子目录/说明书.txt")
    assert member["sha256"]==hashlib.sha256(lost).hexdigest().upper()
    chosen=root/"历史内容.txt"
    run("history-get",store,h2["id"],member["path"],chosen)
    assert chosen.read_bytes()==lost
    run("history-get",store,h2["id"],member["path"],chosen,code=2)
    run("history-get",store,h1["id"],member["path"],root/"missing",code=2)
    run("history-get",store,h2["id"],"../test",root/"missing",code=2)
    run("history-files",store,"../test",code=2)
    out_tree=root/"还原文件夹"
    run("history-export",store,h2["id"],out_tree)
    assert (out_tree/"演示/子目录/说明书.txt").read_bytes()==lost and (out_tree/"演示/空目录").is_dir()
    run("history-export",store,h1["id"],out_tree,code=2)
    small_img=root/"小盘.img"
    run("history-image",store,h2["id"],32,"NTFS",small_img)
    desc=run("inspect",small_img)
    assert desc["bytes"]==32<<20 and desc["table"]=="GPT" and desc["partitions"][0]["fs"]=="NTFS" and not desc["warnings"]
    assert run("history-add",small_img,1,store,"跨卷校验")["packed"]==0
    ntboot=run("boot-check",small_img,1)
    part=desc["partitions"][0]
    assert ntboot["identical"] and not ntboot["issues"] and ntboot["ntfs_gap"] is None
    assert ntboot["backup_lba"]==(part["start"]+part["bytes"])//512-1
    run("ntfs-align",small_img,1,root/"already.img",code=2)
    assert not (root/"already.img").exists()
    # Synthetic old layout. Extend this test GPT's partition by seven blank
    # sectors without modifying either of the consistent NTFS boot records.
    import zlib
    old=root/"old-nt.img"
    length=30*2048
    run("resize",small_img,1,length,old)
    with old.open("r+b") as img:
        for off in [512,old.stat().st_size-512]:
            img.seek(off)
            h=bytearray(img.read(512))
            assert h[:8]==b"EFI PART"
            at=int.from_bytes(h[72:80],"little")*512
            size=int.from_bytes(h[80:84],"little")*int.from_bytes(h[84:88],"little")
            assert 128<=size<=16384
            img.seek(at)
            data=bytearray(img.read(size))
            end=int.from_bytes(data[40:48],"little")
            assert end==2048+length-1
            data[40:48]=(end+7).to_bytes(8,"little")
            img.seek(at)
            img.write(data)
            h[88:92]=zlib.crc32(data).to_bytes(4,"little")
            h[16:20]=bytes(4)
            h[16:20]=zlib.crc32(h[:int.from_bytes(h[12:16],"little")]).to_bytes(4,"little")
            img.seek(off)
            img.write(h)
        img.seek((end+1)*512)
        img.write(bytes(7*512))
    before=sha(old)
    bad=run("boot-check",old,1)
    assert bad["ntfs_gap"]==7 and bad["identical"] and bad["issues"]
    aligned=root/"corrected.img"
    run("ntfs-align",old,1,aligned)
    assert sha(old)==before
    good=run("boot-check",aligned,1)
    assert good["ntfs_gap"] is None and not good["issues"] and good["backup_lba"]==bad["backup_lba"]+7
    test=next(r for r in run("list",aligned,1)["entries"] if r["path"]==member["path"])
    run("extract",aligned,1,test["index"],root/"aligned.txt")
    assert (root/"aligned.txt").read_bytes()==lost
    with old.open("r+b") as img:
        img.seek((end+2)*512)
        img.write(b"nonzero")
    refuse=root/"preserved.img"
    run("ntfs-align",old,1,refuse,code=2)
    assert not refuse.exists()
    bigger=root/"新大盘.img"
    run("history-image",store,h2["id"],128,"FAT32",bigger)
    check=next(r for r in run("list",bigger,1)["entries"] if r["path"]==member["path"])
    run("extract",bigger,1,check["index"],root/"新大盘说明书.txt")
    assert (root/"新大盘说明书.txt").read_bytes()==lost
    # Temporarily view damaged primary boot areas. Do not repair the sources.
    for vol,n,tag in [(small_img,1,"NTFS"),(bigger,1,"FAT32"),(dest,3,"exFAT")]:
        broken=root/("损坏-"+tag+".img")
        shutil.copyfile(vol,broken)
        layout=run("boot-check",broken,n)
        first=layout["primary_lba"]*512
        width=layout["count"]*512
        with broken.open("r+b") as f:
            f.seek(first)
            head=f.read(512)
            assert 0<width<=12*512
            if tag=="NTFS":
                record=first+int.from_bytes(head[48:56],"little")*head[13]*512
                f.seek(record)
                assert f.read(4)==b"FILE"
                f.seek(record)
                f.write(bytes(1024))
            f.seek(first)
            f.write(bytes(width))
        prev=sha(broken)
        seen=run("smart-list",broken,n)
        assert "备用" in seen["source"] and seen["warnings"]
        doc=next(r for r in seen["entries"] if r["path"]==member["path"])
        assert doc["readable"] and not doc["deleted"]
        run("smart-get",broken,n,doc["index"],root/(tag+"-recovered.txt"))
        assert (root/(tag+"-recovered.txt")).read_bytes()==lost
        pack=run("smart-export",broken,n,root)
        assert pack["saved"]>=2 and pack["failed"]==0
        assert any(p.read_bytes()==lost for p in Path(pack["folder"]).rglob("*.txt"))
        assert sha(broken)==prev
        with broken.open("r+b") as f:
            f.seek(layout["backup_lba"]*512)
            f.write(bytes(width))
        run("smart-list",broken,n,code=2)
    hcopy=root/"分区还原.img"
    run("history-restore",store,h2["id"],sample,1,"NTFS",hcopy)
    assert run("hash",hcopy,2)==run("hash",sample,2)
    assert run("hash",hcopy,3)==run("hash",sample,3)
    assert run("inspect",hcopy)["partitions"][0]["fs"]=="NTFS"
    run("history-image",store,h2["id"],4,"NTFS",root/"invalid.img",code=2)
    run("history-restore",store,h2["id"],sample,100,"NTFS",root/"invalid.img",code=2)
    key=member["sha256"]
    objpath=store/"StrataHistory"/"blocks"/key[:2]/(key+".sfb")
    untouched=objpath.read_bytes()
    objpath.write_bytes(b"\0failure")
    run("history-verify",store,h2["id"],code=2)
    assert run("history-verify",store,h1["id"])["complete"]
    run("history-export",store,h2["id"],root/"bad-folder",code=2)
    run("history-image",store,h2["id"],32,"NTFS",root/"invalid.img",code=2)
    run("history-add",dest,3,store,"勿发布坏点",code=2)
    assert not (root/"bad-folder").exists() and not (root/"invalid.img").exists()
    assert not list(root.glob(".restore-*")) and not (root/"missing").exists()
    assert len(run("history-list",store))==4
    objpath.write_bytes(untouched)
    assert run("history-verify",store,h2["id"])["complete"]
    control=store/"StrataHistory"/"points"/(h3["id"]+".sfp")
    control.write_bytes(control.read_bytes()+b"\n")
    run("history-files",store,h3["id"],code=2)
    run("history-list",store,code=2)
    partial=run("history-index",store)
    assert len(partial["valid"])==3 and len(partial["errors"])==1 and h3["id"] in partial["errors"][0]
    assert run("history-verify",store,h2["id"])["complete"]
    saved=run("recover",sample,2,root)
    assert saved["saved"]>=1 and saved["failed"]==0 and any(p.read_bytes()==lost for p in Path(saved["folder"]).rglob("*.txt"))
    html=root/"目录.html"
    run("html",sample,1,html)
    assert "山间日落.png" in html.read_text(encoding="utf8")
    carved=root/"进度.json"
    info=run("carve",sample,1,carved)
    assert info["hits"]>=2 and info["complete"]
    out=run("carve-export",sample,carved,root)
    assert any(sha(p)==sha(root/"山间日落.png") for p in Path(out["folder"]).rglob("*.png"))
    assert any(p.read_bytes().startswith(b"%PDF-") for p in Path(out["folder"]).rglob("*.pdf"))
    filtered=root/"单一文档类型.json"
    only=run("carve",sample,1,filtered,"--types",".PDF，pdf")
    filtered_info=json.loads(filtered.read_text(encoding="utf8"))
    assert only["complete"] and only["hits"]>=1 and {h["ext"] for h in filtered_info["hits"]}=={"pdf"}
    bad_types=root/"错误类型.json"
    run("carve",sample,1,bad_types,"--types","txtunknown",code=2)
    assert not bad_types.exists()
    session=root/"断点.srs"
    acquired=run("rescue-start",sample,0,session)
    assert acquired["missing"]==0 and acquired["complete"] and acquired["segments"]==4
    assert run("rescue-info",session)["ready"]==4
    assert run("rescue-resume",sample,0,session)["newly_read"]==0
    assert run("rescue-retry",sample,0,session)["newly_read"]==0
    run("rescue-resume",sample,3,session,code=2)
    assert run("verify",session)["sha256"]==digest
    assert run("compare",sample,session)["equal"]
    csv=root/"损坏区域.csv"
    run("rescue-csv",session,csv)
    assert len(csv.read_text("utf-8-sig").splitlines())==1
    raw=root/"裸盘.img"
    clone=run("clone",sample,0,raw)
    assert clone["verified"] and clone["sha256"]==sha(raw)==digest
    run("clone",sample,0,raw,code=2)
    assert sha(raw)==digest
    run("patch",sample,256<<20,"AA",root/"失败.img",code=2)
    assert not (root/"失败.img").exists()
    pt=root/"分区表.pt"
    run("table-save",sample,pt)
    patched=root/"字节副本.img"
    run("patch",sample,0,"ABCD",patched)
    cmp=run("compare",raw,patched,code=3)
    assert not cmp["equal"] and cmp["differences_bytes"]==2
    restored=root/"还原表.img"
    run("table-restore",patched,pt,restored)
    assert sha(restored)==digest
    diff=root/"差分.sdi"
    ref=run("backup",patched,0,diff,"--base",raw)
    assert ref["inherited_blocks"]>=1
    run("verify",diff,code=2)
    run("verify",diff,"--base",patched,code=2)
    assert run("verify",diff,"--base",raw)["sha256"]==sha(patched)
    edited=root/"改名.img"
    assert run("label",sample,1,"EXPORT",edited)["partitions"][0]["label"]=="EXPORT"
    assert run("inspect",sample)["partitions"][0]["label"]=="WORK"
    saved_part=root/"第一分区.sdi"
    assert run("backup",sample,1,saved_part)["bytes"]==meta["partitions"][0]["bytes"]
    restored_part=root/"恢复分区.img"
    run("restore-to",edited,1,saved_part,restored_part)
    assert sha(restored_part)==digest
    assert run("inspect",edited)["partitions"][0]["label"]=="EXPORT"
    wrong=root/"应当回滚.img"
    run("restore-to",edited,2,saved_part,wrong,code=2)
    assert not wrong.exists()
    run("restore-to",edited,0,diff,wrong,"--base",patched,code=2)
    assert not wrong.exists()
    restored_diff=root/"恢复差分.img"
    run("restore-to",edited,0,diff,restored_diff,"--base",raw)
    assert sha(restored_diff)==sha(patched)
    # A compressed reference and its exact raw equivalent must interoperate.
    sdi_diff=root/"差异 直接引用.sdi"
    scaled=run("backup",patched,0,sdi_diff,"--base",sample,"--level","fast")
    assert scaled["verified"] and sha(sdi_diff)==sha(diff) and scaled["inherited_blocks"]>0
    assert run("verify",sdi_diff,"--base",sample)["sha256"]==sha(patched)
    assert run("verify",sdi_diff,"--base",raw)["sha256"]==sha(patched)
    run("restore-to",sample,0,sdi_diff,root/"直接还原.img","--base",sample)
    assert sha(root/"直接还原.img")==sha(patched)
    assert run("list",sdi_diff,2,"--base",sample)["entries"]
    for options in [("--base",sdi_diff),("--level","invalid"),("--level","fast","--level","store"),("--allocated","--allocated"),("--allocated",)]:
        run("backup",sample,0,root/"拒绝创建.sdi",*options,code=2)
        assert not (root/"拒绝创建.sdi").exists()
    for n,lv in enumerate(["balanced","dense","store"],1):
        out=root/f"已用-{n}.sdi"
        summary=run("backup",sample,n,out,"--allocated","--level",lv)
        assert summary["verified"] and summary["skipped_free_bytes"]>0
        assert summary["bytes"]==meta["partitions"][n-1]["bytes"]
        assert run("verify",out)["sha256"]==summary["sha256"]
        if lv=="store":
            assert summary["compressed_blocks"]==0
    kept=root/"已用簇回写.img"
    run("restore-to",edited,1,root/"已用-1.sdi",kept)
    item=next(r for r in run("list",kept,1)["entries"] if r["path"].endswith("山间日落.png"))
    run("extract",kept,1,item["index"],root/"已用簇.png")
    assert sha(root/"已用簇.png")==sha(root/"山间日落.png")
    pair=root/"双分区.img"
    original_layout=run("create",pair,96,"GPT",2,"NTFS")["partitions"]
    assert len(original_layout)==2 and all(p["fs"]=="NTFS" for p in original_layout)
    augmented=root/"右侧已导入.img"
    run("import-dir",pair,2,incoming,"/演示",augmented)
    pair_hash=sha(augmented)
    joined=root/"合并.img"
    merged=run("merge",augmented,1,2,"归档",joined)
    assert len(merged["partitions"])==1 and merged["partitions"][0]["fs"]=="NTFS"
    run("merge",augmented,2,1,"归档",root/"反向合并.img",code=2)
    run("merge",sample,1,2,"跨格式",root/"跨类.img",code=2)
    assert not (root/"反向合并.img").exists() and not (root/"跨类.img").exists()
    assert sha(augmented)==pair_hash
    shrunk=root/"缩小.img"
    assert run("resize",joined,1,64*2048,shrunk)["partitions"][0]["bytes"]==64<<20
    grown=root/"扩大.img"
    assert run("resize",shrunk,1,80*2048,grown)["partitions"][0]["bytes"]==80<<20
    run("resize",shrunk,1,128*2048,root/"越界.img",code=2)
    assert not (root/"越界.img").exists()
    for i,variant in enumerate((joined,shrunk,grown)):
        items=run("list",variant,1)["entries"]
        assert any(v["path"].endswith("/归档/演示/空目录") and v["directory"] for v in items)
        row=next(v for v in items if v["path"].endswith("/归档/演示/子目录/说明书.txt"))
        dest=root/f"核对-{i}.txt"
        run("extract",variant,1,row["index"],dest)
        assert dest.read_bytes()==lost
    full_disk=root/"测试.img"
    assert run("create",full_disk,64,"GPT",1,"FAT16")["partitions"][0]["fs"]=="FAT16"
    formats=["vhd","vhdx","vdi","qcow2","vmdk","hdd"]
    for fmt in formats:
        other=root/("转换."+fmt)
        assert run("convert",full_disk,fmt,other)["bytes"]==64<<20
        assert run("compare",full_disk,other)["equal"]
    group=run("usb-images",root,"64","2","GPT","NTFS","TEST","512")
    for i, node in enumerate(group["paths"],1):
        disk=run("inspect",node)
        assert disk["table"]=="GPT" and disk["bytes"]==64<<20 and disk["sector"]==512
        assert len(disk["partitions"])==1 and disk["partitions"][0]["label"]==f"TEST{i:02}"
    assert len(group["paths"])==2
    run("usb-images",root,"64","33","GPT","NTFS","TEST","512",code=2)
    run("boot-menu",sample,code=2)
    assert sha(sample)==original and sha(raw)==digest
    assert not list(root.rglob(".strata-*.part"))
    print(json.dumps({"status":"passed","calls":len(trace),"archive_sha256":original,"logical_sha256":digest,"deleted_record_byte_count":len(lost),"deleted_record_sha256":hashlib.sha256(lost).hexdigest(),"converted_formats":formats}),flush=True)

if __name__=="__main__":
    if not __debug__:
        raise RuntimeError("Run without -O to enable assertions")
    exe=Path(sys.argv[1]).resolve()
    sample=Path(sys.argv[2]).resolve() if len(sys.argv)>2 else None
    with tempfile.TemporaryDirectory(prefix="strata-qa-",dir=".") as name:
        exercise(exe,Path(name).resolve(),sample)
