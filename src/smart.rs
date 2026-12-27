//! Smart filesystem-aware cloning (single-volume allocated clone, cross-capacity
//! whole-disk cloning with GPT backup header relocation) and multi-pass secure
//! sector wiping on isolated image copies.
use crate::{flow::*, media::Media, scan::Span};
use anyhow::{Context, Result, bail, ensure};
use layout::{Disk, Scheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

/// Copy a static filesystem without its free clusters. Allocated ranges include all known metadata.
pub fn allocated(media: &Media, s: &Span, path: &Path, check: bool, m: &Meter) -> Result<String> {
    media.source.protect(path)?;
    ensure!(
        media.source.physical().is_none(),
        "按分配位图克隆需要静态来源，请先制作整卷镜像"
    );
    let mut r = media.source.open(m)?;
    m.begin("核对文件系统分配信息", 0, true);
    let a =
        volumes::allocation_with_progress(&mut r, s.start, s.len, 1024, &m.stop, |done, total| {
            m.progress(done, total);
        })?;
    ensure!(a.used_bytes > 0 && a.used_bytes <= s.len, "分配范围无效");
    new_file(path, |w| {
        w.set_len(s.len)?;
        let mut buf = vec![0; 2 << 20];
        let mut pos = s.start;
        let mut done = 0;
        m.begin("克隆已分配区间", a.used_bytes, true);
        for (start, n) in &a.ranges {
            ensure!(
                *start >= pos && start.checked_add(*n).is_some_and(|e| e <= s.start + s.len),
                "克隆范围越界或重叠"
            );
            r.seek(SeekFrom::Start(*start))?;
            w.seek(SeekFrom::Start(*start - s.start))?;
            let mut rem = *n;
            while rem > 0 {
                m.check()?;
                let len = rem.min(buf.len() as u64) as usize;
                r.read_exact(&mut buf[..len])?;
                w.write_all(&buf[..len])?;
                rem -= len as u64;
                done += len as u64;
                m.progress(done, a.used_bytes);
            }
            pos = start + n;
        }
        ensure!(done == a.used_bytes, "实际写入字节数不匹配");
        w.sync_all()?;
        if check {
            m.begin("回读已分配区间", a.used_bytes, true);
            let mut q = vec![0; 2 << 20];
            let mut checked = 0;
            for (start, n) in &a.ranges {
                r.seek(SeekFrom::Start(*start))?;
                w.seek(SeekFrom::Start(*start - s.start))?;
                let mut rem = *n;
                while rem > 0 {
                    m.check()?;
                    let len = rem.min(buf.len() as u64) as usize;
                    r.read_exact(&mut buf[..len])?;
                    w.read_exact(&mut q[..len])?;
                    ensure!(q[..len] == buf[..len], "区间回读失败，位置 {start}");
                    rem -= len as u64;
                    checked += len as u64;
                    m.progress(checked, a.used_bytes);
                }
            }
        }
        m.check()?;
        Ok(format!(
            "{}  已复制 {}，跳过 {} 个未分配字节\n{}",
            a.fs,
            bytes(a.used_bytes),
            s.len - done,
            a.warnings.join("\n")
        ))
    })
}

// ---------------------------------------------------------------------------
// Cross-capacity smart disk cloning (larger or smaller accommodating targets)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloneSizeMode {
    Exact,
    ExpandToLarger,
    ShrinkToSmaller,
}
impl CloneSizeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Exact => "等容克隆",
            Self::ExpandToLarger => "扩容克隆（源盘 → 更大目标盘）",
            Self::ShrinkToSmaller => "缩容适配克隆（源盘 → 更小可容纳目标盘）",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SmartCloneOptions {
    /// Target disk image capacity in bytes (must be a multiple of source sector size).
    pub target_bytes: u64,
    /// When true, copy only allocated clusters for clean supported filesystems.
    pub allocated_only: bool,
    /// When expanding a GPT disk, relocate backup GPT to target tail and extend usable LBA.
    pub expand_gpt_usable: bool,
    /// When shrinking and trailing partitions exceed target tail, compact inter-partition gaps
    /// for non-active basic partitions (updating FAT/exFAT/NTFS HiddenSectors automatically).
    pub compact_partitions: bool,
    /// Read back and verify per-partition SHA-256 and target partition table integrity.
    pub verify: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PartitionCloneEntry {
    pub number: u32,
    pub name: String,
    pub kind: String,
    pub fs: String,
    pub src_start_lba: u64,
    pub dst_start_lba: u64,
    pub sectors: u64,
    pub relocated: bool,
    pub used_bytes: u64,
    pub skipped_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SmartClonePlan {
    pub scheme: String,
    pub mode: CloneSizeMode,
    pub source_bytes: u64,
    pub target_bytes: u64,
    pub sector_size: u32,
    pub min_target_bytes: u64,
    pub gpt_backup_lba: Option<u64>,
    pub partitions: Vec<PartitionCloneEntry>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SmartCloneReport {
    pub plan: SmartClonePlan,
    pub copied_bytes: u64,
    pub skipped_bytes: u64,
    pub gpt_backup_valid: bool,
    pub verified: bool,
}

fn gpt_tail_sectors(sector_size: u32) -> u64 {
    // 128 entries * 128 bytes = 16384 bytes for backup entry array + 1 sector backup header.
    16384u64.div_ceil(u64::from(sector_size)) + 1
}

fn gpt_head_sectors(sector_size: u32) -> u64 {
    // LBA 0 PMBR + LBA 1 Primary GPT header + 16384 B entry array.
    2 + 16384u64.div_ceil(u64::from(sector_size))
}

fn patch_hidden_sectors(w: &mut File, part_start_bytes: u64, part_len: u64, dst_lba: u64, sector_size: u32, fs: &str) -> Result<()> {
    let hidden = u32::try_from(dst_lba).unwrap_or(u32::MAX);
    let sec = u64::from(sector_size);
    match fs {
        "NTFS" => {
            let mut vbr = read_at(w, part_start_bytes, sector_size as usize)?;
            if &vbr[3..11] == b"NTFS    " {
                vbr[28..32].copy_from_slice(&hidden.to_le_bytes());
                w.seek(SeekFrom::Start(part_start_bytes))?;
                w.write_all(&vbr)?;
                let backup_at = part_start_bytes + part_len - sec;
                let bak = read_at(w, backup_at, sector_size as usize)?;
                if &bak[3..11] == b"NTFS    " {
                    w.seek(SeekFrom::Start(backup_at))?;
                    w.write_all(&vbr)?;
                }
            }
        }
        "FAT12" | "FAT16" | "FAT32" => {
            let mut vbr = read_at(w, part_start_bytes, sector_size as usize)?;
            vbr[28..32].copy_from_slice(&hidden.to_le_bytes());
            w.seek(SeekFrom::Start(part_start_bytes))?;
            w.write_all(&vbr)?;
            if fs == "FAT32" {
                let bak_sec = u16::from_le_bytes([vbr[50], vbr[51]]) as u64;
                if bak_sec > 0 && bak_sec * sec < part_len {
                    w.seek(SeekFrom::Start(part_start_bytes + bak_sec * sec))?;
                    w.write_all(&vbr)?;
                }
            }
        }
        "exFAT" => {
            // exFAT stores PartitionOffset (u64) at offset 64 and checksums sectors 0..11 in sector 11.
            if part_len >= 24 * sec {
                let mut region = read_at(w, part_start_bytes, (12 * sec) as usize)?;
                if &region[3..11] == b"EXFAT   " {
                    region[64..72].copy_from_slice(&dst_lba.to_le_bytes());
                    let body = &region[..(11 * sec) as usize];
                    let mut sum = 0u32;
                    for (i, &b) in body.iter().enumerate() {
                        if !matches!(i, 106 | 107 | 112) {
                            sum = sum.rotate_right(1).wrapping_add(u32::from(b));
                        }
                    }
                    for word in region[(11 * sec) as usize..].chunks_exact_mut(4) {
                        word.copy_from_slice(&sum.to_le_bytes());
                    }
                    w.seek(SeekFrom::Start(part_start_bytes))?;
                    w.write_all(&region)?;
                    w.seek(SeekFrom::Start(part_start_bytes + 12 * sec))?;
                    w.write_all(&region)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Build and validate a cross-capacity smart disk cloning plan without touching disk.
pub fn plan_smart_clone(media: &Media, opt: &SmartCloneOptions, m: &Meter) -> Result<SmartClonePlan> {
    m.check()?;
    ensure!(
        media.source.physical().is_none(),
        "异容智能克隆仅支持静态源镜像，请先备份物理盘"
    );
    let ss = media.sector;
    ensure!(matches!(ss, 512 | 4096), "仅支持 512 B 或 4096 B 逻辑扇区");
    ensure!(
        opt.target_bytes >= (2 << 20)
            && opt.target_bytes <= (128u64 << 40)
            && opt.target_bytes.is_multiple_of(u64::from(ss)),
        "目标镜像容量须在 2 MiB 至 128 TiB 之间且按逻辑扇区对齐"
    );

    let mut r = media.source.open(m)?;
    let source = layout::read(&mut r, media.len, ss)?;
    ensure!(
        matches!(source.scheme, Scheme::Gpt | Scheme::Mbr) && !source.read_only,
        "异容智能克隆需要结构完整的 MBR 或 GPT 源分区表"
    );
    source.validate()?;
    if source.scheme == Scheme::Gpt {
        ensure!(
            source.primary_valid || source.backup_valid,
            "源 GPT 主备表均受损，请先执行 GPT 修复"
        );
    }

    let mode = if opt.target_bytes > media.len {
        CloneSizeMode::ExpandToLarger
    } else if opt.target_bytes < media.len {
        CloneSizeMode::ShrinkToSmaller
    } else {
        CloneSizeMode::Exact
    };

    let target_sectors = opt.target_bytes / u64::from(ss);
    let align_sectors = (1u64 << 20) / u64::from(ss);
    let (head_reserve, tail_reserve) = if source.scheme == Scheme::Gpt {
        (gpt_head_sectors(ss).max(align_sectors), gpt_tail_sectors(ss))
    } else {
        (align_sectors.max(2048), 0)
    };
    ensure!(
        target_sectors > head_reserve + tail_reserve,
        "目标磁盘容量不足以容纳分区表"
    );
    let usable_last = target_sectors - 1 - tail_reserve;

    let mut parts = source.partitions.clone();
    parts.sort_by_key(|p| p.start);
    let mut warnings = Vec::new();
    let max_end_in_place = parts.iter().map(|p| p.end() + 1).max().unwrap_or(head_reserve);
    let need_compact = max_end_in_place > usable_last + 1;

    if need_compact && !opt.compact_partitions {
        let min_bytes = (max_end_in_place + tail_reserve) * u64::from(ss);
        bail!(
            "目标容量 {} 小于源盘原位分区尾端所需最小容量 {}（可开启 compact_partitions 紧缩空隙重排）",
            bytes(opt.target_bytes),
            bytes(min_bytes)
        );
    }

    if need_compact && source.scheme == Scheme::Mbr && parts.iter().any(|p| p.logical) {
        bail!("含 MBR 逻辑分区时不支持自动紧缩重排，请先提供足以原位容纳末尾分区的目标容量");
    }

    let mut cursor = head_reserve;
    let mut planned = Vec::with_capacity(parts.len());
    for p in &parts {
        let dst_start = if need_compact {
            ensure!(
                !p.active,
                "分区 {} 为活动引导分区，拒绝在缩容紧缩中移动其起始 LBA",
                p.number
            );
            let aligned = cursor.next_multiple_of(align_sectors).max(head_reserve);
            cursor = aligned
                .checked_add(p.sectors)
                .context("紧缩后分区扇区溢出")?;
            aligned
        } else {
            p.start
        };
        let dst_end = dst_start
            .checked_add(p.sectors)
            .context("目标分区末尾溢出")?;
        if dst_end > usable_last + 1 {
            let total_needed = (cursor.max(dst_end) + tail_reserve) * u64::from(ss);
            bail!(
                "目标容量 {} 仍不足以容纳源盘全部有效分区（至少需要 {}）",
                bytes(opt.target_bytes),
                bytes(total_needed)
            );
        }
        let relocated = dst_start != p.start;
        if relocated {
            warnings.push(format!(
                "分区 {} ({}) 将由 LBA {} 紧缩迁移至 LBA {}，并同步修正引导隐藏扇区",
                p.number, p.fs, p.start, dst_start
            ));
        }
        let p_bytes = p.sectors * u64::from(ss);
        planned.push(PartitionCloneEntry {
            number: p.number,
            name: p.name.clone(),
            kind: p.kind.clone(),
            fs: p.fs.clone(),
            src_start_lba: p.start,
            dst_start_lba: dst_start,
            sectors: p.sectors,
            relocated,
            used_bytes: p_bytes,
            skipped_bytes: 0,
            sha256: String::new(),
        });
    }

    let min_sectors = if opt.compact_partitions {
        let mut c = head_reserve;
        for p in &parts {
            c = c.next_multiple_of(align_sectors).max(head_reserve) + p.sectors;
        }
        c + tail_reserve
    } else {
        max_end_in_place + tail_reserve
    };

    if source.scheme == Scheme::Gpt && mode != CloneSizeMode::Exact {
        warnings.push(format!(
            "GPT 备份分区表与备份头将自动对齐重建至目标盘末尾 LBA {}",
            target_sectors - 1
        ));
    }

    Ok(SmartClonePlan {
        scheme: source.scheme.to_string(),
        mode,
        source_bytes: media.len,
        target_bytes: opt.target_bytes,
        sector_size: ss,
        min_target_bytes: min_sectors * u64::from(ss),
        gpt_backup_lba: (source.scheme == Scheme::Gpt).then_some(target_sectors - 1),
        partitions: planned,
        warnings,
    })
}

/// Clone a whole MBR or GPT disk image to a larger, equal, or smaller accommodating
/// target image, relocating GPT backup tables and optionally skipping free clusters.
pub fn smart_clone_disk(
    media: &Media,
    dest: &Path,
    opt: &SmartCloneOptions,
    m: &Meter,
) -> Result<SmartCloneReport> {
    let mut plan = plan_smart_clone(media, opt, m)?;
    media.source.protect(dest)?;
    let ss = plan.sector_size;
    let sec = u64::from(ss);
    let mut r = media.source.open(m)?;
    let source = layout::read(&mut r, media.len, ss)?;

    let mut target_disk = Disk::new(opt.target_bytes, ss, source.scheme)?;
    if !source.disk_id.is_empty() {
        target_disk.disk_id = source.disk_id.clone();
    }

    for entry in &plan.partitions {
        let src_p = source.partition(entry.number)?;
        let n = if src_p.logical && source.scheme == Scheme::Mbr {
            target_disk.add_logical(entry.dst_start_lba, entry.sectors, &entry.kind)?
        } else {
            target_disk.add(entry.dst_start_lba, entry.sectors, &entry.kind, &entry.name)?
        };
        let dst_p = target_disk.partition_mut(n)?;
        dst_p.attrs = src_p.attrs;
        dst_p.active = src_p.active;
        if source.scheme == Scheme::Gpt && !src_p.id.is_empty() {
            dst_p.id = src_p.id.clone();
        }
    }
    target_disk.validate()?;

    let mut total_copied = 0u64;
    let mut total_skipped = 0u64;

    new_file(dest, |w| {
        w.set_len(opt.target_bytes)?;
        // Preserve MBR bootstrap code when cloning an MBR disk without relocating active partitions.
        if source.scheme == Scheme::Mbr {
            let mbr_code = read_at(&mut r, 0, 440)?;
            w.seek(SeekFrom::Start(0))?;
            w.write_all(&mbr_code)?;
        }
        target_disk.save(w)?;

        let mut buf = vec![0u8; 2 << 20];
        for entry in &mut plan.partitions {
            m.check()?;
            let src_start = entry.src_start_lba * sec;
            let dst_start = entry.dst_start_lba * sec;
            let part_len = entry.sectors * sec;

            let alloc_map = if opt.allocated_only {
                volumes::allocation(&mut r, src_start, part_len, 64, &m.stop)
                    .ok()
                    .filter(|a| a.warnings.is_empty() && a.used_bytes > 0 && a.used_bytes <= part_len)
            } else {
                None
            };

            if let Some(a) = alloc_map {
                m.begin(
                    format!("智能克隆分区 {}（仅已用区）", entry.number),
                    a.used_bytes,
                    true,
                );
                let mut done = 0u64;
                for (abs_off, n) in &a.ranges {
                    let rel = abs_off - src_start;
                    r.seek(SeekFrom::Start(*abs_off))?;
                    w.seek(SeekFrom::Start(dst_start + rel))?;
                    let mut rem = *n;
                    while rem > 0 {
                        m.check()?;
                        let step = rem.min(buf.len() as u64) as usize;
                        r.read_exact(&mut buf[..step])?;
                        w.write_all(&buf[..step])?;
                        rem -= step as u64;
                        done += step as u64;
                        m.progress(done, a.used_bytes);
                    }
                }
                entry.used_bytes = a.used_bytes;
                entry.skipped_bytes = part_len.saturating_sub(a.used_bytes);
                total_copied += a.used_bytes;
                total_skipped += entry.skipped_bytes;
            } else {
                w.seek(SeekFrom::Start(dst_start))?;
                let sha = pump(
                    &mut r,
                    src_start,
                    part_len,
                    w,
                    m,
                    &format!("克隆分区 {}", entry.number),
                )?;
                entry.used_bytes = part_len;
                entry.skipped_bytes = 0;
                entry.sha256 = sha;
                total_copied += part_len;
            }

            if entry.relocated {
                patch_hidden_sectors(w, dst_start, part_len, entry.dst_start_lba, ss, &entry.fs)?;
            }

            if opt.verify {
                let dst_sha = hash_range(w, dst_start, part_len, m)?;
                if !entry.relocated && entry.skipped_bytes == 0 && !entry.sha256.is_empty() {
                    ensure!(
                        dst_sha == entry.sha256,
                        "分区 {} 回读 SHA-256 校验不一致",
                        entry.number
                    );
                }
                entry.sha256 = dst_sha;
            }
        }

        // Re-save partition table last so GPT primary + relocated backup headers are pristine.
        target_disk.save(w)?;
        w.sync_all()?;

        let check = layout::read(w, opt.target_bytes, ss)?;
        check.validate()?;
        ensure!(
            check.scheme == source.scheme
                && !check.read_only
                && check.issues.is_empty()
                && check.partitions.len() == plan.partitions.len(),
            "目标镜像分区表回读验证失败：{}",
            check.issues.join("；")
        );
        let gpt_backup_valid = if check.scheme == Scheme::Gpt {
            ensure!(
                check.primary_valid && check.backup_valid && !check.using_backup,
                "目标 GPT 主备分区表校验失败"
            );
            true
        } else {
            false
        };
        m.check()?;
        Ok(SmartCloneReport {
            plan,
            copied_bytes: total_copied,
            skipped_bytes: total_skipped,
            gpt_backup_valid,
            verified: opt.verify,
        })
    })
}

// ---------------------------------------------------------------------------
// Multi-pass secure sector wiping on isolated image copies
// ---------------------------------------------------------------------------

/// Secure sector overwrite pattern (applied strictly to new isolated image copies).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WipePattern {
    /// Single-pass all 0x00.
    Zeros,
    /// Single-pass all 0xFF.
    Ones,
    /// Single-pass cryptographically strong pseudo-random bytes (`getrandom`).
    PseudoRandom,
    /// 3-pass DoD 5220.22-M reference pattern: 0x00 -> 0xFF -> PseudoRandom + verify.
    DoD522022M,
    /// 3-pass GB/T 46864 reference overwrite pattern: 0x55 -> 0xAA -> PseudoRandom + verify.
    Gb46864Ref,
    /// Single-pass custom fixed byte.
    Custom(u8),
}
impl WipePattern {
    pub fn label(self) -> String {
        match self {
            Self::Zeros => "单遍全零 (0x00)".into(),
            Self::Ones => "单遍全一 (0xFF)".into(),
            Self::PseudoRandom => "单遍伪随机数据".into(),
            Self::DoD522022M => "3 遍 DoD 5220.22-M 参考模式 (0x00 → 0xFF → 随机)".into(),
            Self::Gb46864Ref => "3 遍国标参考覆写模式 (0x55 → 0xAA → 随机)".into(),
            Self::Custom(b) => format!("单遍自定义字节 (0x{b:02X})"),
        }
    }

    fn passes(self) -> Vec<(Option<u8>, &'static str)> {
        match self {
            Self::Zeros => vec![(Some(0x00), "覆写 0x00")],
            Self::Ones => vec![(Some(0xFF), "覆写 0xFF")],
            Self::PseudoRandom => vec![(None, "覆写伪随机字节")],
            Self::DoD522022M => vec![
                (Some(0x00), "DoD 第 1 遍：覆写 0x00"),
                (Some(0xFF), "DoD 第 2 遍：覆写 0xFF"),
                (None, "DoD 第 3 遍：覆写伪随机字节"),
            ],
            Self::Gb46864Ref => vec![
                (Some(0x55), "国标参考第 1 遍：覆写 0x55"),
                (Some(0xAA), "国标参考第 2 遍：覆写 0xAA"),
                (None, "国标参考第 3 遍：覆写伪随机字节"),
            ],
            Self::Custom(b) => vec![(Some(b), "覆写自定义字节")],
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WipePassReceipt {
    pub pass: usize,
    pub label: String,
    pub bytes_written: u64,
    pub verified: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct WipeReport {
    pub start: u64,
    pub len: u64,
    pub pattern: WipePattern,
    pub passes: Vec<WipePassReceipt>,
    pub final_sha256: String,
    pub boundary_note: String,
}

/// Apply multi-pass secure sector overwriting to `span` on a fresh isolated work
/// copy published atomically to `dest`. Never modifies the original source image
/// or accesses physical disks.
pub fn wipe_image_range(
    src: &Media,
    span: &Span,
    dest: &Path,
    pattern: WipePattern,
    verify_final: bool,
    m: &Meter,
) -> Result<WipeReport> {
    Span::new(span.start, span.len, src.len)?;
    ensure!(
        src.source.physical().is_none(),
        "安全扇区多遍覆写仅作用于独立静态镜像副本，严禁直接写入物理磁盘"
    );
    src.source.protect(dest)?;
    let mut r = src.source.open(m)?;

    new_file(dest, |w| {
        pump(&mut r, 0, src.len, w, m, "复制源镜像至安全擦除副本")?;
        w.flush()?;

        let schedule = pattern.passes();
        let total_passes = schedule.len();
        let mut receipts = Vec::with_capacity(total_passes);
        let mut buf = vec![0u8; 1 << 20];
        let mut expected_last_sha = String::new();

        for (idx, (fixed_byte, label)) in schedule.into_iter().enumerate() {
            m.check()?;
            let is_last = idx + 1 == total_passes;
            m.begin(
                format!("{label} ({}/{})", idx + 1, total_passes),
                span.len,
                true,
            );
            w.seek(SeekFrom::Start(span.start))?;
            if let Some(b) = fixed_byte {
                buf.fill(b);
            }
            let mut hasher = Sha256::new();
            let mut done = 0u64;
            while done < span.len {
                m.check()?;
                let n = (span.len - done).min(buf.len() as u64) as usize;
                if fixed_byte.is_none() {
                    getrandom::fill(&mut buf[..n])
                        .map_err(|_| anyhow::anyhow!("生成加密级伪随机数据失败"))?;
                }
                w.write_all(&buf[..n])?;
                if is_last {
                    hasher.update(&buf[..n]);
                }
                done += n as u64;
                m.progress(done, span.len);
            }
            w.sync_all()?;

            let mut verified = false;
            if is_last {
                expected_last_sha = hex(&hasher.finalize());
                if verify_final {
                    let actual_sha = hash_range(w, span.start, span.len, m)?;
                    ensure!(
                        actual_sha == expected_last_sha,
                        "末遍安全擦除回读校验失败（SHA-256 不匹配）"
                    );
                    if let Some(b) = fixed_byte {
                        let check_head = read_at(w, span.start, 4096.min(span.len as usize))?;
                        ensure!(
                            check_head.iter().all(|&x| x == b),
                            "固定模式擦除首部回读不符"
                        );
                    }
                    verified = true;
                }
            }
            receipts.push(WipePassReceipt {
                pass: idx + 1,
                label: label.into(),
                bytes_written: span.len,
                verified,
            });
        }

        m.check()?;
        Ok(WipeReport {
            start: span.start,
            len: span.len,
            pattern,
            passes: receipts,
            final_sha256: expected_last_sha,
            boundary_note: "适用边界说明：本多遍覆写仅作用于新生成的静态镜像副本，确保该副本目标区间不再残留原数据；对物理 SSD 磨损均衡/预留空间（OP）、闪存控制器映射或宿主机 COW/快照文件系统，文件级多遍覆写不构成物理介质不可逆销毁保证，物理销毁请使用硬件安全擦除（NVMe Sanitize / ATA Secure Erase）或物理消磁销毁。".into(),
        })
    })
}
