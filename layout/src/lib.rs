//! Partition metadata and copy-based volume editing. All I/O uses caller-owned streams.
//! Write operations require a disposable, independent, writable copy of the entire image.
//! On any error or cancellation the caller must discard that copy. No device is opened here.
#![forbid(unsafe_code)]

mod allocation;
mod archive;
mod attributes;
mod boot;
mod change;
mod exresize;
mod extresize;
mod extwrite;
mod format;
mod fsck;
mod fsedit;
mod gpt;
mod hfsfmt;
mod mbr;
mod merge;
mod ntfs;
mod probe;
mod serial;
mod types;
mod util;
mod xfsfmt;

pub use archive::{backup, inspect_backup, restore};
pub use boot::{BootReport, CatalogueBoot, catalogue_boot};
pub use fsck::{FsCheckReport, FsCheckSummary, FsFinding, Severity, check_volume};
pub use gpt::{GptRepairMode, TableDiagnosis, diagnose_table, repair_gpt};
pub use probe::{
    CandidateInfo, Confidence, ConflictGroup, ScanAnalysis, analyze_candidates, probe_volume, scan,
    scan_analyzed,
};
use std::collections::HashSet;
use std::io::{Read, Result, Seek, Write};
pub use types::*;
use types::{code, normalize_kind};
use util::*;

pub const MAX_PARTITIONS: u32 = 4096;
const ENTRY_CAP: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Disk {
    pub scheme: Scheme,
    pub sector_size: u32,
    /// Physical length in bytes. All other positions are in logical sectors.
    pub size: u64,
    pub disk_id: String,
    pub partitions: Vec<Partition>,
    pub issues: Vec<String>,
    pub first_usable: u64,
    pub last_usable: u64,
    pub primary_valid: bool,
    pub backup_valid: bool,
    pub using_backup: bool,
    /// Fatal structural conflicts require explicit reconstruction, never implicit discarding.
    pub read_only: bool,
    gpt: gpt::Geometry,
    mbr: mbr::Geometry,
}

impl Disk {
    pub fn new(size: u64, sector_size: u32, scheme: Scheme) -> Result<Self> {
        let n = geometry(size, sector_size)?;
        let gpt = gpt::Geometry::new(n, sector_size);
        let (first, last, id) = match scheme {
            Scheme::Gpt => {
                let lo = gpt.array_sectors(sector_size) + 2;
                ensure(n > 2 * lo - 1, "镜像太小，放不下两份 GPT 和数据区")?;
                (lo, n - lo, new_guid())
            }
            Scheme::Mbr => (
                1,
                (n - 1).min(u64::from(u32::MAX)),
                format!("{:08X}", serial()),
            ),
            Scheme::Raw => (0, n - 1, String::new()),
        };
        Ok(Self {
            scheme,
            sector_size,
            size,
            disk_id: id,
            partitions: Vec::new(),
            issues: Vec::new(),
            first_usable: first,
            last_usable: last,
            primary_valid: false,
            backup_valid: false,
            using_backup: false,
            read_only: false,
            gpt,
            mbr: mbr::Geometry::default(),
        })
    }

    pub fn sectors(&self) -> u64 {
        self.size
            .checked_div(u64::from(self.sector_size))
            .unwrap_or_default()
    }
    pub fn partition(&self, number: u32) -> Result<&Partition> {
        self.partitions
            .iter()
            .find(|p| p.number == number)
            .ok_or_else(|| bad(format!("找不到分区 {number}")))
    }
    pub fn partition_mut(&mut self, number: u32) -> Result<&mut Partition> {
        self.partitions
            .iter_mut()
            .find(|p| p.number == number)
            .ok_or_else(|| bad(format!("找不到分区 {number}")))
    }

    /// All unoccupied sectors, each as (start, count), with EBR sectors removed.
    pub fn free_ranges(&self) -> Vec<(u64, u64)> {
        let mut used: Vec<_> = self
            .partitions
            .iter()
            .filter(|p| p.sectors > 0)
            .map(|p| (p.start, p.start.saturating_add(p.sectors)))
            .collect();
        for pos in self.partitions.iter().filter_map(|p| p.ebr) {
            used.push((pos, pos.saturating_add(1)))
        }
        used.sort_unstable();
        let mut start = self.first_usable;
        let end = self.last_usable.saturating_add(1);
        let mut out = Vec::new();
        for (a, b) in used {
            if start < end.min(a) {
                out.push((start, end.min(a) - start))
            }
            start = start.max(b);
        }
        if start < end {
            out.push((start, end - start))
        }
        out
    }

    pub fn validate(&self) -> Result<()> {
        ensure(
            !self.read_only,
            "存在未解析或冲突的分区信息，请以单独的新分区表重建",
        )?;
        let n = geometry(self.size, self.sector_size)?;
        ensure(
            self.size.is_multiple_of(u64::from(self.sector_size)),
            "镜像末尾存在不完整扇区，禁止直接改表",
        )?;
        ensure(
            self.last_usable < n && self.first_usable <= self.last_usable,
            "可用区域超出磁盘",
        )?;
        ensure(
            self.partitions.len() <= MAX_PARTITIONS as usize,
            "分区条目过多",
        )?;
        let mut numbers = HashSet::new();
        let mut ids = HashSet::new();
        let mut ordered: Vec<_> = self.partitions.iter().collect();
        ordered.sort_by_key(|p| p.start);
        let mut after = self.first_usable;
        for p in ordered {
            ensure(
                p.number != 0 && numbers.insert(p.number),
                "分区编号重复或为零",
            )?;
            ensure(
                p.start >= self.first_usable
                    && p.start <= self.last_usable
                    && p.sectors > 0
                    && p.sectors <= self.last_usable - p.start + 1,
                format!("分区 {} 超出可用区域或长度为零", p.number),
            )?;
            ensure(
                p.start >= after,
                format!("分区 {} 与其他分区重叠", p.number),
            )?;
            after = p.start + p.sectors;
            match self.scheme {
                Scheme::Gpt => {
                    ensure(
                        p.number <= self.gpt.count && !p.logical && p.ebr.is_none(),
                        "GPT 条目编号或逻辑分区属性有误",
                    )?;
                    parse_guid(&p.kind)?;
                    ensure(ids.insert(parse_guid(&p.id)?), "分区 GUID 重复")?;
                    ensure(
                        !p.name.contains('\0') && p.name.encode_utf16().count() <= 36,
                        "GPT 分区名最长为 36 个 UTF-16 单元且不可含空字符",
                    )?;
                }
                Scheme::Mbr => {
                    code(&p.kind)?;
                    ensure(p.end() <= u64::from(u32::MAX), "MBR 分区超出 32 位 LBA")?;
                    ensure(
                        p.logical == (p.number >= 5) && !(p.logical && p.active),
                        "MBR 主分区、逻辑分区或活动标志不一致",
                    )?;
                    ensure(p.logical || p.ebr.is_none(), "主分区不可携带 EBR")?;
                }
                Scheme::Raw => ensure(
                    p.start == 0 && p.sectors == n && p.number == 1,
                    "整卷模式只允许覆盖整个镜像的单一卷",
                )?,
            }
        }
        match self.scheme {
            Scheme::Gpt => {
                parse_guid(&self.disk_id)?;
                self.gpt.check(self)?;
            }
            Scheme::Mbr => {
                ensure(self.first_usable >= 1, "MBR 必须保留 LBA 0")?;
                parse_hex(&self.disk_id)?;
                ensure(
                    self.partitions.iter().filter(|p| p.active).count() <= 1,
                    "只能选一个 MBR 活动分区",
                )?;
                mbr::chain(self)?;
            }
            Scheme::Raw => {}
        }
        Ok(())
    }

    fn insert(
        &mut self,
        start: u64,
        sectors: u64,
        kind: &str,
        name: &str,
        logical: bool,
    ) -> Result<u32> {
        ensure(self.scheme != Scheme::Raw, "请先选择分区表类型")?;
        ensure(
            !logical || self.scheme == Scheme::Mbr,
            "仅 MBR 支持逻辑分区",
        )?;
        let number = if logical {
            5 + self.partitions.iter().filter(|p| p.logical).count() as u32
        } else {
            let cap = if self.scheme == Scheme::Gpt {
                self.gpt.count
            } else {
                4
            };
            (1..=cap)
                .find(|n| !self.partitions.iter().any(|p| p.number == *n))
                .ok_or_else(|| bad("主分区槽已满，请使用逻辑分区或 GPT"))?
        };
        let mut changed = self.clone();
        changed.partitions.push(Partition {
            number,
            start,
            sectors,
            logical,
            ebr: if logical { start.checked_sub(1) } else { None },
            kind: normalize_kind(self.scheme, kind, "")?,
            name: if self.scheme == Scheme::Gpt {
                name.to_owned()
            } else {
                String::new()
            },
            id: if self.scheme == Scheme::Gpt {
                new_guid()
            } else {
                String::new()
            },
            ..Default::default()
        });
        changed.validate()?;
        changed.partitions.sort_by_key(|p| p.start);
        *self = changed;
        Ok(number)
    }

    pub fn add(&mut self, start: u64, sectors: u64, kind: &str, name: &str) -> Result<u32> {
        self.insert(start, sectors, kind, name, false)
    }
    pub fn add_logical(&mut self, start: u64, sectors: u64, kind: &str) -> Result<u32> {
        self.insert(start, sectors, kind, "", true)
    }

    pub fn recover(&mut self, p: &Partition) -> Result<u32> {
        let kind = normalize_kind(self.scheme, &p.kind, &p.fs)?;
        let name = if p.name.is_empty() {
            p.label.as_str()
        } else {
            p.name.as_str()
        };
        let name = if name.encode_utf16().count() > 36 {
            ""
        } else {
            name
        };
        let n = self.add(p.start, p.sectors, &kind, name)?;
        let vol = self.partition_mut(n)?;
        vol.fs = p.fs.clone();
        vol.label = p.label.clone();
        vol.fs_bytes = p.fs_bytes;
        vol.cluster_size = p.cluster_size;
        Ok(n)
    }

    pub fn remove(&mut self, number: u32) -> Result<()> {
        let logical = self.partition(number)?.logical;
        ensure(self.scheme != Scheme::Raw, "整卷模式没有可删除的分区条目")?;
        self.partitions.retain(|p| p.number != number);
        if logical {
            for p in self
                .partitions
                .iter_mut()
                .filter(|p| p.logical && p.number > number)
            {
                p.number -= 1;
            }
        }
        Ok(())
    }

    pub fn set_active(&mut self, number: u32, active: bool) -> Result<()> {
        let part = self.partition(number)?;
        ensure(
            self.scheme == Scheme::Mbr && !part.logical,
            "只能激活 MBR 主分区",
        )?;
        for p in &mut self.partitions {
            if p.number == number {
                p.active = active
            } else if active {
                p.active = false
            }
        }
        Ok(())
    }

    /// 诊断 MBR ↔ GPT 转换前置条件（首尾 GPT 保留空间、EBR 间隔、超 2TiB、类型映射等），
    /// 返回全部阻塞项、精确缺失扇区数及安全预处理建议。
    pub fn diagnose_convert(&self, scheme: Scheme) -> ConvertDiagnostic {
        let mut blockers = Vec::new();
        let mut warnings = Vec::new();
        if self.scheme == scheme {
            if let Err(e) = self.validate() {
                blockers.push(ConvertBlocker {
                    partition: None,
                    reason: format!("当前分区表未通过校验：{e}"),
                    required_sectors: 0,
                    suggestion: "请先修复当前分区表问题".into(),
                });
            }
            return ConvertDiagnostic {
                from: self.scheme,
                to: scheme,
                can_convert: blockers.is_empty(),
                blockers,
                warnings,
            };
        }
        if self.read_only {
            blockers.push(ConvertBlocker {
                partition: None,
                reason: "分区表存在未解决冲突，当前只读".into(),
                required_sectors: 0,
                suggestion: "请先通过修复工具或丢失分区搜索在副本上重建健康分区表".into(),
            });
        }
        if scheme == Scheme::Raw {
            blockers.push(ConvertBlocker {
                partition: None,
                reason: "转换目标必须为 GPT 或 MBR".into(),
                required_sectors: 0,
                suggestion: "请选择 Scheme::Gpt 或 Scheme::Mbr".into(),
            });
            return ConvertDiagnostic {
                from: self.scheme,
                to: scheme,
                can_convert: false,
                blockers,
                warnings,
            };
        }
        if self.scheme == Scheme::Raw && !self.partitions.is_empty() {
            blockers.push(ConvertBlocker {
                partition: None,
                reason: "整卷数据占用 LBA 0，无法原地建立分区表".into(),
                required_sectors: 1,
                suggestion: "请先新建带分区表的目标镜像再复制数据".into(),
            });
        }
        let target = match Self::new(self.size, self.sector_size, scheme) {
            Ok(d) => d,
            Err(e) => {
                blockers.push(ConvertBlocker {
                    partition: None,
                    reason: e.to_string(),
                    required_sectors: 0,
                    suggestion: "磁盘容量不足以容纳目标分区表结构".into(),
                });
                return ConvertDiagnostic {
                    from: self.scheme,
                    to: scheme,
                    can_convert: false,
                    blockers,
                    warnings,
                };
            }
        };

        let mut parts = self.partitions.clone();
        parts.sort_by_key(|p| p.start);
        let step = (1u64 << 20) / u64::from(self.sector_size.max(512));

        match scheme {
            Scheme::Gpt => {
                if parts.len() > target.gpt.count as usize {
                    blockers.push(ConvertBlocker {
                        partition: None,
                        reason: format!(
                            "分区数 {} 超出标准 GPT 条目上限 {}",
                            parts.len(),
                            target.gpt.count
                        ),
                        required_sectors: 0,
                        suggestion: "请先合并或删除多余分区".into(),
                    });
                }
                for p in &parts {
                    if p.start < target.first_usable {
                        let gap = target.first_usable - p.start;
                        let aligned = align(target.first_usable, step.max(1));
                        blockers.push(ConvertBlocker {
                            partition: Some(p.number),
                            reason: format!(
                                "分区 {} 起点 LBA {} 占用主 GPT 区域（需 >= LBA {}）",
                                p.number, p.start, target.first_usable
                            ),
                            required_sectors: gap,
                            suggestion: format!(
                                "请先将分区 {} 至少右移 {gap} 扇区至 LBA {}（建议 1 MiB 对齐至 LBA {aligned}）",
                                p.number, target.first_usable
                            ),
                        });
                    }
                    if p.end() > target.last_usable {
                        let gap = p.end() - target.last_usable;
                        blockers.push(ConvertBlocker {
                            partition: Some(p.number),
                            reason: format!(
                                "分区 {} 结束 LBA {} 占用盘尾备份 GPT 区域（需 <= LBA {}）",
                                p.number, p.end(), target.last_usable
                            ),
                            required_sectors: gap,
                            suggestion: format!(
                                "请先将分区 {} 至少收缩 {gap} 扇区，或扩容磁盘镜像尾部以预留备份 GPT 空间",
                                p.number
                            ),
                        });
                    }
                    if normalize_kind(Scheme::Gpt, &p.kind, &p.fs).is_err() {
                        blockers.push(ConvertBlocker {
                            partition: Some(p.number),
                            reason: format!("分区 {} 的 MBR 类型 {} 缺少明确的 GPT GUID 映射", p.number, p.kind),
                            required_sectors: 0,
                            suggestion: "请先确认并调整该分区类型后再转换".into(),
                        });
                    }
                    if p.active {
                        warnings.push(format!(
                            "MBR 活动分区 {} 转换为 GPT 后将记录为 Legacy BIOS Bootable 属性，系统 UEFI 引导需另行配置 ESP 分区",
                            p.number
                        ));
                    }
                }
            }
            Scheme::Mbr => {
                let extended = parts.len() > 4;
                if self.sectors() > u64::from(u32::MAX) {
                    warnings.push(
                        "磁盘总容量超过 MBR 32 位 LBA 上限（2 TiB @ 512B），超界空间在 MBR 下不可寻址".into(),
                    );
                }
                for (i, p) in parts.iter().enumerate() {
                    if p.end() > u64::from(u32::MAX) {
                        blockers.push(ConvertBlocker {
                            partition: Some(p.number),
                            reason: format!(
                                "分区 {} 末扇区 LBA {} 超出 MBR 32 位上限 ({})",
                                p.number,
                                p.end(),
                                u32::MAX
                            ),
                            required_sectors: p.end() - u64::from(u32::MAX),
                            suggestion: "MBR 无法寻址 2 TiB 以上分区，请保持 GPT 或将分区缩移至 32 位 LBA 范围内".into(),
                        });
                    }
                    if normalize_kind(Scheme::Mbr, &p.kind, &p.fs).is_err() {
                        blockers.push(ConvertBlocker {
                            partition: Some(p.number),
                            reason: format!("分区 {} 的 GPT 类型 {} 缺少明确的 MBR 类型码映射", p.number, p.kind),
                            required_sectors: 0,
                            suggestion: "如为 MSR/APFS 等 GPT 专属分区，需先移除或确认映射后转换".into(),
                        });
                    }
                    if extended && i >= 3 {
                        let ebr_lba = p.start.saturating_sub(1);
                        let collides = parts.iter().any(|o| o.start <= ebr_lba && o.end() >= ebr_lba);
                        if p.start <= 1 || collides {
                            blockers.push(ConvertBlocker {
                                partition: Some(p.number),
                                reason: format!(
                                    "超过 4 个分区时分区 {} 需转为逻辑分区，但紧邻其前的 LBA {} 已被占用，缺少 EBR 扇区",
                                    p.number, ebr_lba
                                ),
                                required_sectors: 1,
                                suggestion: format!(
                                    "请在分区 {} 之前至少腾出 1 个空闲扇区（建议 1 MiB）以存放 EBR",
                                    p.number
                                ),
                            });
                        }
                    }
                    if !p.name.is_empty() {
                        warnings.push(format!(
                            "分区 {} 的 GPT 名称「{}」在 MBR 中无对应字段，转换后不会保留",
                            p.number, p.name
                        ));
                    }
                }
                if extended {
                    warnings.push(
                        "分区数超过 4 个，第 4 个及之后的分区将在 MBR 中自动转为扩展分区内的逻辑分区".into(),
                    );
                }
            }
            Scheme::Raw => unreachable!(),
        }

        ConvertDiagnostic {
            from: self.scheme,
            to: scheme,
            can_convert: blockers.is_empty(),
            blockers,
            warnings,
        }
    }

    /// Change the in-memory table type. No file system is relocated or resized.
    pub fn convert(&mut self, scheme: Scheme) -> Result<()> {
        if self.scheme == scheme {
            return self.validate();
        }
        ensure(!self.read_only, "分区表尚有冲突，请先重建")?;
        ensure(scheme != Scheme::Raw, "转换目标须为 GPT 或 MBR")?;
        ensure(
            self.scheme != Scheme::Raw || self.partitions.is_empty(),
            "整卷数据占用 LBA 0，请先复制到新分区",
        )?;
        let mut d = Self::new(self.size, self.sector_size, scheme)?;
        let mut parts = self.partitions.clone();
        parts.sort_by_key(|p| p.start);
        let extended = parts.len() > 4;
        for (i, part) in parts.into_iter().enumerate() {
            let hidden = part.hidden();
            let mut p = part.clone();
            p.number = i as u32 + 1;
            p.kind = normalize_kind(scheme, &part.kind, &part.fs)?;
            p.ebr = None;
            p.logical = false;
            if scheme == Scheme::Gpt {
                p.id = new_guid();
                p.name = String::new();
                p.attrs = if part.active { 4 } else { 0 };
                p.active = false;
            } else {
                p.id.clear();
                p.name.clear();
                p.active = part.attrs & 4 != 0;
                p.attrs = 0;
                if extended && i >= 3 {
                    p.logical = true;
                    p.number += 1;
                    p.ebr = p.start.checked_sub(1)
                }
            }
            if hidden {
                p.set_hidden(true)?
            }
            d.partitions.push(p)
        }
        d.validate()?;
        *self = d;
        Ok(())
    }

    /// Plan equally sized, 1 MiB-aligned partitions. Formatting is an explicit separate operation.
    pub fn quick(&mut self, count: u32) -> Result<()> {
        ensure(self.scheme != Scheme::Raw, "请先选择分区表类型")?;
        ensure((1..=128).contains(&count), "快速分区数量应为 1–128")?;
        let mut d = Self::new(self.size, self.sector_size, self.scheme)?;
        let step = 1_048_576 / u64::from(self.sector_size);
        let start = align(d.first_usable, step);
        let end = d.last_usable + 1;
        let ext = self.scheme == Scheme::Mbr && count > 4;
        let pieces = u64::from(count);
        let units = end.saturating_sub(start) / step;
        let gaps = if ext { pieces - 3 } else { 0 };
        ensure(
            units >= pieces + gaps,
            "空间不足，每个分区至少需要 1 MiB 对齐空间",
        )?;
        let each = (units - gaps) / pieces * step;
        let mut base = start;
        for i in 0..count {
            let logical = ext && i >= 3;
            if logical {
                base += step
            }
            let len = if i + 1 == count { end - base } else { each };
            d.insert(base, len, "", &format!("Data {}", i + 1), logical)?;
            base += len;
        }
        *self = d;
        Ok(())
    }

    /// Serialize a validated in-memory table. Always write a disposable copy.
    pub fn save(&self, rw: &mut (impl Read + Write + Seek)) -> Result<()> {
        self.validate()?;
        match self.scheme {
            Scheme::Gpt => gpt::save(self, rw)?,
            Scheme::Mbr => mbr::save(self, rw)?,
            Scheme::Raw => ensure(!self.partitions.is_empty(), "尚未选择分区表类型")?,
        }
        rw.flush()
    }
}

/// Inspect both GPT copies, then a legacy MBR or a file system starting at byte 0.
pub fn read(r: &mut (impl Read + Seek), size: u64, sector_size: u32) -> Result<Disk> {
    let mut d = read_table(r, size, sector_size)?;
    if d.scheme == Scheme::Raw && !d.read_only {
        if let Ok(Some(mut p)) = probe_volume(r, size, sector_size, 0) {
            p.number = 1;
            p.sectors = d.sectors();
            p.kind.clear();
            d.partitions.push(p)
        }
    } else {
        probe::populate(&mut d, r);
    }
    for p in &d.partitions {
        if !p.aligned_4k(sector_size) {
            d.issues
                .push(format!("分区 {} 的起点未按 4 KiB 对齐", p.number))
        }
        if p.fs_bytes
            .is_some_and(|len| len > p.sectors.saturating_mul(u64::from(sector_size)))
        {
            d.issues
                .push(format!("分区 {} 的文件系统声明长度大于分区", p.number))
        }
    }
    Ok(d)
}

fn read_table(r: &mut (impl Read + Seek), size: u64, ss: u32) -> Result<Disk> {
    let n = geometry(size, ss)?;
    let sector = get(r, 0, ss as usize)?;
    let signed = u16le(&sector, 510) == 0xaa55;
    let entries = &sector[446..510];
    let protective = signed && entries.as_chunks::<16>().0.iter().any(|e| e[4] == 0xee);
    let normal = signed
        && entries
            .as_chunks::<16>()
            .0
            .iter()
            .any(|e| !matches!(e[4], 0 | 0xee) && matches!(e[0], 0 | 0x80) && u32le(e, 12) > 0);
    let mut d = if let Some(d) = gpt::load(r, size, ss, &sector, protective, normal)? {
        d
    } else if protective {
        let mut d = Disk::new(size, ss, Scheme::Raw)?;
        d.read_only = true;
        d.issues
            .push("保护 MBR 存在，两份 GPT 均未通过校验。可搜索卷并在副本重建".to_owned());
        d
    } else if signed && n > 1 && !probe::is_vbr(&sector) {
        mbr::load(r, size, ss, &sector)?
    } else {
        Disk::new(size, ss, Scheme::Raw)?
    };
    if !size.is_multiple_of(u64::from(ss)) {
        d.issues.push("末尾存在不完整扇区".to_owned());
        d.read_only = true
    }
    if !d.read_only
        && let Err(err) = d.validate()
    {
        d.issues.push(err.to_string())
    }
    Ok(d)
}
