//! End-to-end integration tests for Strata 0.3.0 Priority 3 & 4 features:
//! - Four-phase bad-disk rescue engine, heatmap & JSON report round-trip (`rescue`)
//! - Multi-generation SDI chain resolution, dedup stats, consolidation & BitLocker metadata backup (`vault`)
//! - File-history ext4 read-only capture, detailed diffs, non-stopping block integrity & retention GC (`history`)
//! - Cross-capacity smart GPT cloning (expand + compact shrink) & multi-pass image copy wiping (`smart`)
//! - Multi-column Storage Spaces SDBB striping/mirroring & `inspect_auto` (`pools`)
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::AtomicBool,
};
use strata::{
    flow::Meter,
    history::{self, DiffKind, RetentionPolicy, Snapshot as HistorySnapshot},
    media::{Media, Stamp},
    pools::{self, Profile},
    rescue::{self, Action, CellHealth, ReadPriority, RescueOptions, RescuePhase, Snapshot as RescueSnapshot},
    scan::Span,
    smart::{self, CloneSizeMode, SmartCloneOptions, WipePattern},
    vault::{self, Level, Settings},
};
use uuid::Uuid;

fn sha256_hex(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in d {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02X}");
    }
    s
}

#[test]
fn rescue_advanced_multiphase_heatmap_and_json_roundtrip() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();
    let img_path = tmp.path().join("source_rescue.img");
    let total = 3usize << 20;
    let payload: Vec<u8> = (0..total)
        .map(|i| ((i.wrapping_mul(29) ^ (i >> 8)) & 0xFF) as u8)
        .collect();
    fs::write(&img_path, &payload)?;

    let media = Media::image(&img_path, None, None, &m)?;
    let span = media.range(None)?;
    let srs_path = tmp.path().join("advanced.srs");

    let opt = RescueOptions {
        priority: ReadPriority::MetadataFirst,
        block_size: 256 << 10,
        skip_size: 64 << 10,
        max_skip_size: 256 << 10,
        sector_retries: 2,
        run_all_phases: true,
        heatmap_bins: 128,
    };
    let report = rescue::run_advanced(&media, span.clone(), &srs_path, Action::New, &opt, &m)?;
    assert!(report.stats.complete);
    assert_eq!(report.stats.missing, 0);
    assert_eq!(report.current_phase, RescuePhase::Completed);
    assert_eq!(report.priority, ReadPriority::MetadataFirst);
    assert_eq!(report.heatmap.bins, 128);
    assert_eq!(report.heatmap.good_bytes, total as u64);
    assert_eq!(report.heatmap.bad_bytes, 0);
    assert!(report.heatmap.regions.is_empty());
    assert!(report
        .heatmap
        .cells
        .iter()
        .all(|&c| c == CellHealth::Healthy as u8 || c == CellHealth::Slow as u8));

    // Reopen snapshot, export JSON heatmap report, and reload it.
    let snap = RescueSnapshot::open(&srs_path, &m)?;
    let report_json = tmp.path().join("heatmap.json");
    let exported = snap.export_report_json(&report_json, 128, &m)?;
    let reloaded = RescueSnapshot::load_report_json(&report_json)?;
    assert_eq!(exported.bins, reloaded.bins);
    assert_eq!(exported.good_bytes, reloaded.good_bytes);
    assert_eq!(exported.cells, reloaded.cells);

    // Retry on a completed healthy snapshot returns Completed immediately.
    let retry_rep = rescue::run_advanced(&media, span, &srs_path, Action::Retry, &opt, &m)?;
    assert_eq!(retry_rep.current_phase, RescuePhase::Completed);
    assert_eq!(retry_rep.stats.missing, 0);

    // Stream readback equals original image byte-for-byte.
    let opened = Media::image(&srs_path, None, None, &m)?;
    let mut r = opened.source.open(&m)?;
    let mut back = Vec::new();
    r.read_to_end(&mut back)?;
    assert_eq!(back, payload);
    Ok(())
}

#[test]
fn vault_multigen_chain_dedup_consolidate_and_bitlocker_backup() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();
    let mib = 1usize << 20;

    // Generation 0 (4 MiB: block 0 patterned, block 1 zero, block 2 patterned, block 3 zero)
    let mut img = vec![0u8; 4 * mib];
    img[0..mib].fill(0x11);
    img[2 * mib..3 * mib].fill(0x22);
    let g0_raw = tmp.path().join("g0.img");
    fs::write(&g0_raw, &img)?;
    let g0_sdi = tmp.path().join("gen0.sdi");
    let m0 = Media::image(&g0_raw, None, None, &m)?;
    let (info0, _) = vault::create(
        &m0,
        &m0.range(None)?,
        &g0_sdi,
        &Settings {
            level: Level::Dense,
            ..Settings::default()
        },
        &m,
    )?;
    assert_eq!(info0.zeros, 2);

    // Generation 1: modify only block 2 -> blocks 0, 1, 3 inherited/zero
    img[2 * mib..3 * mib].fill(0x33);
    let g1_raw = tmp.path().join("g1.img");
    fs::write(&g1_raw, &img)?;
    let g1_sdi = tmp.path().join("gen1.sdi");
    let m1 = Media::image(&g1_raw, None, None, &m)?;
    let (info1, _, dedup1) = vault::create_incremental(
        &m1,
        &m1.range(None)?,
        &[Stamp::capture(&g0_sdi)?],
        &g1_sdi,
        Level::Dense,
        false,
        &m,
    )?;
    assert_eq!(info1.inherited, 1);
    assert_eq!(info1.zeros, 2);
    assert!(dedup1.dedup_ratio >= 0.74);

    // Generation 2: modify only block 3 -> built on [g1, g0] in shuffled order!
    img[3 * mib..4 * mib].fill(0x44);
    let g2_raw = tmp.path().join("g2.img");
    fs::write(&g2_raw, &img)?;
    let g2_sdi = tmp.path().join("gen2.sdi");
    let m2 = Media::image(&g2_raw, None, None, &m)?;
    let (info2, _, dedup2) = vault::create_incremental(
        &m2,
        &m2.range(None)?,
        &[Stamp::capture(&g1_sdi)?, Stamp::capture(&g0_sdi)?],
        &g2_sdi,
        Level::Dense,
        false,
        &m,
    )?;
    assert_eq!(info2.inherited, 2);
    assert_eq!(info2.zeros, 1);
    assert!(dedup2.dedup_ratio >= 0.74);

    // Also create a damaged/orphan file to test inspect_chain diagnostics.
    let bad_sdi = tmp.path().join("broken.sdi");
    fs::write(&bad_sdi, b"not an sdi archive")?;
    let report_with_bad = vault::inspect_chain(
        &[
            Stamp::capture(&g2_sdi)?,
            Stamp::capture(&bad_sdi)?,
            Stamp::capture(&g0_sdi)?,
            Stamp::capture(&g1_sdi)?,
        ],
        &m,
    )?;
    assert_eq!(report_with_bad.valid_chain_depth, 3);
    assert_eq!(report_with_bad.orphans.len(), 1);
    assert_eq!(report_with_bad.versions[0].name, "gen0.sdi");
    assert_eq!(report_with_bad.versions[1].name, "gen1.sdi");
    assert_eq!(report_with_bad.versions[2].name, "gen2.sdi");
    assert!(report_with_bad.overall_savings_ratio > 0.9);

    // Open shuffled 3-gen valid chain and verify exact payload reconstruction.
    let valid_stamps = vec![
        Stamp::capture(&g2_sdi)?,
        Stamp::capture(&g0_sdi)?,
        Stamp::capture(&g1_sdi)?,
    ];
    let (chain_rep, mut reader) = vault::open_chain(&valid_stamps, &m)?;
    assert_eq!(chain_rep.valid_chain_depth, 3);
    let mut reconstructed = Vec::new();
    reader.read_to_end(&mut reconstructed)?;
    assert_eq!(reconstructed, img);

    // Consolidate 3-gen chain into a standalone full archive.
    let flat_sdi = tmp.path().join("consolidated.sdi");
    let (flat_info, flat_dedup) = vault::consolidate_chain(&valid_stamps, &flat_sdi, Level::Dense, &m)?;
    assert_eq!(flat_info.sha256, info2.sha256);
    assert_eq!(flat_info.inherited, 0);
    assert!(flat_dedup.saved_bytes > 0);
    let header = vault::peek_header(&mut File::open(&flat_sdi)?, &m)?;
    assert!(header.is_full);
    assert_eq!(header.sha256, info2.sha256);

    // Synthetic BitLocker -FVE-FS- volume: 2 valid FVE copies + 1 corrupted copy.
    let mut bl_vol = vec![0u8; 256 * 1024];
    bl_vol[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    bl_vol[3..11].copy_from_slice(b"-FVE-FS-");
    bl_vol[11..13].copy_from_slice(&512u16.to_le_bytes());
    bl_vol[510..512].copy_from_slice(&[0x55, 0xAA]);
    let off0 = 0x10000u64;
    let off1 = 0x20000u64;
    let off2 = 0x30000u64;
    bl_vol[0xA0..0xA8].copy_from_slice(&off0.to_le_bytes());
    bl_vol[0xA8..0xB0].copy_from_slice(&off1.to_le_bytes());
    bl_vol[0xB0..0xB8].copy_from_slice(&off2.to_le_bytes());
    for (idx, off) in [off0, off1].into_iter().enumerate() {
        let base = off as usize;
        bl_vol[base..base + 8].copy_from_slice(b"-FVE-FS-");
        bl_vol[base + 8..base + 10].copy_from_slice(&4096u16.to_le_bytes());
        bl_vol[base + 10..base + 12].copy_from_slice(&2u16.to_le_bytes());
        bl_vol[base + 64] = (idx as u8) + 1;
    }
    // Copy #2 intentionally has wrong magic to verify partial-damage reporting.
    bl_vol[off2 as usize..off2 as usize + 8].copy_from_slice(b"CORRUPT!");

    let bl_path = tmp.path().join("bitlocker_synth.img");
    fs::write(&bl_path, &bl_vol)?;
    let bl_media = Media::image(&bl_path, None, None, &m)?;
    let bl_backup = tmp.path().join("bitlocker_struct.json");
    let bl_report = vault::backup_bitlocker_structures(
        &bl_media,
        &Span {
            start: 0,
            len: bl_vol.len() as u64,
        },
        &bl_backup,
        &m,
    )?;
    assert!(bl_report.valid_vbr);
    assert_eq!(bl_report.valid_copies, 2);
    assert_eq!(bl_report.copies.len(), 3);
    assert!(bl_report.copies[0].valid_magic);
    assert!(bl_report.copies[1].valid_magic);
    assert!(!bl_report.copies[2].valid_magic);
    assert!(!bl_report.warnings.is_empty());
    let raw_backup = fs::read_to_string(&bl_backup)?;
    assert!(raw_backup.contains("strata-bitlocker-fve-meta-v1"));
    assert!(raw_backup.contains(&bl_report.vbr_sha256));
    Ok(())
}

#[test]
fn history_ext4_readonly_diff_detailed_verify_corrupted_blocks_and_prune() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();

    // 1) Create a real FAT32 volume image with files, capture 3 points, test diff_detailed,
    //    verify_detailed (with a tampered .sfb block), and prune with GC.
    let disk_path = tmp.path().join("fat_hist.img");
    let total_bytes = 24u64 << 20;
    let mut disk_file = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&disk_path)?;
    disk_file.set_len(total_bytes)?;
    let mut gpt = layout::Disk::new(total_bytes, 512, layout::Scheme::Gpt)?;
    let part_start = 2048u64;
    let part_sectors = 40960u64; // 20 MiB
    let p1 = gpt.add(part_start, part_sectors, "", "Data")?;
    gpt.save(&mut disk_file)?;
    gpt.format(&mut disk_file, p1, "FAT16", "HISTVOL", |_, _| true)?;
    let disk = layout::read(&mut disk_file, total_bytes, 512)?;

    let a_v1 = b"alpha version 1 payload for history tracking".to_vec();
    let b_v1 = b"beta stays unchanged across versions".to_vec();
    disk.write_file(&mut disk_file, p1, "/alpha.txt", &mut Cursor::new(&a_v1), a_v1.len() as u64, |_, _| true)?;
    disk.write_file(&mut disk_file, p1, "/beta.txt", &mut Cursor::new(&b_v1), b_v1.len() as u64, |_, _| true)?;
    disk_file.sync_all()?;
    drop(disk_file);

    let repo_dir = tmp.path().join("hist_repo");
    fs::create_dir(&repo_dir)?;
    let media1 = Media::image(&disk_path, None, None, &m)?;
    let span1 = media1.range(Some(0))?;
    let s1 = history::capture(&media1, span1, &repo_dir, "时间点一", &m)?;

    // Mutate disk: modify alpha.txt, add gamma.txt, remove beta.txt
    let mut disk_file = File::options().read(true).write(true).open(&disk_path)?;
    let a_v2 = b"alpha version 2 extended content with extra bytes 1234567890".to_vec();
    let c_v2 = b"gamma newly added file".to_vec();
    disk.delete(&mut disk_file, p1, "/alpha.txt")?;
    disk.write_file(&mut disk_file, p1, "/alpha.txt", &mut Cursor::new(&a_v2), a_v2.len() as u64, |_, _| true)?;
    disk.write_file(&mut disk_file, p1, "/gamma.txt", &mut Cursor::new(&c_v2), c_v2.len() as u64, |_, _| true)?;
    disk.delete(&mut disk_file, p1, "/beta.txt")?;
    disk_file.sync_all()?;
    drop(disk_file);

    let media2 = Media::image(&disk_path, None, None, &m)?;
    let s2 = history::capture(&media2, media2.range(Some(0))?, &repo_dir, "时间点二", &m)?;

    // Capture a 3rd snapshot so prune(keep_latest = 1) has something to prune.
    let s3 = history::capture(&media2, media2.range(Some(0))?, &repo_dir, "时间点三", &m)?;

    let snap1 = HistorySnapshot::open(&repo_dir, &s1.id)?;
    let snap2 = HistorySnapshot::open(&repo_dir, &s2.id)?;
    let diff = snap2.diff_detailed(&snap1);
    assert_eq!(diff.added_files, 1);
    assert_eq!(diff.modified_files, 1);
    assert_eq!(diff.removed_files, 1);
    assert!(diff.entries.iter().any(|e| e.path == "/gamma.txt" && e.kind == DiffKind::Added));
    assert!(diff.entries.iter().any(|e| e.path == "/alpha.txt" && e.kind == DiffKind::Modified && e.delta_bytes > 0));
    assert!(diff.entries.iter().any(|e| e.path == "/beta.txt" && e.kind == DiffKind::Removed));

    // Healthy verify_detailed before corruption.
    let clean_ver = snap2.verify_detailed(&m)?;
    assert!(clean_ver.healthy);
    assert_eq!(clean_ver.ok_files, 2);
    assert_eq!(clean_ver.damaged_files, 0);
    assert!(clean_ver.corrupted_blocks.is_empty());

    // Prune keeping only the latest 1 snapshot + GC unreferenced blocks (beta.txt & alpha v1).
    let prune_rep = history::prune(
        &repo_dir,
        &RetentionPolicy {
            keep_latest: Some(1),
            max_age_days: None,
            protect_ids: vec![],
            gc_blocks: true,
            force_gc_on_damaged_manifests: false,
        },
        &m,
    )?;
    assert_eq!(prune_rep.kept_points, vec![s3.id.clone()]);
    assert_eq!(prune_rep.removed_points.len(), 2);
    assert!(prune_rep.removed_blocks >= 2);
    assert!(prune_rep.reclaimed_bytes > 0);

    // Corrupt one remaining .sfb block and verify verify_detailed reports it without aborting.
    let blocks_root = repo_dir.join("StrataHistory").join("blocks");
    let mut victim = None;
    for dir_entry in fs::read_dir(&blocks_root)? {
        let dir_entry = dir_entry?;
        if dir_entry.file_type()?.is_dir() {
            for f in fs::read_dir(dir_entry.path())? {
                let p = f?.path();
                if p.extension().and_then(|e| e.to_str()) == Some("sfb") {
                    victim = Some(p);
                    break;
                }
            }
        }
        if victim.is_some() {
            break;
        }
    }
    let victim = victim.expect("at least one .sfb block");
    let mut raw_blk = fs::read(&victim)?;
    let last = raw_blk.len() - 1;
    raw_blk[last] ^= 0xFF;
    fs::write(&victim, raw_blk)?;

    let snap3 = HistorySnapshot::open(&repo_dir, &s3.id)?;
    let damaged_ver = snap3.verify_detailed(&m)?;
    assert!(!damaged_ver.healthy);
    assert_eq!(damaged_ver.corrupted_blocks.len(), 1);
    assert!(!damaged_ver.corrupted_blocks[0].affected_files.is_empty());
    assert_eq!(damaged_ver.ok_files, 1);
    assert_eq!(damaged_ver.damaged_files, 1);

    // 2) Verify ext4 read-only capture succeeds, and restoring back to an ext4 image is refused.
    let ext4_path = tmp.path().join("ext4_ro.img");
    let ext_total = 32u64 << 20;
    let mut ef = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&ext4_path)?;
    ef.set_len(ext_total)?;
    let mut ext_gpt = layout::Disk::new(ext_total, 512, layout::Scheme::Gpt)?;
    let ep1 = ext_gpt.add(2048, 57344, layout::LINUX, "LinuxData")?;
    ext_gpt.save(&mut ef)?;
    ext_gpt.format(&mut ef, ep1, "EXT4", "EXT4HIST", |_, _| true)?;
    ef.sync_all()?;
    drop(ef);

    let ext_repo = tmp.path().join("ext4_repo");
    fs::create_dir(&ext_repo)?;
    let ext_media = Media::image(&ext4_path, None, None, &m)?;
    let ext_span = ext_media.range(Some(0))?;
    let ext_sum = history::capture(&ext_media, ext_span, &ext_repo, "ext4只读点", &m)?;
    assert_eq!(ext_sum.fs, "ext4");
    let ext_snap = HistorySnapshot::open(&ext_repo, &ext_sum.id)?;
    let ext_ver = ext_snap.verify_detailed(&m)?;
    assert!(ext_ver.healthy);
    // Exporting ext4 snapshot to an ordinary folder works, whereas writing back to an ext4 image is refused.
    let ext_out_dir = tmp.path().join("ext4_exported");
    ext_snap.export(&ext_out_dir, &m)?;
    let bad_restore = tmp.path().join("ext4_restored.img");
    assert!(ext_snap.new_image(&bad_restore, 16 << 20, "ext4", &m).is_err());
    Ok(())
}

#[test]
fn smart_clone_expand_shrink_gpt_and_multipass_wipe_patterns() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();

    // Build a 36 MiB GPT source disk with 2 FAT32 partitions separated by an 8 MiB gap
    // and trailing 4 MiB free space so we can test BOTH expand (48 MiB) and compact shrink (26 MiB).
    let src_bytes = 36u64 << 20;
    let src_path = tmp.path().join("src_gpt.img");
    let mut f = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&src_path)?;
    f.set_len(src_bytes)?;
    let mut gpt = layout::Disk::new(src_bytes, 512, layout::Scheme::Gpt)?;
    // Partition 1: LBA 2048..22528 (10 MiB)
    let p1 = gpt.add(2048, 20480, "", "PartOne")?;
    // Partition 2: LBA 38912..59392 (10 MiB, leaving 8 MiB gap after P1 and ~7 MiB tail)
    let p2 = gpt.add(38912, 20480, "", "PartTwo")?;
    gpt.save(&mut f)?;
    gpt.format(&mut f, p1, "FAT16", "VOLONE", |_, _| true)?;
    gpt.format(&mut f, p2, "NTFS", "VOLTWO", |_, _| true)?;
    let disk = layout::read(&mut f, src_bytes, 512)?;
    let data1 = b"partition 1 payload verified across expand and shrink clone".to_vec();
    let data2 = b"partition 2 payload relocated with HiddenSectors patched!".to_vec();
    disk.write_file(&mut f, p1, "/one.txt", &mut Cursor::new(&data1), data1.len() as u64, |_, _| true)?;
    disk.write_file(&mut f, p2, "/two.txt", &mut Cursor::new(&data2), data2.len() as u64, |_, _| true)?;
    f.sync_all()?;
    drop(f);

    let orig_sha = sha256_hex(&fs::read(&src_path)?);
    let src_media = Media::image(&src_path, None, None, &m)?;

    // 1) Expand clone: 36 MiB -> 48 MiB
    let expand_path = tmp.path().join("expanded_48m.img");
    let expand_bytes = 48u64 << 20;
    let exp_rep = smart::smart_clone_disk(
        &src_media,
        &expand_path,
        &SmartCloneOptions {
            target_bytes: expand_bytes,
            allocated_only: true,
            expand_gpt_usable: true,
            compact_partitions: false,
            verify: true,
        },
        &m,
    )?;
    assert_eq!(exp_rep.plan.mode, CloneSizeMode::ExpandToLarger);
    assert!(exp_rep.gpt_backup_valid);
    assert!(exp_rep.verified);
    assert!(exp_rep.skipped_bytes > 0);
    let exp_disk = layout::read(&mut File::open(&expand_path)?, expand_bytes, 512)?;
    assert!(exp_disk.primary_valid && exp_disk.backup_valid);
    assert_eq!(exp_disk.partitions.len(), 2);

    // 2) Compact shrink clone: 36 MiB -> 24 MiB (requires relocating P2 leftward & patching HiddenSectors)
    let shrink_path = tmp.path().join("shrunk_24m.img");
    let shrink_bytes = 24u64 << 20;
    let shr_rep = smart::smart_clone_disk(
        &src_media,
        &shrink_path,
        &SmartCloneOptions {
            target_bytes: shrink_bytes,
            allocated_only: true,
            expand_gpt_usable: false,
            compact_partitions: true,
            verify: true,
        },
        &m,
    )?;
    assert_eq!(shr_rep.plan.mode, CloneSizeMode::ShrinkToSmaller);
    assert!(shr_rep.gpt_backup_valid);
    assert!(shr_rep.verified);
    assert!(shr_rep.plan.partitions[1].relocated);
    assert!(shr_rep.plan.partitions[1].dst_start_lba < shr_rep.plan.partitions[1].src_start_lba);

    // Verify relocated P2 HiddenSectors matches its new LBA and files extract cleanly via volumes::scan.
    let mut sf = File::open(&shrink_path)?;
    let shr_disk = layout::read(&mut sf, shrink_bytes, 512)?;
    assert!(shr_disk.primary_valid && shr_disk.backup_valid);
    let new_p2 = shr_disk.partition(2)?;
    let mut vbr = [0u8; 512];
    sf.seek(SeekFrom::Start(new_p2.start * 512))?;
    sf.read_exact(&mut vbr)?;
    let hidden = u32::from_le_bytes(vbr[28..32].try_into()?);
    assert_eq!(u64::from(hidden), new_p2.start);

    let stop = AtomicBool::new(false);
    let cat2 = volumes::scan(
        &mut sf,
        new_p2.start * 512,
        new_p2.sectors * 512,
        &volumes::ScanOptions::default(),
        &stop,
    )?;
    let e2 = cat2.entries.iter().find(|e| e.path == "/two.txt").expect("two.txt");
    let mut out2 = Vec::new();
    volumes::export(&mut sf, e2, &mut out2, &stop)?;
    assert_eq!(out2, data2);

    // 3) Multi-pass secure sector wipe on isolated copies (Zeros, Ones, DoD522022M, Gb46864Ref, Custom).
    let wipe_src = tmp.path().join("wipe_src.img");
    let mut raw_buf = vec![0x3Cu8; 256 * 1024];
    raw_buf[65536..131072].fill(0x99); // sensitive region to wipe
    fs::write(&wipe_src, &raw_buf)?;
    let wipe_src_sha = sha256_hex(&raw_buf);
    let wipe_media = Media::image(&wipe_src, None, None, &m)?;
    let wipe_span = Span {
        start: 65536,
        len: 65536,
    };

    for (idx, pattern) in [
        WipePattern::Zeros,
        WipePattern::Ones,
        WipePattern::DoD522022M,
        WipePattern::Gb46864Ref,
        WipePattern::Custom(0x5A),
    ]
    .into_iter()
    .enumerate()
    {
        let out_copy = tmp.path().join(format!("wiped_{idx}.img"));
        let rep = smart::wipe_image_range(&wipe_media, &wipe_span, &out_copy, pattern, true, &m)?;
        assert!(rep.passes.last().unwrap().verified);
        assert!(rep.boundary_note.contains("静态镜像副本"));
        let out_data = fs::read(&out_copy)?;
        // Untouched prefix & suffix remain intact.
        assert!(out_data[..65536].iter().all(|&b| b == 0x3C));
        assert!(out_data[131072..].iter().all(|&b| b == 0x3C));
        // Wiped region matches expected final hash and pattern.
        assert_eq!(sha256_hex(&out_data[65536..131072]), rep.final_sha256);
        match pattern {
            WipePattern::Zeros => assert!(out_data[65536..131072].iter().all(|&b| b == 0x00)),
            WipePattern::Ones => assert!(out_data[65536..131072].iter().all(|&b| b == 0xFF)),
            WipePattern::Custom(b) => assert!(out_data[65536..131072].iter().all(|&x| x == b)),
            WipePattern::DoD522022M | WipePattern::Gb46864Ref => {
                assert_eq!(rep.passes.len(), 3);
                assert!(!out_data[65536..131072].iter().all(|&b| b == 0x99));
            }
            WipePattern::PseudoRandom => {}
        }
    }
    // Original source images were never modified.
    assert_eq!(sha256_hex(&fs::read(&src_path)?), orig_sha);
    assert_eq!(sha256_hex(&fs::read(&wipe_src)?), wipe_src_sha);
    Ok(())
}

// --- Helpers to synthesize compact dynamic VDI Storage Spaces member disks ---

fn encode_sdbb_num(val: u64) -> Vec<u8> {
    if val == 0 {
        return vec![1, 0];
    }
    let bytes = val.to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    let slice = &bytes[first..];
    let mut out = Vec::with_capacity(1 + slice.len());
    out.push(slice.len() as u8);
    out.extend_from_slice(slice);
    out
}

fn encode_sdbb_name(s: &str) -> Vec<u8> {
    let words: Vec<u16> = s.encode_utf16().collect();
    let mut out = Vec::with_capacity(2 + words.len() * 2);
    out.extend_from_slice(&(words.len() as u16).to_be_bytes());
    for w in words {
        out.extend_from_slice(&w.to_be_bytes());
    }
    out
}

fn pack_sdbb_record(key: u32, rec_type: u8, body: &[u8]) -> Vec<[u8; 64]> {
    let mut full = Vec::with_capacity(8 + body.len());
    full.push(rec_type);
    full.extend_from_slice(&[0u8; 3]);
    full.extend_from_slice(&(body.len() as u32).to_be_bytes());
    full.extend_from_slice(body);
    let chunks = full.len().div_ceil(48);
    let mut slots = Vec::with_capacity(chunks);
    for (seq, chunk) in full.chunks(48).enumerate() {
        let mut slot = [0u8; 64];
        slot[0..4].copy_from_slice(b"SDBB");
        slot[8..12].copy_from_slice(&key.to_be_bytes());
        slot[12..14].copy_from_slice(&(seq as u16).to_be_bytes());
        slot[14..16].copy_from_slice(&1u16.to_be_bytes()); // active flag != 0
        slot[16..16 + chunk.len()].copy_from_slice(chunk);
        slots.push(slot);
    }
    slots
}

/// Write a tiny sparse VDI 1.1 dynamic disk (1 GiB virtual size, 1 MiB block size)
/// containing only the supplied `(block_index, 1MiB_payload)` entries.
fn write_sparse_vdi(path: &Path, virtual_bytes: u64, blocks: &[(u32, Vec<u8>)]) -> Result<()> {
    let block_size = 1u64 << 20;
    let total_blocks = (virtual_bytes / block_size) as u32;
    let table_off = 512u32;
    let table_bytes = (total_blocks as usize) * 4;
    let data_off = (table_off as usize + table_bytes).div_ceil(512) * 512;

    let mut header = [0u8; 512];
    header[0..34].copy_from_slice(b"<<< Strata Virtual Disk Image >>>\n");
    header[64..68].copy_from_slice(&0xbeda107fu32.to_le_bytes());
    header[68..72].copy_from_slice(&0x0001_0001u32.to_le_bytes());
    header[72..76].copy_from_slice(&400u32.to_le_bytes());
    header[76..80].copy_from_slice(&1u32.to_le_bytes()); // dynamic
    header[340..344].copy_from_slice(&table_off.to_le_bytes());
    header[344..348].copy_from_slice(&(data_off as u32).to_le_bytes());
    header[360..364].copy_from_slice(&512u32.to_le_bytes());
    header[368..376].copy_from_slice(&virtual_bytes.to_le_bytes());
    header[376..380].copy_from_slice(&(block_size as u32).to_le_bytes());
    header[384..388].copy_from_slice(&total_blocks.to_le_bytes());
    header[388..392].copy_from_slice(&(blocks.len() as u32).to_le_bytes());
    header[392..408].copy_from_slice(Uuid::new_v4().as_bytes());
    header[408..424].copy_from_slice(Uuid::new_v4().as_bytes());

    let mut table = vec![0xFFu8; data_off - table_off as usize];
    for (phys_idx, (logical_blk, _)) in blocks.iter().enumerate() {
        let off = (*logical_blk as usize) * 4;
        table[off..off + 4].copy_from_slice(&(phys_idx as u32).to_le_bytes());
    }

    let mut f = File::create(path)?;
    f.write_all(&header)?;
    f.write_all(&table)?;
    for (_, payload) in blocks {
        assert_eq!(payload.len(), block_size as usize);
        f.write_all(payload)?;
    }
    f.sync_all()?;
    Ok(())
}

fn build_spacedb_header(pool: Uuid, drive_guid: Uuid, slots: &[[u8; 64]], stamp: u64) -> Vec<u8> {
    let mut blk0 = vec![0u8; 1 << 20];
    blk0[0..8].copy_from_slice(b"SPACEDB ");
    // Win10 profile puts pool GUID at 32..48 and drive GUID at 48..64.
    blk0[32..48].copy_from_slice(&pool.to_bytes_le());
    blk0[48..64].copy_from_slice(&drive_guid.to_bytes_le());

    // SDBC control block at offset 4096
    let ctrl = &mut blk0[4096..4096 + 512];
    ctrl[0..8].copy_from_slice(b"SDBC    ");
    ctrl[16..32].copy_from_slice(&pool.to_bytes_le());
    ctrl[36..40].copy_from_slice(&64u32.to_be_bytes());
    let end_slot = (8 + slots.len()) as u32;
    ctrl[40..44].copy_from_slice(&end_slot.to_be_bytes());
    ctrl[72..80].copy_from_slice(&stamp.to_be_bytes());

    // SDBB table at offset 0x1200
    for (i, slot) in slots.iter().enumerate() {
        let at = 0x1200 + i * 64;
        blk0[at..at + 64].copy_from_slice(slot);
    }
    blk0
}

fn build_sdbb_win10_slots(
    pool: Uuid,
    drives: &[(u64, Uuid, &str)],
    space_id: u64,
    space_guid: Uuid,
    space_name: &str,
    space_units: u64,
    mappings: &[(u64, u64, u64, u64, u64)], // (logical, column, mirror, disk_id, physical)
) -> Vec<[u8; 64]> {
    let mut slots = Vec::new();
    let mut key = 1u32;

    // Record 1: Pool
    let mut r1 = Vec::new();
    r1.extend_from_slice(&[1, 0]); // field 1
    r1.extend_from_slice(&[1, 0]); // field 2
    r1.extend_from_slice(&pool.to_bytes_le());
    slots.extend(pack_sdbb_record(key, 1, &r1));
    key += 1;

    // Record 2: Drives
    for &(id, guid, label) in drives {
        let mut r2 = Vec::new();
        r2.extend_from_slice(&encode_sdbb_num(id));
        r2.extend_from_slice(&[1, 0]); // dummy field
        r2.extend_from_slice(&guid.to_bytes_le());
        r2.extend_from_slice(&encode_sdbb_name(label));
        slots.extend(pack_sdbb_record(key, 2, &r2));
        key += 1;
    }

    // Record 3: Space (Win10 capacity_unit = 16, without_flag form)
    let mut r3 = Vec::new();
    r3.extend_from_slice(&encode_sdbb_num(space_id));
    r3.extend_from_slice(&space_guid.to_bytes_le());
    r3.extend_from_slice(&encode_sdbb_name(space_name));
    r3.extend_from_slice(&encode_sdbb_name("Multi-column test space"));
    r3.extend_from_slice(&[0u8; 3]);
    r3.extend_from_slice(&encode_sdbb_num(space_units * 16));
    slots.extend(pack_sdbb_record(key, 3, &r3));
    key += 1;

    // Record 4: Mappings (Win10: 3 dummy fields + 2 dummy fields + space + logical + col + mirror + dummy + disk + phys)
    for &(logical, col, mirror, disk_id, physical) in mappings {
        let mut r4 = Vec::new();
        for _ in 0..5 {
            r4.extend_from_slice(&[1, 0]);
        }
        r4.extend_from_slice(&encode_sdbb_num(space_id));
        r4.extend_from_slice(&encode_sdbb_num(logical));
        r4.extend_from_slice(&encode_sdbb_num(col));
        r4.extend_from_slice(&encode_sdbb_num(mirror));
        r4.extend_from_slice(&[1, 0]);
        r4.extend_from_slice(&encode_sdbb_num(disk_id));
        r4.extend_from_slice(&encode_sdbb_num(physical));
        slots.extend(pack_sdbb_record(key, 4, &r4));
        key += 1;
    }
    slots
}

#[test]
fn pools_multicolumn_stripe_and_mirror_auto_inspect() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = Meter::default();
    let pool_guid = Uuid::new_v4();
    let d1_guid = Uuid::new_v4();
    let d2_guid = Uuid::new_v4();
    let space_guid = Uuid::new_v4();
    let vdi_virtual_bytes = 1u64 << 30; // 1 GiB virtual (> 512 MiB RESERVE + 256 MiB slab)
    let slab_block_idx = 512u32; // offset 512 MiB == RESERVE (physical slab 0)
    let interleave = 256usize << 10;

    // 1) 2-column striped Simple space (units = 2 => 512 MiB logical, 1 row x 2 columns, 256 KiB interleave).
    let stripe_slots = build_sdbb_win10_slots(
        pool_guid,
        &[(1, d1_guid, "DiskA"), (2, d2_guid, "DiskB")],
        10,
        space_guid,
        "Stripe2Col",
        2,
        &[
            (0, 0, 0, 1, 0), // row 0, col 0 -> disk 1, phys slab 0
            (0, 1, 0, 2, 0), // row 0, col 1 -> disk 2, phys slab 0
        ],
    );
    let mut d1_slab = vec![0u8; 1 << 20];
    let mut d2_slab = vec![0u8; 1 << 20];
    // Stripe 0 (0..256K) -> col 0 (d1 0..256K) = 0xA1
    // Stripe 1 (256K..512K) -> col 1 (d2 0..256K) = 0xB2
    // Stripe 2 (512K..768K) -> col 0 (d1 256K..512K) = 0xC3
    // Stripe 3 (768K..1024K) -> col 1 (d2 256K..512K) = 0xD4
    d1_slab[0..interleave].fill(0xA1);
    d1_slab[interleave..2 * interleave].fill(0xC3);
    d2_slab[0..interleave].fill(0xB2);
    d2_slab[interleave..2 * interleave].fill(0xD4);

    let p_a = tmp.path().join("stripe_a.vdi");
    let p_b = tmp.path().join("stripe_b.vdi");
    write_sparse_vdi(
        &p_a,
        vdi_virtual_bytes,
        &[
            (0, build_spacedb_header(pool_guid, d1_guid, &stripe_slots, 42)),
            (slab_block_idx, d1_slab),
        ],
    )?;
    write_sparse_vdi(
        &p_b,
        vdi_virtual_bytes,
        &[
            (0, build_spacedb_header(pool_guid, d2_guid, &stripe_slots, 42)),
            (slab_block_idx, d2_slab),
        ],
    )?;

    let cat = pools::inspect_auto(vec![Stamp::capture(&p_b)?, Stamp::capture(&p_a)?], &m)?;
    assert_eq!(cat.profile, Profile::Win10);
    assert_eq!(cat.volumes.len(), 1);
    let v = &cat.volumes[0];
    assert_eq!(v.name, "Stripe2Col");
    assert_eq!(v.columns, 2);
    assert_eq!(v.interleave, interleave as u64);
    assert_eq!(v.allocated_slabs, 2);
    assert_eq!(v.total_slabs, 2);
    assert!(!v.thin_provisioned);
    assert_eq!(v.replicas, 1);

    let view = cat.view(10)?;
    let mut reader = view.open(&m)?;
    let mut buf = vec![0u8; 4 * interleave];
    reader.read_exact(&mut buf)?;
    assert!(buf[0..interleave].iter().all(|&b| b == 0xA1));
    assert!(buf[interleave..2 * interleave].iter().all(|&b| b == 0xB2));
    assert!(buf[2 * interleave..3 * interleave].iter().all(|&b| b == 0xC3));
    assert!(buf[3 * interleave..4 * interleave].iter().all(|&b| b == 0xD4));

    // Cross-stripe seek/read check spanning stripe 0 -> stripe 1 boundary.
    reader.seek(SeekFrom::Start(interleave as u64 - 16))?;
    let mut cross = [0u8; 32];
    reader.read_exact(&mut cross)?;
    assert!(cross[..16].iter().all(|&b| b == 0xA1));
    assert!(cross[16..].iter().all(|&b| b == 0xB2));

    // 2) 1-column 2-Way Mirror: matching replicas succeed, single-byte divergence fails explicitly.
    let mirror_slots = build_sdbb_win10_slots(
        pool_guid,
        &[(1, d1_guid, "MirA"), (2, d2_guid, "MirB")],
        20,
        space_guid,
        "Mirror2Way",
        1,
        &[
            (0, 0, 0, 1, 0),
            (0, 0, 1, 2, 0),
        ],
    );
    let m_data = vec![0x7Eu8; 1 << 20];
    let mut m_bad = m_data.clone();
    m_bad[4096] ^= 0x01;
    let mp_a = tmp.path().join("mir_a.vdi");
    let mp_b = tmp.path().join("mir_b.vdi");
    write_sparse_vdi(
        &mp_a,
        vdi_virtual_bytes,
        &[
            (0, build_spacedb_header(pool_guid, d1_guid, &mirror_slots, 99)),
            (slab_block_idx, m_data.clone()),
        ],
    )?;
    write_sparse_vdi(
        &mp_b,
        vdi_virtual_bytes,
        &[
            (0, build_spacedb_header(pool_guid, d2_guid, &mirror_slots, 99)),
            (slab_block_idx, m_bad),
        ],
    )?;

    let mcat = pools::inspect_auto(vec![Stamp::capture(&mp_a)?, Stamp::capture(&mp_b)?], &m)?;
    assert_eq!(mcat.volumes[0].replicas, 2);
    let mut mreader = mcat.view(20)?.open(&m)?;
    // Offset 0..4096 matches -> ok; reading across 4096 must fail (never silently vote).
    let mut head = [0u8; 4096];
    mreader.read_exact(&mut head)?;
    assert!(head.iter().all(|&b| b == 0x7E));
    let mut bad_read = [0u8; 64];
    assert!(mreader.read_exact(&mut bad_read).is_err());
    Ok(())
}
