use anyhow::Result;
use layout::{GptRepairMode, Partition, Scheme};
use std::{
    fs,
    io::{Cursor, Read, Seek, SeekFrom},
};
use strata::{
    edit::{self, Edit, EditQueue, WipeMode},
    flow::Meter,
    media::Media,
    redistribute::{Donor, Plan},
};

const MIB: u64 = 1 << 20;

fn create_sample_disk(path: &std::path::Path) -> Result<Media> {
    let m = Meter::default();
    let len = 84 * MIB;
    edit::create_raw(path, len, 512, (Scheme::Gpt, 1, "FAT32"), false, &m)?;
    let mut f = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let mut d = layout::read(&mut f, len, 512)?;
    d.resize(&mut f, 1, 48 * 2048, |_, _| true)?;
    d.add(49 * 2048, 32 * 2048, layout::BASIC, "NTFS_PART")?;
    d.format(&mut f, 2, "NTFS", "VOL2", |_, _| true)?;
    d.write_file(
        &mut f,
        1,
        "/alpha.txt",
        &mut Cursor::new(b"hello fat32 split"),
        17,
        |_, _| true,
    )?;
    d.write_file(
        &mut f,
        2,
        "/beta.bin",
        &mut Cursor::new(vec![0x5a; 120_000]),
        120_000,
        |_, _| true,
    )?;
    d.save(&mut f)?;
    Media::image(path, Some(512), None, &m)
}

#[test]
fn edit_queue_undo_redo_preview_and_atomic_commit() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let src_path = tmp.path().join("source.img");
    let src = create_sample_disk(&src_path)?;
    let disk = src.table.as_ref().unwrap();

    // 1. 验证 EditQueue Undo / Redo 栈与精确预览
    let mut q = EditQueue::new();
    assert!(!q.can_undo() && !q.can_redo());
    q.push(Edit::Label(1, "RENAMED".into()))?;
    q.push(Edit::SplitWithFormat {
        number: 2,
        keep_sectors: 20 * 2048,
        fs: "FAT16".into(),
        label: "NEWP3".into(),
        cluster: 0,
    })?;
    assert_eq!(q.len(), 2);
    assert!(q.can_undo() && !q.can_redo());

    let popped = q.undo().unwrap();
    assert!(matches!(popped, Edit::SplitWithFormat { .. }));
    assert_eq!(q.len(), 1);
    assert!(q.can_redo());
    q.redo().unwrap();
    assert_eq!(q.len(), 2);
    assert!(!q.can_redo());

    let preview = q.preview(disk)?;
    assert!(preview.valid);
    assert_eq!(preview.steps.len(), 2);
    assert_eq!(preview.partitions.len(), 3);
    assert!(preview.partitions.iter().any(|p| p.number == 3 && p.status == "新增"));
    assert!(preview.partitions.iter().any(|p| p.number == 2 && p.status == "调整大小"));
    assert!(preview.affected_bytes > 0);

    // 2. 验证 apply_with_report 原子提交日志、回执与 SHA-256 校验
    let m = Meter::default();
    let out_path = tmp.path().join("committed.img");
    let report = edit::apply_with_report(&src, &out_path, q.ops(), &m)?;
    assert!(report.table_verified);
    assert_eq!(report.steps.len(), 2);
    assert!(report.steps.iter().all(|s| s.completed));
    assert_ne!(report.source_sha256, report.output_sha256);
    assert_ne!(report.journal_crc32, 0);

    let after = Media::image(&out_path, Some(512), None, &m)?;
    let after_table = after.table.as_ref().unwrap();
    assert_eq!(after_table.partitions.len(), 3);
    assert_eq!(after_table.partition(1)?.label, "RENAMED");
    assert_eq!(after_table.partition(2)?.sectors, 20 * 2048);
    assert_eq!(after_table.partition(3)?.fs, "FAT16");
    assert_eq!(after_table.partition(3)?.label, "NEWP3");

    // 3. 验证 SPT 分区表备份还原 Diff 预览
    let spt_path = tmp.path().join("orig.spt");
    edit::table_backup(&src, &spt_path, false, &m)?;
    let spt_bytes = fs::read(&spt_path)?;
    let restore_preview = edit::preview_restore_table(after_table, &spt_bytes, false)?;
    assert!(restore_preview.valid);
    assert!(restore_preview.partitions.iter().any(|p| p.number == 3 && p.status == "删除"));

    // 4. 验证中途取消不会留下脏目标文件
    let aborted = tmp.path().join("aborted.img");
    let cancel_meter = Meter::default();
    cancel_meter.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(edit::apply_with_report(&src, &aborted, q.ops(), &cancel_meter).is_err());
    assert!(!aborted.exists());

    // 5. 验证 redistribute::Plan::assess 精准返回可收缩下限与搬移估算
    let mut r = fs::File::open(&src_path)?;
    let plan = Plan::create(disk, 1, Donor::Volume(2), 4 * 2048)?;
    let impact = plan.assess(&mut r, disk)?;
    assert!(impact.feasible, "{impact:?}");
    assert!(impact.donor_min_sectors.is_some());
    assert!(impact.estimated_relocation_bytes > 0);
    Ok(())
}

#[test]
fn multi_pass_wipe_and_gpt_repair_through_edit_engine() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();

    // 1. 多遍空闲空间覆写 (DoD 3-pass) 与彻底粉碎文件 (GB/T 46864 参考)
    let img_path = tmp.path().join("wipe_src.img");
    edit::create_raw(&img_path, 20 * MIB, 512, (Scheme::Gpt, 1, "FAT16"), false, &m)?;
    let mut f = fs::OpenOptions::new().read(true).write(true).open(&img_path)?;
    let d = layout::read(&mut f, 20 * MIB, 512)?;
    let keep_data = vec![0x42u8; 45_000];
    let shred_data = vec![0x99u8; 65_536];
    d.write_file(&mut f, 1, "/keep.bin", &mut &keep_data[..], keep_data.len() as u64, |_, _| true)?;
    d.write_file(&mut f, 1, "/secret.bin", &mut &shred_data[..], shred_data.len() as u64, |_, _| true)?;
    drop(f);

    let media = Media::image(&img_path, Some(512), None, &m)?;
    let wiped_path = tmp.path().join("wiped.img");
    let ops = vec![
        Edit::EraseFileWith(1, "/secret.bin".into(), WipeMode::Gb46864Ref),
        Edit::ClearFreeWith(1, WipeMode::Dod3Pass),
    ];
    let rep = edit::apply_with_report(&media, &wiped_path, &ops, &m)?;
    assert_eq!(rep.steps.len(), 2);

    // 验证 /keep.bin 完好无损且 /secret.bin 不再存在
    let mut wf = fs::File::open(&wiped_path)?;
    let after = layout::read(&mut wf, 20 * MIB, 512)?;
    let p = after.partition(1)?;
    let cat = volumes::scan(&mut wf, p.start * 512, p.sectors * 512, &Default::default(), &m.stop)?;
    assert!(!cat.entries.iter().any(|e| !e.deleted && e.name.eq_ignore_ascii_case("secret.bin")));
    let keep = cat
        .entries
        .iter()
        .find(|e| !e.deleted && e.name.eq_ignore_ascii_case("keep.bin"))
        .unwrap();
    let mut out = Vec::new();
    volumes::export(&mut wf, keep, &mut out, &m.stop)?;
    assert_eq!(out, keep_data);

    // 2. 通过 Edit::RepairGpt 修复扩容后偏移的 GPT 备份表
    let expanded_path = tmp.path().join("expanded.img");
    fs::copy(&img_path, &expanded_path)?;
    {
        let exp_f = fs::OpenOptions::new().write(true).open(&expanded_path)?;
        exp_f.set_len(32 * MIB)?;
    }
    let exp_media = Media::image(&expanded_path, Some(512), None, &m)?;
    let fixed_path = tmp.path().join("expanded_fixed.img");
    edit::apply(
        &exp_media,
        &fixed_path,
        &[Edit::RepairGpt(GptRepairMode::FromPrimary {
            expand_usable: true,
        })],
        &m,
    )?;
    let mut ff = fs::File::open(&fixed_path)?;
    let fixed_disk = layout::read(&mut ff, 32 * MIB, 512)?;
    assert!(fixed_disk.primary_valid && fixed_disk.backup_valid && !fixed_disk.read_only);
    assert!(fixed_disk.last_usable > (20 * MIB) / 512);
    // 核实旧末扇区的 "EFI PART" 签名已被清除
    ff.seek(SeekFrom::Start(20 * MIB - 512))?;
    let mut old_hdr = [0u8; 8];
    ff.read_exact(&mut old_hdr)?;
    assert_ne!(&old_hdr, b"EFI PART");
    Ok(())
}

#[test]
fn btrfs_free_space_wipe_and_gpt_system_default_attrs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();

    // 1. 验证 edit::initialize(..., 0) 创建空 GPT、Edit::System 自动赋予 MSR NO_DRIVE_LETTER 及 Recovery 默认属性
    let sys_path = tmp.path().join("sys.img");
    edit::initialize(&sys_path, 96 * MIB, 512, Scheme::Gpt, 0, "", &m)?;
    let sys_media = Media::image(&sys_path, Some(512), None, &m)?;
    let sys_out = tmp.path().join("sys_out.img");
    edit::apply(
        &sys_media,
        &sys_out,
        &[
            Edit::System(2048, 48 * 2048),
            Edit::Add(66 * 2048, 16 * 2048, layout::RECOVERY.into(), "Recovery".into(), false),
        ],
        &m,
    )?;
    let mut sf = fs::File::open(&sys_out)?;
    let sd = layout::read(&mut sf, 96 * MIB, 512)?;
    assert_eq!(sd.partition(2)?.kind, layout::MSR);
    assert_ne!(sd.partition(2)?.attrs & layout::NO_DRIVE_LETTER, 0);
    assert_eq!(sd.partition(3)?.kind, layout::RECOVERY);
    assert_eq!(
        sd.partition(3)?.attrs & (layout::REQUIRED | layout::NO_DRIVE_LETTER),
        layout::REQUIRED | layout::NO_DRIVE_LETTER
    );
    assert_eq!(
        Partition::default_gpt_attrs(layout::RECOVERY),
        layout::REQUIRED | layout::NO_DRIVE_LETTER
    );

    // 2. 验证 Btrfs 卷空闲空间安全清零与回读核验（对接 volumes 新增 Btrfs allocation()）
    let btrfs_path = tmp.path().join("btrfs.img");
    edit::create_raw(&btrfs_path, 130 * MIB, 512, (Scheme::Gpt, 1, "Btrfs"), false, &m)?;
    let btrfs_media = Media::image(&btrfs_path, Some(512), None, &m)?;
    let btrfs_wiped = tmp.path().join("btrfs_wiped.img");
    edit::apply(
        &btrfs_media,
        &btrfs_wiped,
        &[Edit::ClearFreeWith(1, WipeMode::Ones)],
        &m,
    )?;
    let mut bf = fs::File::open(&btrfs_wiped)?;
    let bd = layout::read(&mut bf, 130 * MIB, 512)?;
    assert_eq!(bd.partition(1)?.fs, "Btrfs");
    let alloc = volumes::allocation(
        &mut bf,
        bd.partition(1)?.start * 512,
        bd.partition(1)?.sectors * 512,
        1,
        &m.stop,
    )?;
    assert!(alloc.warnings.is_empty() && alloc.free_bytes > 0);
    Ok(())
}


#[test]
fn xfs_v5_and_hfs_plus_format_mount_and_allocation_zero_warnings() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();

    // 1. HFS+ 与 HFSX 格式化 + volumes::scan + volumes::allocation 零警告验证
    for (fs_name, label) in [("HFS+", "StrataMac"), ("HFSX", "StrataHFSX")] {
        let img = tmp.path().join(format!("{label}.img"));
        edit::initialize(&img, 40 * MIB, 512, Scheme::Gpt, 1, "", &m)?;
        let media = Media::image(&img, Some(512), None, &m)?;
        let out = tmp.path().join(format!("{label}_fmt.img"));
        edit::apply(
            &media,
            &out,
            &[Edit::Format(1, fs_name.into(), label.into(), 0)],
            &m,
        )?;
        let mut f = fs::File::open(&out)?;
        let d = layout::read(&mut f, 40 * MIB, 512)?;
        let p = d.partition(1)?;
        assert_eq!(p.fs, fs_name);
        assert_eq!(p.kind, layout::HFS);
        assert_eq!(p.label, label);

        let cat = volumes::scan(
            &mut f,
            p.start * 512,
            p.sectors * 512,
            &volumes::ScanOptions::default(),
            &m.stop,
        )?;
        assert_eq!(cat.info.fs, fs_name);
        assert_eq!(cat.info.label, label);
        assert!(cat.warnings.is_empty(), "HFS+ 挂载告警: {:?}", cat.warnings);

        let alloc = volumes::allocation(&mut f, p.start * 512, p.sectors * 512, 1, &m.stop)?;
        assert!(alloc.warnings.is_empty(), "HFS+ 位图告警: {:?}", alloc.warnings);
        assert!(alloc.free_bytes > 0);
    }

    // 2. XFS v5 格式化 + volumes::scan + volumes::allocation 零警告验证
    let xfs_img = tmp.path().join("xfs.img");
    edit::initialize(&xfs_img, 72 * MIB, 512, Scheme::Gpt, 1, "", &m)?;
    let xfs_media = Media::image(&xfs_img, Some(512), None, &m)?;
    let xfs_out = tmp.path().join("xfs_fmt.img");
    edit::apply(
        &xfs_media,
        &xfs_out,
        &[Edit::Format(1, "XFS".into(), "StrataXFS".into(), 0)],
        &m,
    )?;
    let mut xf = fs::File::open(&xfs_out)?;
    let xd = layout::read(&mut xf, 72 * MIB, 512)?;
    let xp = xd.partition(1)?;
    assert_eq!(xp.fs, "XFS");
    assert_eq!(xp.kind, layout::LINUX);
    assert_eq!(xp.label, "StrataXFS");

    let xcat = volumes::scan(
        &mut xf,
        xp.start * 512,
        xp.sectors * 512,
        &volumes::ScanOptions::default(),
        &m.stop,
    )?;
    assert_eq!(xcat.info.fs, "XFS");
    assert_eq!(xcat.info.label, "StrataXFS");
    assert!(xcat.warnings.is_empty(), "XFS 挂载告警: {:?}", xcat.warnings);

    let xalloc = volumes::allocation(&mut xf, xp.start * 512, xp.sectors * 512, 1, &m.stop)?;
    assert!(xalloc.warnings.is_empty(), "XFS 分配图告警: {:?}", xalloc.warnings);
    assert!(xalloc.free_bytes > 0);
    Ok(())
}

#[test]
fn ext4_edit_import_tree_resize_and_shred_end_to_end() -> Result<()> {
    use std::sync::Arc;
    use strata::folder::Tree;

    let tmp = tempfile::tempdir()?;
    let m = Meter::default();

    // 准备来源目录树
    let src_dir = tmp.path().join("ext_src");
    fs::create_dir_all(src_dir.join("深层目录"))?;
    let payload: Vec<u8> = (0..(96 * 1024 + 17)).map(|i| ((i * 41 + 9) & 0xFF) as u8).collect();
    fs::write(src_dir.join("深层目录/sample.bin"), &payload)?;
    fs::write(src_dir.join("shred_me.txt"), b"sensitive ext4 file content")?;
    let tree = Arc::new(Tree::collect(&src_dir, "/工作区", &m)?);

    // 构造 164 MiB 磁盘，先建 32 MiB ext4 分区
    let img = tmp.path().join("ext4_e2e.img");
    edit::initialize(&img, 164 * MIB, 512, Scheme::Gpt, 0, "", &m)?;
    let media0 = Media::image(&img, Some(512), None, &m)?;
    let img1 = tmp.path().join("ext4_e2e_1.img");
    edit::apply(
        &media0,
        &img1,
        &[
            Edit::Add(2048, 32 * 2048, layout::LINUX.into(), "ext4".into(), false),
            Edit::Format(1, "ext4".into(), "E2E_EXT4".into(), 0),
            Edit::ImportTree(1, tree),
            Edit::RenameFile(1, "/工作区/深层目录/sample.bin".into(), "/工作区/深层目录/renamed.bin".into()),
            Edit::EraseFileWith(1, "/工作区/shred_me.txt".into(), WipeMode::Dod3Pass),
            Edit::Resize(1, 160 * 2048),
        ],
        &m,
    )?;

    // 验证扩容后容量与保留文件完整性，再收缩至 48 MiB
    let media1 = Media::image(&img1, Some(512), None, &m)?;
    let img2 = tmp.path().join("ext4_e2e_2.img");
    edit::apply(&media1, &img2, &[Edit::Resize(1, 48 * 2048)], &m)?;

    let mut f = fs::File::open(&img2)?;
    let d = layout::read(&mut f, 164 * MIB, 512)?;
    let p = d.partition(1)?;
    assert_eq!(p.fs, "ext4");
    assert_eq!(p.sectors, 48 * 2048);
    assert_eq!(p.fs_bytes, Some(48 * MIB));

    let cat = volumes::scan(
        &mut f,
        p.start * 512,
        p.sectors * 512,
        &volumes::ScanOptions::default(),
        &m.stop,
    )?;
    let entry = cat
        .entries
        .iter()
        .find(|e| !e.deleted && e.path == "/工作区/深层目录/renamed.bin")
        .expect("应找到重命名且历经扩缩后的文件");
    let mut exported = Vec::new();
    volumes::export(&mut f, entry, &mut exported, &m.stop)?;
    assert_eq!(exported, payload);
    assert!(
        !cat.entries
            .iter()
            .any(|e| !e.deleted && e.path == "/工作区/shred_me.txt"),
        "已粉碎文件不应再存在"
    );
    Ok(())
}
