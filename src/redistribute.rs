//! Transfer capacity between two partitions in one disposable image. Keep
//! the intervening gaps fixed in size and keep the outer two boundaries.
use crate::flow::{Meter, bytes};
use anyhow::{Context, Result, bail, ensure};
use layout::{Disk, Partition, Scheme};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
};

/// 跨分区扩容前置影响评估报告。
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PlanImpact {
    pub feasible: bool,
    pub estimated_relocation_bytes: u64,
    pub donor_min_sectors: Option<u64>,
    pub donor_target_sectors: Option<u64>,
    pub misaligned_partitions: Vec<u32>,
    pub warnings: Vec<String>,
    pub blockers: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Donor {
    Volume(u32),
    Free(u64),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Shift {
    pub number: u32,
    pub start: u64,
    pub count: u64,
    pub next: u64,
    pub size: u64,
    pub fs: String,
    pub id: String,
    kind: String,
    label: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub recipient: u32,
    pub source: Donor,
    pub sectors: u64,
    pub changes: Vec<Shift>,
    disk: String,
    sector: u32,
    total: u64,
    left: bool,
}
pub fn eligible(p: &Partition) -> bool {
    !p.logical
        && !p.active
        && !p.hidden()
        && p.attrs == 0
        && matches!(
            p.kind.as_str(),
            layout::BASIC | "01" | "04" | "06" | "07" | "0B" | "0C" | "0E"
        )
        && matches!(
            p.fs.as_str(),
            "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS"
        )
}

impl Plan {
    pub fn create(d: &Disk, recipient: u32, source: Donor, sectors: u64) -> Result<Self> {
        d.validate()?;
        ensure!(
            !d.read_only && matches!(d.scheme, Scheme::Gpt | Scheme::Mbr) && d.issues.is_empty(),
            "分区表存在问题，或当前是单卷镜像"
        );
        ensure!(
            d.sector_size == 512 || d.sector_size == 4096,
            "不支持此逻辑扇区大小"
        );
        let to = d.partition(recipient)?;
        let (origin, room) = match source {
            Donor::Volume(number) => {
                ensure!(number != recipient, "请选择另一个来源分区");
                let donor = d.partition(number)?;
                (donor.start, donor.sectors.saturating_sub(1))
            }
            Donor::Free(lba) => d
                .free_ranges()
                .into_iter()
                .find(|(at, _)| *at == lba)
                .context("未分配范围已发生变化")?,
        };
        ensure!(sectors > 0 && sectors <= room, "转入容量超出所选来源范围");
        let left = origin < to.start;
        let mut next = d.clone();
        let mut changes = Vec::new();
        let mut affected: Vec<_> = d
            .partitions
            .iter()
            .filter(|p| (origin.min(to.start)..=origin.max(to.start)).contains(&p.start))
            .collect();
        affected.sort_by_key(|v| v.start);
        ensure!(
            !affected.is_empty() && affected.len() <= 32,
            "一次最多调整 32 个分区"
        );
        if !left {
            affected.reverse()
        }
        for p in affected {
            ensure!(
                eligible(p),
                "分区 {} 含不支持的文件系统、特殊用途或保护属性，停止跨区扩容",
                p.number
            );
            ensure!(
                d.sector_size == 512 || p.fs != "NTFS",
                "NTFS 调整要求 512 字节逻辑扇区"
            );
            let shrinking = source == Donor::Volume(p.number);
            let growing = p.number == recipient;
            let count = if shrinking {
                p.sectors.checked_sub(sectors).context("来源分区过小")?
            } else if growing {
                p.sectors.checked_add(sectors).context("目标分区过大")?
            } else {
                p.sectors
            };
            let at = if left && !shrinking {
                p.start.checked_sub(sectors).context("左侧空间不足")?
            } else if !left && !growing {
                p.start.checked_add(sectors).context("右侧空间不足")?
            } else {
                p.start
            };
            if at != p.start {
                ensure!(
                    sectors.is_multiple_of((1 << 20) / d.sector_size as u64),
                    "需要移动分区时，划转容量应为 1 MiB 的整倍数"
                );
                ensure!(
                    p.fs == "exFAT" || at <= u32::MAX as u64,
                    "移动后超出引导扇区可表示的范围"
                );
            }
            let part = next.partition_mut(p.number)?;
            part.start = at;
            part.sectors = count;
            changes.push(Shift {
                number: p.number,
                start: p.start,
                count: p.sectors,
                next: at,
                size: count,
                fs: p.fs.clone(),
                id: p.id.clone(),
                kind: p.kind.clone(),
                label: p.label.clone(),
            });
            // Check every intermediate layout, not just the final shape.
            next.validate()?;
        }
        ensure!(
            changes.last().is_some_and(|v| v.number == recipient),
            "未找到目标分区"
        );
        Ok(Self {
            recipient,
            source,
            sectors,
            changes,
            disk: d.disk_id.clone(),
            sector: d.sector_size,
            total: d.size,
            left,
        })
    }
    pub fn describe(&self) -> String {
        let origin = match self.source {
            Donor::Volume(n) => format!("分区 {n}"),
            Donor::Free(lba) => format!("未分配区 LBA {lba}"),
        };
        let num = self.changes.iter().filter(|c| c.start != c.next).count();
        format!(
            "从 {origin} 向分区 {} 划转 {}，移动 {num} 个分区，逐项核验数据",
            self.recipient,
            bytes(self.sectors * self.sector as u64)
        )
    }

    /// 跨区扩容执行前精细影响评估：核查来源分区可收缩下限、预计数据搬移量、4K 对齐与阻塞项。
    pub fn assess(&self, r: &mut (impl Read + Seek), d: &Disk) -> Result<PlanImpact> {
        let ss = u64::from(self.sector);
        let mut estimated_relocation_bytes = 0u64;
        let mut misaligned_partitions = Vec::new();
        let mut warnings = Vec::new();
        let mut blockers = Vec::new();
        let mut donor_min_sectors = None;
        let mut donor_target_sectors = None;

        for shift in &self.changes {
            if shift.next != shift.start {
                let moved = shift.size.min(shift.count).saturating_mul(ss);
                estimated_relocation_bytes = estimated_relocation_bytes.saturating_add(moved);
            }
            if !((shift.next % 4096) * ss).is_multiple_of(4096) {
                misaligned_partitions.push(shift.number);
                warnings.push(format!("分区 {} 调整后起点 LBA {} 未按 4 KiB 对齐", shift.number, shift.next));
            }
            if shift.size < shift.count {
                donor_target_sectors = Some(shift.size);
                let assessment = d.assess_resize(r, shift.number, shift.size)?;
                donor_min_sectors = Some(assessment.min_sectors);
                estimated_relocation_bytes =
                    estimated_relocation_bytes.saturating_add(assessment.relocation_bytes);
                warnings.extend(assessment.warnings);
                if !assessment.feasible {
                    for b in assessment.blockers {
                        blockers.push(format!("来源分区 {}：{}", shift.number, b.detail));
                    }
                }
            }
        }
        Ok(PlanImpact {
            feasible: blockers.is_empty(),
            estimated_relocation_bytes,
            donor_min_sectors,
            donor_target_sectors,
            misaligned_partitions,
            warnings,
            blockers,
        })
    }

    pub(crate) fn execute(&self, w: &mut File, d: &mut Disk, m: &Meter) -> Result<()> {
        ensure!(
            self == &Self::create(d, self.recipient, self.source, self.sectors)?,
            "待提交的布局已经改变，请重开镜像并重新预览"
        );
        // Hash complete live directory listings before the first data write.
        // Never turn a partial listing into a successful verification.
        let mut before = vec![];
        for item in &self.changes {
            let p = d.partition(item.number)?;
            let label = manifest(w, p, self.sector, m, "调整前")?;
            before.push(label);
        }
        for item in &self.changes {
            let n = item.number;
            m.check()?;
            if item.size < item.count {
                m.begin(format!("缩小来源分区 {n}"), 0, true);
                d.resize(w, n, item.size, |a, b| m.progress(a, b))?;
            }
            if item.next != item.start {
                m.begin(format!("移动分区 {n} 至 LBA {}", item.next), 0, true);
                d.move_partition(w, n, item.next, |a, b| m.progress(a, b))?;
            }
            if item.size > item.count {
                m.begin(format!("扩展目标分区 {n}"), 0, true);
                d.resize(w, n, item.size, |a, b| m.progress(a, b))?;
            }
        }
        m.check()?;
        d.validate()?;
        d.save(w)?;
        w.sync_all()?;
        let checked = layout::read(w, self.total, self.sector)?;
        checked.validate()?;
        ensure!(
            !checked.read_only
                && checked.issues.is_empty()
                && checked.scheme == d.scheme
                && checked.disk_id == self.disk
                && checked.partitions.len() == d.partitions.len(),
            "扩容后的分区表未通过核对"
        );
        if checked.scheme == Scheme::Gpt {
            ensure!(
                checked.primary_valid && checked.backup_valid,
                "扩容后 GPT 主备表校验未通过"
            )
        }
        for p in &d.partitions {
            let same = checked.partition(p.number)?;
            ensure!(
                same.start == p.start
                    && same.sectors == p.sectors
                    && same.kind == p.kind
                    && same.id == p.id
                    && same.name == p.name
                    && same.attrs == p.attrs,
                "分区 {} 的位置或属性不符",
                p.number
            )
        }
        for (item, expected) in self.changes.iter().zip(before) {
            let p = checked.partition(item.number)?;
            ensure!(
                p.start == item.next
                    && p.sectors == item.size
                    && p.fs == item.fs
                    && p.label == item.label,
                "分区 {} 的文件系统或边界未按预览完成",
                item.number
            );
            let current = manifest(w, p, self.sector, m, "调整后")?;
            ensure!(
                current == expected,
                "分区 {} 的文件清单、属性或内容发生变化，已放弃工作副本",
                p.number
            );
        }
        m.check()
    }
}

struct Sink(Sha256);
impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub(crate) fn manifest(
    w: &mut File,
    p: &Partition,
    ss: u32,
    m: &Meter,
    when: &str,
) -> Result<[u8; 32]> {
    m.check()?;
    let at = p.start * ss as u64;
    let n = p.sectors * ss as u64;
    m.begin(format!("{when}检查分区 {} 的分配表", p.number), 0, false);
    let map = volumes::allocation_with_progress(w, at, n, 1, &m.stop, |x, y| {
        m.progress(x, y);
    })?;
    ensure!(
        map.fs == p.fs
            && map.warnings.is_empty()
            && map.used_bytes.checked_add(map.free_bytes) == Some(n),
        "分区 {} 的分配信息不完整。{}",
        p.number,
        map.warnings.join("，")
    );
    m.begin(format!("{when}扫描分区 {} 的目录", p.number), 0, false);
    let data = volumes::scan_with_progress(
        w,
        at,
        n,
        &volumes::ScanOptions {
            max_entries: 500_000,
            max_records: 4_000_000,
            include_streams: true,
            ..Default::default()
        },
        &m.stop,
        |v| {
            m.progress(v.records, v.total_records);
        },
    )?;
    ensure!(
        !data.truncated && data.warnings.is_empty() && data.info.fs == p.fs,
        "分区 {} 的目录存在缺失或冲突。{}",
        p.number,
        data.warnings.join("，")
    );
    let mut hashes = Vec::<[u8; 32]>::with_capacity(data.entries.len());
    let total = data
        .entries
        .iter()
        .filter(|x| !x.deleted && !x.is_dir)
        .try_fold(0u64, |a, b| a.checked_add(b.size))
        .context("核对容量溢出")?;
    ensure!(
        total <= n.saturating_mul(2),
        "检测到异常的文件长度或复杂链接，已停止"
    );
    let mut done = 0u64;
    m.begin(
        format!("{when}核对分区 {} 的文件内容", p.number),
        total,
        true,
    );
    for entry in data.entries {
        m.check()?;
        if entry.deleted {
            continue;
        }
        let mut h = Sink(Sha256::new());
        for text in [
            &entry.path,
            &entry.modified,
            &entry.created,
            &entry.accessed,
            &entry.attributes,
            &entry.short_name,
        ] {
            h.0.update((text.len() as u64).to_le_bytes());
            h.0.update(text.as_bytes())
        }
        h.0.update([entry.is_dir as u8]);
        if !entry.is_dir {
            h.0.update(entry.size.to_le_bytes());
            if !entry.readable() && entry.size != 0 {
                bail!("数据映射不完整。{}", entry.path)
            }
            if entry.size > 0 {
                for run in entry.fragments() {
                    if let Some(pos) = run.offset {
                        ensure!(
                            map.retains(pos, run.len),
                            "文件映射与空闲区重叠。{}",
                            entry.path
                        )
                    }
                }
                let copied = volumes::export_with_progress(w, &entry, &mut h, &m.stop, |n, _| {
                    m.progress(done.saturating_add(n), total);
                })?;
                ensure!(copied == entry.size, "文件读取不完整。{}", entry.path);
                done += copied;
            }
        }
        hashes.push(h.0.finalize().into())
    }
    hashes.sort_unstable();
    let mut result = Sha256::new();
    for v in hashes {
        result.update(v)
    }
    m.check()?;
    Ok(result.finalize().into())
}
