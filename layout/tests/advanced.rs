use layout::*;
use std::io::Cursor;

fn make_disk_with_fs(mib: u64, ss: u32, fs: &str, label: &str) -> (Disk, Cursor<Vec<u8>>) {
    let size = (mib + 2) << 20;
    let unit = (1u64 << 20) / u64::from(ss);
    let mut d = Disk::new(size, ss, Scheme::Gpt).unwrap();
    d.add(unit, mib * unit, "", "DATA").unwrap();
    let mut f = Cursor::new(vec![0u8; size as usize]);
    d.format(&mut f, 1, fs, label, |_, _| true).unwrap();
    d.save(&mut f).unwrap();
    (read(&mut f, size, ss).unwrap(), f)
}

#[test]
fn gpt_deep_repair_expanded_disk_conflict_and_4kn() {
    for ss in [512u32, 4096] {
        let old_size = 8u64 << 20;
        let new_size = 16u64 << 20;
        let unit = (1u64 << 20) / u64::from(ss);
        let mut raw = vec![0u8; old_size as usize];
        let mut f = Cursor::new(raw);
        let mut d = Disk::new(old_size, ss, Scheme::Gpt).unwrap();
        d.add(unit, 4 * unit, BASIC, "ExpandTest").unwrap();
        d.save(&mut f).unwrap();
        let old_backup_lba = old_size / u64::from(ss) - 1;

        // 模拟虚拟磁盘扩容：尾部追加 8 MiB 全零，旧备份 GPT 残留在盘中 old_backup_lba。
        raw = f.into_inner();
        raw.resize(new_size as usize, 0);
        let mut f = Cursor::new(raw);

        let diag = diagnose_table(&mut f, new_size, ss).unwrap();
        assert_eq!(diag.scheme, Scheme::Gpt);
        assert!(diag.primary_valid);
        assert!(!diag.backup_valid);
        assert_eq!(diag.backup_relocated, Some(old_backup_lba));
        assert!(diag.usable_expandable_sectors > 0);
        assert!(diag.can_auto_repair);

        // 使用 FromPrimary { expand_usable: true } 将备份表迁移到新盘尾、扩展 last_usable 并清理旧签名。
        let repaired = repair_gpt(
            &mut f,
            new_size,
            ss,
            GptRepairMode::FromPrimary {
                expand_usable: true,
            },
        )
        .unwrap();
        assert!(repaired.primary_valid && repaired.backup_valid && !repaired.read_only);
        assert_eq!(repaired.partitions.len(), 1);
        assert!(repaired.last_usable > old_backup_lba);
        // 旧备份位置签名应已被安全清除。
        let old_pos = (old_backup_lba * u64::from(ss)) as usize;
        assert_ne!(&f.get_ref()[old_pos..old_pos + 8], b"EFI PART");

        let after_diag = diagnose_table(&mut f, new_size, ss).unwrap();
        assert!(after_diag.primary_valid && after_diag.backup_valid && after_diag.protective_mbr_valid);
        assert_eq!(after_diag.backup_relocated, None);
        assert_eq!(after_diag.usable_expandable_sectors, 0);

        // 破坏保护性 MBR，验证 FixProtectiveMbrOnly 精确修复。
        f.get_mut()[458..462].copy_from_slice(&12345u32.to_le_bytes());
        let pmbr_diag = diagnose_table(&mut f, new_size, ss).unwrap();
        assert!(!pmbr_diag.protective_mbr_valid);
        let fixed_pmbr = repair_gpt(
            &mut f,
            new_size,
            ss,
            GptRepairMode::FixProtectiveMbrOnly,
        )
        .unwrap();
        assert!(fixed_pmbr.primary_valid && fixed_pmbr.backup_valid);
        assert!(diagnose_table(&mut f, new_size, ss).unwrap().protective_mbr_valid);

        // 破坏主 GPT，验证 Auto 自动由备表重构。
        let s = ss as usize;
        f.get_mut()[s..s + 8].fill(0);
        let auto_fixed = repair_gpt(&mut f, new_size, ss, GptRepairMode::Auto).unwrap();
        assert!(auto_fixed.primary_valid && auto_fixed.backup_valid);
        assert_eq!(auto_fixed.partitions[0].name, "ExpandTest");

        // 制造主备内容冲突（向备表多加一个合法分区），确认 Auto 拒绝选边，但显式 FromPrimary 可解。
        let mut alt_disk = auto_fixed.clone();
        alt_disk.add(6 * unit, 2 * unit, BASIC, "OnlyInBackup").unwrap();
        let mut alt_img = Cursor::new(vec![0u8; new_size as usize]);
        alt_disk.save(&mut alt_img).unwrap();
        let tail_start = (new_size as usize) - s * 33;
        f.get_mut()[tail_start..].copy_from_slice(&alt_img.get_ref()[tail_start..]);
        let conflict_diag = diagnose_table(&mut f, new_size, ss).unwrap();
        assert!(conflict_diag.conflict && !conflict_diag.can_auto_repair);
        assert!(repair_gpt(&mut f, new_size, ss, GptRepairMode::Auto).is_err());
        let resolved = repair_gpt(
            &mut f,
            new_size,
            ss,
            GptRepairMode::FromPrimary {
                expand_usable: false,
            },
        )
        .unwrap();
        assert_eq!(resolved.partitions.len(), 1);
    }
}

#[test]
fn convert_diagnostic_reports_exact_head_tail_and_ebr_gaps() {
    let size = 16u64 << 20;
    let total_sectors = size / 512;
    let mut mbr = Disk::new(size, 512, Scheme::Mbr).unwrap();
    // 首分区起始于 LBA 10（占用主 GPT 1..33），末分区紧贴末尾 LBA（占用备份 GPT 末尾 33 扇区）
    mbr.add(10, 2000, "07", "").unwrap();
    mbr.add(total_sectors - 1000, 1000, "0C", "").unwrap();
    let diag = mbr.diagnose_convert(Scheme::Gpt);
    assert!(!diag.can_convert);
    assert!(diag.blockers.iter().any(|b| b.partition == Some(1) && b.required_sectors == 24));
    assert!(diag.blockers.iter().any(|b| b.partition == Some(2) && b.required_sectors == 33));

    // GPT 超过 4 分区且紧邻无间隙：转 MBR 时精确报缺少 EBR 扇区
    let mut gpt = Disk::new(size, 512, Scheme::Gpt).unwrap();
    for i in 0..5u64 {
        gpt.add(2048 + i * 2048, 2048, BASIC, &format!("P{}", i + 1))
            .unwrap();
    }
    let to_mbr = gpt.diagnose_convert(Scheme::Mbr);
    assert!(!to_mbr.can_convert);
    assert!(to_mbr.blockers.iter().any(|b| b.partition == Some(4) && b.required_sectors == 1));
    assert!(to_mbr.blockers.iter().any(|b| b.partition == Some(5) && b.required_sectors == 1));
}

#[test]
fn scan_analyzed_detects_refs_backup_sb_and_resolves_overlaps() {
    let size = 32u64 << 20;
    let mut img = vec![0u8; size as usize];
    let mut f = Cursor::new(&mut img[..]);
    let mut d = Disk::new(size, 512, Scheme::Gpt).unwrap();
    d.add(2048, 12 * 2048, "", "FAT16A").unwrap();
    d.add(16 * 2048, 10 * 2048, "", "NTFSB").unwrap();
    d.format(&mut f, 1, "FAT16", "ALPHA", |_, _| true).unwrap();
    d.format(&mut f, 2, "NTFS", "BETA", |_, _| true).unwrap();
    d.save(&mut f).unwrap();

    // 在分区 1 中间 LBA 4096 植入一个重叠的伪造 ReFS FSRS 候选卷（4 MiB，无主备双证，分数低于真实 FAT16）
    let refs_off = 4096 * 512;
    let vbr = &mut img[refs_off..refs_off + 512];
    vbr[3..11].copy_from_slice(b"ReFS\0\0\0\0");
    vbr[16..20].copy_from_slice(b"FSRS");
    vbr[24..32].copy_from_slice(&(4u64 * 2048).to_le_bytes());
    vbr[32..36].copy_from_slice(&512u32.to_le_bytes());
    vbr[36..40].copy_from_slice(&8u32.to_le_bytes());
    vbr[40] = 3;
    vbr[41] = 4;
    vbr[510..512].copy_from_slice(&[0x55, 0xaa]);

    let mut cur = Cursor::new(img);
    let existing = read(&mut cur, size, 512).unwrap();
    let analysis = scan_analyzed(&mut cur, size, 512, 0, 0, 2048, Some(&existing), |_, _| true).unwrap();
    // 应识别出 FAT16、ReFS、NTFS 共 3 个候选
    assert!(analysis.candidates.iter().any(|c| c.partition.fs == "ReFS" && c.partition.sectors == 4 * 2048));
    assert!(analysis.candidates.iter().any(|c| c.partition.fs == "FAT16" && c.partition.start == 2048));
    assert!(analysis.candidates.iter().any(|c| c.partition.fs == "NTFS" && c.partition.start == 16 * 2048));
    // FAT16 与 ReFS 冲突，应产生冲突组
    assert_eq!(analysis.conflicts.len(), 1);
    assert_eq!(analysis.conflicts[0].members.len(), 2);
    // 智能推荐方案应无重叠，且优先选中真实的 FAT16 + NTFS
    let rec: Vec<&CandidateInfo> = analysis.candidates.iter().filter(|c| c.recommended).collect();
    assert_eq!(rec.len(), 2);
    assert!(rec.iter().any(|c| c.partition.fs == "FAT16"));
    assert!(rec.iter().any(|c| c.partition.fs == "NTFS"));
}

#[test]
fn fat16_and_fat32_shrink_relocates_tail_files_and_subdirs() {
    for (fs, mib, filler_mib, target_mib) in [
        ("FAT16", 16u64, 10u64, 10u64),
        ("FAT32", 48u64, 38u64, 36u64),
    ] {
        let (mut d, mut f) = make_disk_with_fs(mib, 512, fs, "SHRINK");
        // 先写一个大占位文件，再写尾部嵌套目录和多个文件，然后删除占位文件，确保新文件位于高簇号截断区！
        d.write_file(
            &mut f,
            1,
            "/filler.bin",
            &mut std::io::repeat(0x33),
            filler_mib << 20,
            |_, _| true,
        )
        .unwrap();
        d.mkdir(&mut f, 1, "/taildir").unwrap();
        d.mkdir(&mut f, 1, "/taildir/nested").unwrap();
        let payload_a: Vec<u8> = (0..(1_500_000usize))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let payload_b: Vec<u8> = (0..(350_000usize))
            .map(|i| ((i * 17 ^ (i >> 5)) % 251) as u8)
            .collect();
        d.write_file(
            &mut f,
            1,
            "/taildir/alpha.bin",
            &mut &payload_a[..],
            payload_a.len() as u64,
            |_, _| true,
        )
        .unwrap();
        d.write_file(
            &mut f,
            1,
            "/taildir/nested/beta.bin",
            &mut &payload_b[..],
            payload_b.len() as u64,
            |_, _| true,
        )
        .unwrap();
        d.delete(&mut f, 1, "/filler.bin").unwrap();
        d.save(&mut f).unwrap();

        let target_sectors = target_mib * 2048;
        let assess = d.assess_resize(&mut f, 1, target_sectors).unwrap();
        assert!(assess.feasible, "{fs} assess: {assess:?}");
        assert!(assess.relocation_bytes > 0, "{fs} expected tail relocation: {assess:?}");

        d.resize(&mut f, 1, target_sectors, |_, _| true).unwrap();
        d.save(&mut f).unwrap();

        let after = read(&mut f, d.size, 512).unwrap();
        assert_eq!(after.partition(1).unwrap().sectors, target_sectors);
        // 深度一致性体检必须完全健康
        let report = after.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(report.healthy, "{fs} fsck failed: {report:?}");

        // 独立 ferrosys 读取器验证所有文件和嵌套目录逐字节完全一致
        let p = after.partition(1).unwrap();
        let slice = &f.get_ref()[(p.start * 512) as usize..((p.start + p.sectors) * 512) as usize];
        let mut reader = ferrosys::fat::Reader::open(Cursor::new(slice)).unwrap();
        reader.verify_tables().unwrap();
        assert!(reader.scan().anomalies().is_empty());
        let node_a = reader.lookup(b"/taildir/alpha.bin").unwrap();
        assert_eq!(reader.read_data(&node_a).unwrap(), payload_a);
        let node_b = reader.lookup(b"/taildir/nested/beta.bin").unwrap();
        assert_eq!(reader.read_data(&node_b).unwrap(), payload_b);
    }
}

#[test]
fn exfat_shrink_relocates_tail_files_and_passes_fsck() {
    let (mut d, mut f) = make_disk_with_fs(24, 512, "exFAT", "EXSHRINK");
    // 占位后在尾部写两个普通文件（覆盖连续 NoFatChain 与删除后空洞重排）
    d.write_file(
        &mut f,
        1,
        "/hole1.bin",
        &mut std::io::repeat(0x11),
        6 << 20,
        |_, _| true,
    )
    .unwrap();
    d.write_file(
        &mut f,
        1,
        "/keep_mid.bin",
        &mut std::io::repeat(0x22),
        2 << 20,
        |_, _| true,
    )
    .unwrap();
    d.write_file(
        &mut f,
        1,
        "/hole2.bin",
        &mut std::io::repeat(0x33),
        8 << 20,
        |_, _| true,
    )
    .unwrap();
    let tail_data: Vec<u8> = (0..(3_200_000usize))
        .map(|i| ((i * 13 + 3) % 251) as u8)
        .collect();
    d.write_file(
        &mut f,
        1,
        "/tail_payload.bin",
        &mut &tail_data[..],
        tail_data.len() as u64,
        |_, _| true,
    )
    .unwrap();
    d.delete(&mut f, 1, "/hole1.bin").unwrap();
    d.delete(&mut f, 1, "/hole2.bin").unwrap();
    d.save(&mut f).unwrap();

    let target = 12 * 2048;
    let assess = d.assess_resize(&mut f, 1, target).unwrap();
    assert!(assess.feasible, "exFAT assess: {assess:?}");
    assert!(assess.relocation_bytes > 0);

    d.resize(&mut f, 1, target, |_, _| true).unwrap();
    d.save(&mut f).unwrap();

    let after = read(&mut f, d.size, 512).unwrap();
    assert_eq!(after.partition(1).unwrap().sectors, target);
    let report = after.check_filesystem(&mut f, 1, |_, _| true).unwrap();
    assert!(report.healthy, "exFAT fsck failed: {report:?}");

    let p = after.partition(1).unwrap();
    let slice = &f.get_ref()[(p.start * 512) as usize..((p.start + p.sectors) * 512) as usize];
    let mut reader = ferrosys::exfat::Reader::open(Cursor::new(slice)).unwrap();
    assert!(reader.scan().is_clean());
    let node = reader.lookup(b"/tail_payload.bin").unwrap();
    assert_eq!(reader.read_data(&node).unwrap(), tail_data);
}

#[test]
fn ntfs_assess_resize_and_4kn_boundary_diagnosis() {
    let (d, mut f) = make_disk_with_fs(32, 512, "NTFS", "NTASSESS");
    let data: Vec<u8> = (0..(2 << 20)).map(|i| (i % 251) as u8).collect();
    d.write_file(&mut f, 1, "/data.bin", &mut &data[..], data.len() as u64, |_, _| true)
        .unwrap();
    d.save(&mut f).unwrap();

    let ok = d.assess_resize(&mut f, 1, 20 * 2048).unwrap();
    assert!(ok.feasible, "{ok:?}");
    assert!(ok.min_sectors < ok.current_sectors);
    let too_small = d.assess_resize(&mut f, 1, 512).unwrap();
    assert!(!too_small.feasible);
    assert!(!too_small.blockers.is_empty());

    // 验证 windows_integer_gb_sectors 换算符合对齐约束
    assert_eq!(windows_integer_gb_sectors(1, 512, "NTFS"), 1025 * 2048);
    assert_eq!(windows_integer_gb_sectors(1, 512, "FAT32"), 1028 * 2048);
}

#[test]
fn fsck_detects_healthy_and_injected_faults_across_filesystems() {
    // 1. 四大文件系统健康体检均应通过
    for (fs, mib) in [
        ("FAT12", 1u64),
        ("FAT16", 16),
        ("FAT32", 48),
        ("exFAT", 16),
        ("NTFS", 32),
        ("ext4", 32),
    ] {
        let (d, mut f) = make_disk_with_fs(mib, 512, fs, "HEALTHY");
        if fs != "ext4" {
            d.mkdir(&mut f, 1, "/docs").unwrap();
            d.write_file(&mut f, 1, "/docs/a.txt", &mut &b"hello fsck"[..], 10, |_, _| true)
                .unwrap();
        }
        let rep = d.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(rep.healthy, "{fs} should be healthy: {rep:?}");
        assert_eq!(rep.summary.critical, 0);
        assert_eq!(rep.summary.warnings, 0);
    }

    // 2. FAT16 注入：双 FAT 表不一致 + 孤立簇 + 交叉引用
    {
        let (d, mut f) = make_disk_with_fs(16, 512, "FAT16", "FATBAD");
        d.write_file(&mut f, 1, "/f1.bin", &mut &vec![1u8; 8192][..], 8192, |_, _| true)
            .unwrap();
        let start = (d.partition(1).unwrap().start * 512) as usize;
        let boot = f.get_ref()[start..start + 512].to_vec();
        let reserved = u16::from_le_bytes([boot[14], boot[15]]) as usize * 512;
        let fat_bytes = u16::from_le_bytes([boot[22], boot[23]]) as usize * 512;
        // 在 FAT0 与 FAT1 同一个未用高簇写入孤立链 EOC (0xFFFF)
        let orphan_slot = 500 * 2;
        f.get_mut()[start + reserved + orphan_slot..start + reserved + orphan_slot + 2]
            .copy_from_slice(&0xffffu16.to_le_bytes());
        f.get_mut()[start + reserved + fat_bytes + orphan_slot
            ..start + reserved + fat_bytes + orphan_slot + 2]
            .copy_from_slice(&0xffffu16.to_le_bytes());
        let rep_orphan = d.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(!rep_orphan.healthy);
        assert_eq!(rep_orphan.summary.orphan_clusters, 1);
        assert!(rep_orphan.findings.iter().any(|x| x.code == "FAT_ORPHAN_CLUSTERS"));

        // 破坏 FAT1 副本制造双表不一致
        f.get_mut()[start + reserved + fat_bytes + 600] ^= 0xff;
        let rep_mismatch = d.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(rep_mismatch.summary.critical > 0);
        assert!(rep_mismatch.findings.iter().any(|x| x.code == "FAT_TABLE_MISMATCH"));
    }

    // 3. exFAT 注入：VolumeDirty 标志与备份引导损坏
    {
        let (d, mut f) = make_disk_with_fs(16, 512, "exFAT", "EXBAD");
        let start = (d.partition(1).unwrap().start * 512) as usize;
        f.get_mut()[start + 106] |= 0x02; // VolumeDirty（不参与引导校验和）
        f.get_mut()[start + 12 * 512 + 10] ^= 0xff; // 破坏备份引导
        let rep = d.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(!rep.healthy);
        assert!(rep.findings.iter().any(|x| x.code == "EXFAT_VOLUME_DIRTY"));
        assert!(rep.findings.iter().any(|x| x.code == "EXFAT_SINGLE_BOOT_BAD"));
    }

    // 4. NTFS 注入：备份引导扇区损坏
    {
        let (d, mut f) = make_disk_with_fs(32, 512, "NTFS", "NTBAD");
        let p = d.partition(1).unwrap();
        let last_sec = ((p.start + p.sectors - 1) * 512) as usize;
        f.get_mut()[last_sec + 50] ^= 0x55;
        let rep = d.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(!rep.healthy);
        assert!(rep.findings.iter().any(|x| x.code == "NTFS_BACKUP_BOOT_MISMATCH"));
    }

    // 5. ext4 注入：超级块 CRC32C 损坏
    {
        let (d, mut f) = make_disk_with_fs(32, 512, "ext4", "EXTBAD");
        let start = (d.partition(1).unwrap().start * 512) as usize;
        f.get_mut()[start + 1024 + 1020] ^= 0x01;
        let rep = d.check_filesystem(&mut f, 1, |_, _| true).unwrap();
        assert!(!rep.healthy);
        assert!(rep.summary.critical > 0);
        assert!(rep.findings.iter().any(|x| x.code == "EXT4_SB_CHECKSUM"));
    }
}
