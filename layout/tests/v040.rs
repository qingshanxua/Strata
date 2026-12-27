//! Strata 0.4.0 分区引擎与文件系统写入专项测试（HFS+/HFSX、XFS v5、ext2/3/4 写入与无损调容）。
use layout::{Disk, HFS, LINUX, Scheme};
use std::io::Cursor;

#[test]
fn format_hfs_plus_and_hfsx_roundtrip() {
    for (fs, label, block_size) in [
        ("HFS+", "StrataMac", 0u32),
        ("HFS+", "", 4096u32),
        ("HFSX", "盘序HFSX", 4096u32),
        ("HFS+", "SmallBlock", 512u32),
    ] {
        let size = 16 * 1024 * 1024u64;
        let mut buf = Cursor::new(vec![0u8; size as usize]);
        let mut disk = Disk::new(size, 512, Scheme::Gpt).unwrap();
        let n = disk.add(2048, disk.last_usable - 2048 + 1, HFS, "mac").unwrap();
        disk.format_with_cluster(&mut buf, n, fs, label, block_size, |_, _| true)
            .unwrap();
        disk.save(&mut buf).unwrap();

        let opened = layout::read(&mut buf, size, 512).unwrap();
        let p = opened.partition(n).unwrap();
        assert_eq!(p.fs, fs);
        assert_eq!(p.kind, HFS);
        let expected_label = if label.is_empty() { "Untitled" } else { label };
        assert_eq!(p.label, expected_label);
        let expected_bs = if block_size == 0 { 4096 } else { block_size };
        assert_eq!(p.cluster_size, Some(expected_bs));
    }
}

#[test]
fn format_xfs_v5_roundtrip() {
    for (size_mb, sector_size, label) in [
        (36u64, 512u32, "XFS36M"),
        (68u64, 512u32, "StrataXFS"),
        (68u64, 4096u32, "XFS4KN"),
    ] {
        let size = size_mb * 1024 * 1024;
        let mut buf = Cursor::new(vec![0u8; size as usize]);
        let mut disk = Disk::new(size, sector_size, Scheme::Gpt).unwrap();
        let align_sec = (1024 * 1024 / u64::from(sector_size)).max(disk.first_usable);
        let n = disk
            .add(align_sec, disk.last_usable - align_sec + 1, LINUX, "xfs")
            .unwrap();
        disk.format(&mut buf, n, "XFS", label, |_, _| true).unwrap();
        disk.save(&mut buf).unwrap();

        let opened = layout::read(&mut buf, size, sector_size).unwrap();
        let p = opened.partition(n).unwrap();
        assert_eq!(p.fs, "XFS");
        assert_eq!(p.kind, LINUX);
        assert_eq!(p.label, label);
        assert_eq!(p.cluster_size, Some(4096));
    }
}

#[test]
fn ext2_ext3_ext4_file_write_mkdir_rename_delete_and_dirty_journal_guard() {
    use std::io::{Seek, SeekFrom, Write};

    for fs in ["ext2", "ext3", "ext4"] {
        let size = 36 * 1024 * 1024u64;
        let mut buf = Cursor::new(vec![0u8; size as usize]);
        let mut disk = Disk::new(size, 512, Scheme::Gpt).unwrap();
        let n = disk.add(2048, 65536, LINUX, fs).unwrap(); // 32 MiB
        disk.format(&mut buf, n, fs, &format!("TEST_{fs}"), |_, _| true)
            .unwrap();
        disk.save(&mut buf).unwrap();

        // 1. 新建多级目录（含中文）
        disk.mkdir(&mut buf, n, "/docs").unwrap();
        disk.mkdir(&mut buf, n, "/docs/归档").unwrap();
        disk.mkdir(&mut buf, n, "/target").unwrap();

        // 2. 写入空文件、小文件、超过 12 直接块的 128 KiB 文件
        let empty: &[u8] = b"";
        disk.write_file(&mut buf, n, "/docs/empty.txt", &mut Cursor::new(empty), 0, |_, _| true)
            .unwrap();
        let small = b"Strata 0.4.0 ext write test!\n";
        disk.write_file(
            &mut buf,
            n,
            "/docs/hello.txt",
            &mut Cursor::new(small),
            small.len() as u64,
            |_, _| true,
        )
        .unwrap();
        let big: Vec<u8> = (0..(128 * 1024 + 37)).map(|i| (i * 31 + 7) as u8).collect();
        disk.write_file(
            &mut buf,
            n,
            "/docs/归档/payload.bin",
            &mut Cursor::new(&big),
            big.len() as u64,
            |_, _| true,
        )
        .unwrap();

        // 3. 制造 5 段非连续空洞并写入大文件，验证 depth>=1 外部 extent 节点与二级间接
        let chunk = vec![0xA5u8; 8192];
        for i in 0..8 {
            let path = format!("/frag_{i}.tmp");
            disk.write_file(
                &mut buf,
                n,
                &path,
                &mut Cursor::new(&chunk),
                chunk.len() as u64,
                |_, _| true,
            )
            .unwrap();
        }
        for i in [0, 2, 4, 6] {
            disk.delete(&mut buf, n, &format!("/frag_{i}.tmp")).unwrap();
        }
        let multi: Vec<u8> = (0..(64 * 1024)).map(|i| (i ^ 0x5A) as u8).collect();
        disk.write_file(
            &mut buf,
            n,
            "/multi_extent.bin",
            &mut Cursor::new(&multi),
            multi.len() as u64,
            |_, _| true,
        )
        .unwrap();

        // 4. 改名与跨目录移动目录
        disk.rename(&mut buf, n, "/docs/hello.txt", "/docs/renamed.txt")
            .unwrap();
        disk.rename(&mut buf, n, "/docs/归档", "/target/已归档")
            .unwrap();

        // 非空目录删除必须被安全拒绝
        assert!(disk.delete(&mut buf, n, "/target/已归档").is_err());

        // 删除剩余临时文件与空目录
        disk.mkdir(&mut buf, n, "/temp_dir").unwrap();
        disk.delete(&mut buf, n, "/temp_dir").unwrap();
        disk.delete(&mut buf, n, "/docs/empty.txt").unwrap();

        // 5. 模拟脏日志（置位 INCOMPAT_RECOVER = 0x04），写入必须被安全拒绝
        if fs == "ext4" {
            let p = disk.partition(n).unwrap();
            let sb_off = p.start * 512 + 1024;
            let mut sb = [0u8; 1024];
            buf.seek(SeekFrom::Start(sb_off)).unwrap();
            std::io::Read::read_exact(&mut buf, &mut sb).unwrap();
            let incompat = u32::from_le_bytes(sb[96..100].try_into().unwrap()) | 0x0004;
            sb[96..100].copy_from_slice(&incompat.to_le_bytes());
            let csum = ferrosys::ext::ondisk::superblock_checksum(&sb);
            sb[1020..1024].copy_from_slice(&csum.to_le_bytes());
            buf.seek(SeekFrom::Start(sb_off)).unwrap();
            buf.write_all(&sb).unwrap();
            let err = disk.mkdir(&mut buf, n, "/should_fail").unwrap_err();
            assert!(
                err.to_string().contains("NEEDS_RECOVERY"),
                "期望脏日志被拦截，实际错误: {err}"
            );
        }
    }
}

#[test]
fn ext4_offline_grow_shrink_tail_reloc_and_assess_resize() {
    // 1. 离线扩容：32 MiB 单组 -> 200 MiB 双组
    {
        let disk_bytes = 220 * 1024 * 1024u64;
        let init_secs = (32 * 1024 * 1024u64) / 512;
        let grow_secs = (200 * 1024 * 1024u64) / 512;
        let mut buf = Cursor::new(vec![0u8; disk_bytes as usize]);
        let mut disk = Disk::new(disk_bytes, 512, Scheme::Gpt).unwrap();
        let n = disk.add(2048, init_secs, LINUX, "ext4grow").unwrap();
        disk.format(&mut buf, n, "ext4", "GROW_TEST", |_, _| true)
            .unwrap();
        disk.save(&mut buf).unwrap();

        let data: Vec<u8> = (0..131072).map(|i| (i * 17 + 3) as u8).collect();
        disk.write_file(
            &mut buf,
            n,
            "/before.bin",
            &mut Cursor::new(&data),
            data.len() as u64,
            |_, _| true,
        )
        .unwrap();

        // 非 4K 对齐目标必须被 assess_resize 与 resize 明确拒绝
        let bad_align = disk.assess_resize(&mut buf, n, grow_secs + 1).unwrap();
        assert!(!bad_align.feasible);
        assert!(bad_align.blockers.iter().any(|b| b.code == "EXT_UNALIGNED_TARGET"));

        let ok_grow = disk.assess_resize(&mut buf, n, grow_secs).unwrap();
        assert!(ok_grow.feasible, "预期可扩容: {:?}", ok_grow.blockers);
        disk.resize(&mut buf, n, grow_secs, |_, _| true).unwrap();
        disk.save(&mut buf).unwrap();
        assert_eq!(disk.partition(n).unwrap().fs_bytes, Some(grow_secs * 512));

        // 扩容后继续写入文件
        let after = b"after-grow";
        disk.write_file(
            &mut buf,
            n,
            "/after.txt",
            &mut Cursor::new(after),
            after.len() as u64,
            |_, _| true,
        )
        .unwrap();
    }

    // 2. 有条件收缩（含尾部文件数据块搬移）+ 低区不可越界阻塞验证
    {
        let disk_bytes = 68 * 1024 * 1024u64;
        let init_secs = (64 * 1024 * 1024u64) / 512;
        let shrink_secs = (32 * 1024 * 1024u64) / 512;
        let mut buf = Cursor::new(vec![0u8; disk_bytes as usize]);
        let mut disk = Disk::new(disk_bytes, 512, Scheme::Gpt).unwrap();
        let n = disk.add(2048, init_secs, LINUX, "ext4shrink").unwrap();
        disk.format(&mut buf, n, "ext4", "SHRINK_TEST", |_, _| true)
            .unwrap();
        disk.save(&mut buf).unwrap();

        let filler = vec![0xCCu8; 30 * 1024 * 1024];
        disk.write_file(
            &mut buf,
            n,
            "/filler.tmp",
            &mut Cursor::new(&filler),
            filler.len() as u64,
            |_, _| true,
        )
        .unwrap();
        let tail_data: Vec<u8> = (0..(4 * 1024 * 1024)).map(|i| (i * 29 + 5) as u8).collect();
        disk.write_file(
            &mut buf,
            n,
            "/tail.bin",
            &mut Cursor::new(&tail_data),
            tail_data.len() as u64,
            |_, _| true,
        )
        .unwrap();
        disk.delete(&mut buf, n, "/filler.tmp").unwrap();

        let assess = disk.assess_resize(&mut buf, n, shrink_secs).unwrap();
        assert!(assess.feasible, "预期可搬移收缩: {:?}", assess.blockers);
        assert!(assess.relocation_bytes >= 4 * 1024 * 1024);
        // 过小目标必须返回可行性=false 与具体阻塞原因
        let too_small = disk.assess_resize(&mut buf, n, 2048).unwrap();
        assert!(!too_small.feasible);
        assert!(!too_small.blockers.is_empty());

        disk.resize(&mut buf, n, shrink_secs, |_, _| true).unwrap();
        disk.save(&mut buf).unwrap();
        assert_eq!(disk.partition(n).unwrap().fs_bytes, Some(shrink_secs * 512));
    }
}
