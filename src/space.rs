//! Clear only verified extents of a private output image. A missing/dirty
//! bitmap or a conflicting live file mapping aborts the entire transaction.
use crate::flow::Meter;
use anyhow::{Context, Result, ensure};
use layout::{Disk, Partition};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};
use volumes::{Allocation, Catalog};

/// 离线镜像空闲空间或已释放文件簇的安全覆写模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WipeMode {
    /// 单遍全 0x00 覆写并逐字节回读校验。
    #[default]
    Zero,
    /// 单遍全 0xFF 覆写并逐字节回读校验。
    Ones,
    /// 单遍指定常量字节覆写并逐字节回读校验。
    Byte(u8),
    /// 单遍伪随机字节覆写并逐字节回读校验。
    PseudoRandom,
    /// DoD 5220.22-M 3 遍参考模式（0x00 → 0xFF → 伪随机，末遍逐字节回读）。
    Dod3Pass,
    /// GB/T 46864-2025 参考 3 遍模式（0xFF → 0x00 → 伪随机，末遍逐字节回读）。
    Gb46864Ref,
}

impl WipeMode {
    pub fn describe(self) -> String {
        match self {
            Self::Zero => "单遍清零 (0x00)".into(),
            Self::Ones => "单遍全 FF (0xFF)".into(),
            Self::Byte(b) => format!("单遍填充 (0x{b:02X})"),
            Self::PseudoRandom => "单遍伪随机覆写".into(),
            Self::Dod3Pass => "DoD 5220.22-M 3 遍覆写".into(),
            Self::Gb46864Ref => "GB/T 46864 参考 3 遍覆写".into(),
        }
    }

    fn passes(self) -> Vec<PassKind> {
        match self {
            Self::Zero => vec![PassKind::Fill(0x00)],
            Self::Ones => vec![PassKind::Fill(0xFF)],
            Self::Byte(b) => vec![PassKind::Fill(b)],
            Self::PseudoRandom => vec![PassKind::Prng(0x9E37_79B9_7F4A_7C15)],
            Self::Dod3Pass => vec![
                PassKind::Fill(0x00),
                PassKind::Fill(0xFF),
                PassKind::Prng(0xD0D3_5220_224D_0003),
            ],
            Self::Gb46864Ref => vec![
                PassKind::Fill(0xFF),
                PassKind::Fill(0x00),
                PassKind::Prng(0x4686_4202_5000_0003),
            ],
        }
    }
}

#[derive(Clone, Copy)]
enum PassKind {
    Fill(u8),
    Prng(u64),
}

fn fill_prng(buf: &mut [u8], seed: u64, offset: u64) {
    let mut state = seed ^ offset.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

struct Plan {
    map: Allocation,
    files: Catalog,
    start: u64,
    end: u64,
}
impl Plan {
    fn inspect(w: &mut File, p: &Partition, sector: u32, m: &Meter) -> Result<Self> {
        ensure!(
            matches!(
                p.fs.as_str(),
                "FAT12"
                    | "FAT16"
                    | "FAT32"
                    | "exFAT"
                    | "NTFS"
                    | "ext2"
                    | "ext3"
                    | "ext4"
                    | "Btrfs"
                    | "XFS"
                    | "HFS+"
                    | "HFSX"
            ),
            "该文件系统尚不支持清理空闲块"
        );
        let start = p.start.checked_mul(sector as u64).context("分区起点越界")?;
        let len = p
            .sectors
            .checked_mul(sector as u64)
            .context("分区长度越界")?;
        let end = start.checked_add(len).context("分区范围越界")?;
        ensure!(end <= w.metadata()?.len(), "分区超出镜像");
        let plan = Self::read(w, start, len, m)?;
        ensure!(plan.map.fs == p.fs, "分区类型与分配表不符");
        Ok(plan)
    }
    fn read<R: Read + Seek>(w: &mut R, start: u64, len: u64, m: &Meter) -> Result<Self> {
        let end = start.checked_add(len).context("分区范围越界")?;
        m.begin("校验分配表与保留区", 0, false);
        let map = volumes::allocation_with_progress(w, start, len, 1, &m.stop, |n, t| {
            m.progress(n, t);
        })?;
        ensure!(
            map.warnings.is_empty(),
            "分配信息有异常，已停止。{}",
            map.warnings.join("，")
        );
        ensure!(
            map.block_size > 0
                && map.used_bytes > 0
                && map.used_bytes.checked_add(map.free_bytes) == Some(len),
            "分配表与分区信息不一致"
        );
        m.begin("检查在用文件与目录", 0, false);
        let files = volumes::scan_with_progress(
            w,
            start,
            len,
            &volumes::ScanOptions {
                max_entries: 1_000_000,
                max_records: 8_000_000,
                max_catalog_bytes: 512 << 20,
                max_metadata_bytes: 16 << 30,
                ..Default::default()
            },
            &m.stop,
            |p| {
                m.progress(p.records, p.total_records);
            },
        )?;
        ensure!(
            !files.truncated && files.warnings.is_empty() && files.info.fs == map.fs,
            "目录不完整或存在错误，已停止。{}",
            files.warnings.join("，")
        );
        for e in &files.entries {
            m.check()?;
            if e.deleted {
                continue;
            }
            ensure!(
                e.is_dir || e.size == 0 || e.readable(),
                "在用文件缺少完整映射，已停止。{}",
                e.path
            );
            if let Some(off) = e.metadata_offset {
                ensure!(
                    map.retains(off, 1),
                    "目录记录位于空闲范围，已停止。{}",
                    e.path
                );
            }
            for f in e.fragments() {
                if let Some(off) = f.offset {
                    ensure!(
                        map.retains(off, f.len),
                        "存在与在用文件重叠的空闲块，已停止。{}",
                        e.path
                    );
                }
            }
        }
        Ok(Self {
            map,
            files,
            start,
            end,
        })
    }
    fn gaps(&self) -> Result<Vec<(u64, u64)>> {
        let mut runs = Vec::new();
        let mut pos = self.start;
        let mut free = 0;
        for &(at, size) in &self.map.ranges {
            ensure!(
                at >= pos && at <= self.end && size > 0 && size <= self.end - at,
                "分配表返回的已用范围异常"
            );
            if at > pos {
                runs.push((pos, at - pos));
                free += at - pos;
            }
            pos = at + size;
        }
        if pos < self.end {
            runs.push((pos, self.end - pos));
            free += self.end - pos;
        }
        ensure!(
            free == self.map.free_bytes
                && runs
                    .iter()
                    .all(|(_, n)| n.is_multiple_of(self.map.block_size as u64)),
            "空闲范围与分配单元不符"
        );
        Ok(runs)
    }
}

/// The same consistency checks are used for zeroing and selective backups.
/// A damaged or ambiguous allocation map must never remove data silently.
pub(crate) fn checked_map<R: Read + Seek>(
    r: &mut R,
    start: u64,
    len: u64,
    m: &Meter,
) -> Result<Allocation> {
    let plan = Plan::read(r, start, len, m)?;
    plan.gaps()?;
    Ok(plan.map)
}

fn wipe_and_check(
    w: &mut File,
    ranges: &[(u64, u64)],
    mode: WipeMode,
    m: &Meter,
) -> Result<()> {
    let total = ranges
        .iter()
        .try_fold(0u64, |a, (_, n)| a.checked_add(*n))
        .context("长度越界")?;
    let passes = mode.passes();
    let pass_count = passes.len();
    let mut block = vec![0u8; 1 << 20];
    let mut verify_buf = vec![0u8; 1 << 20];

    for (idx, pass) in passes.iter().copied().enumerate() {
        m.begin(
            format!("第 {}/{pass_count} 遍覆写（{}）", idx + 1, mode.describe()),
            total,
            true,
        );
        let mut done = 0u64;
        for &(at, len) in ranges {
            w.seek(SeekFrom::Start(at))?;
            let mut rest = len;
            while rest > 0 {
                m.check()?;
                let step = rest.min(block.len() as u64) as usize;
                let cur_off = at + (len - rest);
                match pass {
                    PassKind::Fill(byte) => block[..step].fill(byte),
                    PassKind::Prng(seed) => fill_prng(&mut block[..step], seed, cur_off),
                }
                w.write_all(&block[..step])?;
                rest -= step as u64;
                done += step as u64;
                m.progress(done, total);
            }
        }
        w.flush()?;
    }

    // 末遍逐字节回读核验，确保写入结果准确落盘。
    let last_pass = *passes.last().expect("at least one wipe pass");
    m.begin("逐字节回读安全覆写区域", total, true);
    let mut done = 0u64;
    for &(at, len) in ranges {
        w.seek(SeekFrom::Start(at))?;
        let mut rest = len;
        while rest > 0 {
            m.check()?;
            let step = rest.min(block.len() as u64) as usize;
            let cur_off = at + (len - rest);
            match last_pass {
                PassKind::Fill(byte) => block[..step].fill(byte),
                PassKind::Prng(seed) => fill_prng(&mut block[..step], seed, cur_off),
            }
            w.read_exact(&mut verify_buf[..step])?;
            ensure!(
                verify_buf[..step] == block[..step],
                "安全覆写后回读不符，位置 0x{cur_off:X}"
            );
            rest -= step as u64;
            done += step as u64;
            m.progress(done, total);
        }
    }
    m.check()
}

pub(crate) fn clear(w: &mut File, p: &Partition, sector: u32, m: &Meter) -> Result<()> {
    clear_with(w, p, sector, WipeMode::Zero, m)
}

pub(crate) fn clear_with(
    w: &mut File,
    p: &Partition,
    sector: u32,
    mode: WipeMode,
    m: &Meter,
) -> Result<()> {
    let plan = Plan::inspect(w, p, sector, m)?;
    let gaps = plan.gaps()?;
    drop(plan.files);
    wipe_and_check(w, &gaps, mode, m)?;
    let verify = volumes::allocation(w, plan.start, plan.end - plan.start, 1, &m.stop)?;
    ensure!(
        verify.ranges == plan.map.ranges && verify.fs == plan.map.fs && verify.warnings.is_empty(),
        "清理后分配表发生意外变化"
    );
    Ok(())
}

/// Require that all extents become free after unlink. File data is never
/// overwritten in place while still referenced by the filesystem.
pub(crate) fn erase(w: &mut File, d: &Disk, n: u32, path: &str, m: &Meter) -> Result<()> {
    erase_with(w, d, n, path, WipeMode::Zero, m)
}

pub(crate) fn erase_with(
    w: &mut File,
    d: &Disk,
    n: u32,
    path: &str,
    mode: WipeMode,
    m: &Meter,
) -> Result<()> {
    let p = d.partition(n)?;
    ensure!(
        matches!(
            p.fs.as_str(),
            "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS" | "ext2" | "ext3" | "ext4"
        ),
        "文件清零支持 FAT、exFAT、NTFS 和 ext2/3/4 普通数据簇"
    );
    let before = Plan::inspect(w, p, d.sector_size, m)?;
    let target = format!("/{}", path.replace('\\', "/").trim_start_matches('/'));
    let key = target.to_uppercase();
    ensure!(
        !target.contains(':') && !target.contains('\0'),
        "请使用卷内普通文件路径"
    );
    let mut found = before
        .files
        .entries
        .iter()
        .filter(|e| !e.deleted && e.path.to_uppercase() == key);
    let e = found.next().context("未找到文件，请使用完整路径")?;
    ensure!(
        e.readable() && e.path == target && found.next().is_none(),
        "文件路径有歧义、大小写不符或数据不完整"
    );
    if p.fs == "NTFS" {
        let streams = format!("{key}:");
        ensure!(
            !before
                .files
                .entries
                .iter()
                .any(|r| !r.deleted && r.path.to_uppercase().starts_with(&streams)),
            "存在其他 NTFS 数据流，已停止"
        );
    }
    let parts = if p.fs.starts_with("FAT") {
        before.files.fat_file_ranges(&target)?
    } else {
        e.fragments()
    };
    let mut runs = Vec::new();
    let mut total = 0u64;
    for f in parts {
        let at = f.offset.context("常驻、稀疏或压缩数据不支持清零")?;
        ensure!(
            f.kind == "数据"
                && f.len > 0
                && f.len.is_multiple_of(before.map.block_size as u64)
                && before.map.retains(at, f.len),
            "未找到完整、独占的文件数据簇"
        );
        total = total.checked_add(f.len).context("文件长度越界")?;
        runs.push((at, f.len));
    }
    ensure!(total >= e.size, "文件数据簇不完整");
    runs.sort_unstable();
    ensure!(
        runs.windows(2).all(|v| v[0].0 + v[0].1 <= v[1].0),
        "文件片段互相重叠"
    );
    let old_bytes = before.map.free_bytes;
    drop(before);
    d.delete(w, n, &target)?;
    let after = Plan::inspect(w, p, d.sector_size, m)?;
    ensure!(
        !after
            .files
            .entries
            .iter()
            .any(|e| !e.deleted && e.path.to_uppercase() == key),
        "删除后仍能找到该文件"
    );
    ensure!(
        after.map.free_bytes >= old_bytes.checked_add(total).context("分区大小越界")?,
        "删除后数据簇没有完整释放，可能存在硬链接"
    );
    let empty = after.gaps()?;
    for &(at, len) in &runs {
        let i = empty.partition_point(|(start, _)| *start <= at);
        ensure!(
            i != 0 && empty[i - 1].0 + empty[i - 1].1 >= at + len,
            "目标簇仍被使用，清零已取消"
        );
    }
    wipe_and_check(w, &runs, mode, m)
}
