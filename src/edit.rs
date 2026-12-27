//! Changes are executed on private temporary files. No open-for-write path is ever built from the input.
use crate::{
    flow::*,
    media::{Media, Stamp},
    scan::Span,
};
pub use crate::space::WipeMode;
use anyhow::{Context, Result, bail, ensure};
use layout::{Disk, GptRepairMode, Partition, Scheme};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Instant,
};
#[derive(Clone, Debug)]
pub enum Edit {
    Init(Scheme, u32, String),
    Add(u64, u64, String, String, bool),
    System(u64, u64),
    Remove(u32),
    Convert(Scheme),
    Extend(crate::redistribute::Plan),
    Resize(u32, u64),
    Move(u32, u64),
    Split(u32, u64),
    SplitWithFormat {
        number: u32,
        keep_sectors: u64,
        fs: String,
        label: String,
        cluster: u32,
    },
    Merge(u32, u32, String),
    Rename(u32, String, String, u64),
    DiskId(String),
    Active(u32, bool),
    Hidden(u32, bool),
    Format(u32, String, String, u32),
    Label(u32, String),
    Repair,
    RepairGpt(GptRepairMode),
    RepairVolume(u32),
    AlignBackup(u32),
    Recover(Vec<Partition>, Scheme, bool),
    RestoreTable(PathBuf, bool),
    Patch(u64, Vec<u8>),
    Fill(Span, u8),
    RestoreRange(Span, Stamp),
    RestoreImage(Span, Stamp, Option<Stamp>),
    RestorePoint(u32, String, std::sync::Arc<crate::history::Snapshot>),
    Import(u32, String, Stamp),
    ImportTree(u32, std::sync::Arc<crate::folder::Tree>),
    MkDir(u32, String),
    RenameFile(u32, String, String),
    Delete(u32, String),
    EraseFile(u32, String),
    EraseFileWith(u32, String, WipeMode),
    ClearFree(u32),
    ClearFreeWith(u32, WipeMode),
    Logical(u32, bool),
    Serial(u32, u64),
    RestoreBoot(Stamp),
    Bootstrap,
}
impl Edit {
    pub fn describe(&self) -> String {
        match self {
            Self::Init(s, n, fs) => format!("重建 {s} 分区表，分成 {n} 区  {fs}"),
            Self::Add(start, n, kind, name, log) => format!(
                "建立{}分区 {name}，LBA {start} 起，共 {n} 扇区  {kind}",
                if *log { "逻辑" } else { "新" }
            ),
            Self::System(at, len) => format!("LBA {at} 新建 EFI ({len} 扇区) 与 16 MiB MSR"),
            Self::Remove(n) => format!("移除分区 {n} 的表项"),
            Self::Convert(s) => format!("转换分区表为 {s}"),
            Self::Extend(v) => v.describe(),
            Self::Resize(n, v) => format!("将分区 {n} 调整为 {v} 扇区"),
            Self::Move(n, v) => format!("将分区 {n} 移动到 LBA {v}"),
            Self::Merge(n, right, name) => {
                format!("将分区 {right} 的文件迁移到分区 {n} 的 /{name}，随后合并分区")
            }
            Self::Split(n, v) => format!("拆分分区 {n}，保留前 {v} 扇区"),
            Self::SplitWithFormat {
                number,
                keep_sectors,
                fs,
                label,
                ..
            } => {
                if fs.is_empty() {
                    format!("拆分分区 {number}，保留前 {keep_sectors} 扇区")
                } else {
                    format!("拆分分区 {number}（保留 {keep_sectors} 扇区）并格式化右侧为 {fs} {label}")
                }
            }
            Self::Rename(n, name, kind, attr) => {
                format!("修改分区 {n}  名称 {name} ／ 类型 {kind} ／ 属性 {attr:#X}")
            }
            Self::DiskId(v) => format!("更新磁盘标识为 {v}"),
            Self::Active(n, a) => format!("{}活动分区 {n}", if *a { "设置" } else { "取消" }),
            Self::Hidden(n, a) => format!("{}分区 {n}", if *a { "隐藏" } else { "显示" }),
            Self::Format(n, fs, label, _) => format!("格式化分区 {n}  {fs}  {label}"),
            Self::Label(n, s) => format!("修改分区 {n} 卷标为 {s}"),
            Self::AlignBackup(n) => format!("分区 {n} 将 NTFS 备用引导区对齐至分区末尾"),
            Self::RepairVolume(n) => format!("分区 {n} 依据完好副本修复卷引导区"),
            Self::Repair => "重写校验通过的分区表及 GPT 副本".into(),
            Self::RepairGpt(mode) => match mode {
                GptRepairMode::Auto => "自动修复 GPT 主备表与保护性 MBR".into(),
                GptRepairMode::FromPrimary { expand_usable: true } => {
                    "以主 GPT 为准重构盘尾备份表并扩展可用区域至盘尾".into()
                }
                GptRepairMode::FromPrimary {
                    expand_usable: false,
                } => "以主 GPT 为准重构盘尾备份表与保护性 MBR".into(),
                GptRepairMode::FromBackup => "以备份 GPT 为准重构主 GPT 与保护性 MBR".into(),
                GptRepairMode::FixProtectiveMbrOnly => "仅修正 GPT 保护性 MBR".into(),
            },
            Self::Recover(v, s, keep) => format!(
                "{} {s} 表并加入 {} 个候选卷",
                if *keep { "保留" } else { "重建" },
                v.len()
            ),
            Self::RestoreTable(p, boot) => format!(
                "还原分区表  {}  引导扇区 {}",
                p.file_name().unwrap_or_default().to_string_lossy(),
                if *boot { "包含" } else { "跳过" }
            ),
            Self::Patch(at, v) => format!("修改字节 {at} 起的 {} B", v.len()),
            Self::Fill(s, v) => format!("从 {} 起用 {v:02X} 填充 {}", s.start, bytes(s.len)),
            Self::RestoreImage(s, p, base) => format!(
                "还原 {} 到字节 {} 起的工作副本范围 {}{}",
                p.name(),
                s.start,
                bytes(s.len),
                if base.is_some() {
                    "（含基准）"
                } else {
                    ""
                }
            ),
            Self::RestoreRange(s, p) => {
                format!("从 {} 起写入 {}  {}", s.start, p.name(), bytes(s.len))
            }
            Self::RestorePoint(n, fs, point) => format!(
                "工作副本分区 {n} 格式化为 {fs} 后还原 {}",
                point.summary.describe()
            ),
            Self::ImportTree(n, tree) => {
                let (dirs, files) = tree.count();
                format!(
                    "分区 {n}  ·  导入 {}，{dirs} 个目录 / {files} 个文件 / {}",
                    tree.destination,
                    bytes(tree.bytes)
                )
            }
            Self::Import(n, name, p) => format!("将 {} 导入分区 {n}  {name}", p.name()),
            Self::MkDir(n, path) => format!("分区 {n} 新建目录 {path}"),
            Self::RenameFile(n, a, b) => format!("分区 {n} 重命名 {a} → {b}"),
            Self::Delete(n, path) => format!("分区 {n} 移除 {path}"),
            Self::EraseFile(n, path) => format!("分区 {n} 清零文件数据并删除 {path}"),
            Self::EraseFileWith(n, path, mode) => {
                format!("分区 {n} 彻底粉碎 {path}（{}）", mode.describe())
            }
            Self::ClearFree(n) => format!("清零分区 {n} 的未分配簇并回读"),
            Self::ClearFreeWith(n, mode) => {
                format!("安全覆写分区 {n} 未分配空间（{}）", mode.describe())
            }
            Self::Logical(n, b) => format!("将分区 {n} 转成{}分区", if *b { "逻辑" } else { "主" }),
            Self::Serial(n, s) => format!("设置分区 {n} 卷序列号 {s:08X}"),
            Self::Bootstrap => {
                "使用盘序 BIOS 引导程序重建 MBR 前 440 字节，保留磁盘签名与分区表".into()
            }
            Self::RestoreBoot(f) => format!("从 {} 恢复 MBR 引导代码前 440 字节", f.name()),
        }
    }
    fn raw(&self) -> bool {
        matches!(
            self,
            Self::Fill(..)
                | Self::Patch(..)
                | Self::RestoreImage(..)
                | Self::RestoreRange(..)
                | Self::RestoreBoot(_)
        )
    }
}
pub fn table_backup(media: &Media, dest: &Path, boot: bool, m: &Meter) -> Result<usize> {
    media.source.protect(dest)?;
    let mut r = media.source.open(m)?;
    let d = layout::backup(&mut r, media.len, media.sector, boot)?;
    layout::inspect_backup(&d)?;
    m.check()?;
    save(dest, &d)?;
    Ok(d.len())
}
pub fn apply(src: &Media, dest: &Path, ops: &[Edit], m: &Meter) -> Result<()> {
    apply_with_report(src, dest, ops, m).map(|_| ())
}

/// 单步变更执行回执（用于提交日志与故障定位）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StepReceipt {
    pub index: usize,
    pub description: String,
    pub duration_ms: u64,
    pub completed: bool,
}

/// 变更队列原子提交报告（含输入/输出校验摘要、逐步骤回执与日志 CRC32）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CommitReport {
    pub dest: PathBuf,
    pub source_sha256: String,
    pub output_sha256: String,
    pub table_verified: bool,
    pub journal_crc32: u32,
    pub steps: Vec<StepReceipt>,
}

/// 单个分区在变更队列执行前后的精确差异预览。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PartitionDiff {
    pub number: u32,
    pub status: String,
    pub before_start: Option<u64>,
    pub after_start: Option<u64>,
    pub before_sectors: Option<u64>,
    pub after_sectors: Option<u64>,
    pub before_bytes: Option<u64>,
    pub after_bytes: Option<u64>,
    pub before_aligned_4k: Option<bool>,
    pub after_aligned_4k: Option<bool>,
    pub before_fs: String,
    pub after_fs: String,
    pub before_label: String,
    pub after_label: String,
    pub notes: Vec<String>,
}

/// 变更队列提交前的完整影响预览。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueuePreview {
    pub scheme_before: String,
    pub scheme_after: String,
    pub sector_size: u32,
    pub disk_bytes: u64,
    pub steps: Vec<String>,
    pub partitions: Vec<PartitionDiff>,
    pub affected_bytes: u64,
    pub free_bytes_before: u64,
    pub free_bytes_after: u64,
    pub warnings: Vec<String>,
    pub valid: bool,
}

/// 支持撤销/重做与提交前精确预览的变更队列。
#[derive(Clone, Debug, Default)]
pub struct EditQueue {
    ops: Vec<Edit>,
    redo_stack: Vec<Edit>,
}

impl EditQueue {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, op: Edit) -> Result<()> {
        ensure!(self.ops.len() < 256, "待提交变更队列已达 256 项上限");
        self.ops.push(op);
        self.redo_stack.clear();
        Ok(())
    }
    pub fn undo(&mut self) -> Option<Edit> {
        let op = self.ops.pop()?;
        self.redo_stack.push(op.clone());
        Some(op)
    }
    pub fn redo(&mut self) -> Option<Edit> {
        let op = self.redo_stack.pop()?;
        self.ops.push(op.clone());
        Some(op)
    }
    pub fn can_undo(&self) -> bool {
        !self.ops.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }
    pub fn clear(&mut self) {
        self.ops.clear();
        self.redo_stack.clear();
    }
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
    pub fn len(&self) -> usize {
        self.ops.len()
    }
    pub fn redo_len(&self) -> usize {
        self.redo_stack.len()
    }
    pub fn ops(&self) -> &[Edit] {
        &self.ops
    }
    pub fn preview(&self, disk: &Disk) -> Result<QueuePreview> {
        preview(disk, &self.ops)
    }
}

fn free_bytes(d: &Disk) -> u64 {
    let ss = u64::from(d.sector_size);
    d.free_ranges()
        .into_iter()
        .fold(0u64, |acc, (_, n)| acc.saturating_add(n.saturating_mul(ss)))
}

fn diff_disks(
    before: &Disk,
    after: &Disk,
    steps: Vec<String>,
    affected_bytes: u64,
    mut warnings: Vec<String>,
    notes_by_part: &BTreeMap<u32, Vec<String>>,
) -> QueuePreview {
    let ss = u64::from(before.sector_size);
    let mut numbers = std::collections::BTreeSet::new();
    for p in &before.partitions {
        numbers.insert(p.number);
    }
    for p in &after.partitions {
        numbers.insert(p.number);
    }
    let mut partitions = Vec::with_capacity(numbers.len());
    for num in numbers {
        let b = before.partitions.iter().find(|p| p.number == num);
        let a = after.partitions.iter().find(|p| p.number == num);
        let mut notes = notes_by_part.get(&num).cloned().unwrap_or_default();
        let status = match (b, a) {
            (None, Some(ap)) => {
                if !ap.aligned_4k(after.sector_size) {
                    warnings.push(format!("新增分区 {num} 起点未按 4 KiB 对齐"));
                    notes.push("未按 4K 对齐".into());
                }
                "新增".to_owned()
            }
            (Some(_), None) => "删除".to_owned(),
            (Some(bp), Some(ap)) => {
                if !ap.aligned_4k(after.sector_size) {
                    warnings.push(format!("分区 {num} 变更后起点未按 4 KiB 对齐"));
                    notes.push("未按 4K 对齐".into());
                }
                if bp.start != ap.start && bp.sectors != ap.sectors {
                    "移动并调整".to_owned()
                } else if bp.start != ap.start {
                    "移动".to_owned()
                } else if bp.sectors != ap.sectors {
                    "调整大小".to_owned()
                } else if bp.fs != ap.fs
                    || bp.label != ap.label
                    || bp.kind != ap.kind
                    || bp.name != ap.name
                    || bp.attrs != ap.attrs
                    || bp.active != ap.active
                    || !notes.is_empty()
                {
                    "修改".to_owned()
                } else {
                    "不变".to_owned()
                }
            }
            (None, None) => unreachable!(),
        };
        partitions.push(PartitionDiff {
            number: num,
            status,
            before_start: b.map(|p| p.start),
            after_start: a.map(|p| p.start),
            before_sectors: b.map(|p| p.sectors),
            after_sectors: a.map(|p| p.sectors),
            before_bytes: b.map(|p| p.sectors.saturating_mul(ss)),
            after_bytes: a.map(|p| p.sectors.saturating_mul(ss)),
            before_aligned_4k: b.map(|p| p.aligned_4k(before.sector_size)),
            after_aligned_4k: a.map(|p| p.aligned_4k(after.sector_size)),
            before_fs: b.map(|p| p.fs.clone()).unwrap_or_default(),
            after_fs: a.map(|p| p.fs.clone()).unwrap_or_default(),
            before_label: b.map(|p| p.label.clone()).unwrap_or_default(),
            after_label: a.map(|p| p.label.clone()).unwrap_or_default(),
            notes,
        });
    }
    let valid = after.validate().is_ok();
    QueuePreview {
        scheme_before: before.scheme.to_string(),
        scheme_after: after.scheme.to_string(),
        sector_size: before.sector_size,
        disk_bytes: before.size,
        steps,
        partitions,
        affected_bytes,
        free_bytes_before: free_bytes(before),
        free_bytes_after: free_bytes(after),
        warnings,
        valid,
    }
}

/// 针对 `STRAPT01` 分区表备份文件生成还原前后精确分区 Diff 预览（不修改任何磁盘）。
pub fn preview_restore_table(
    disk: &Disk,
    archive_bytes: &[u8],
    include_boot: bool,
) -> Result<QueuePreview> {
    let target = layout::inspect_backup(archive_bytes)?;
    ensure!(
        target.size == disk.size && target.sector_size == disk.sector_size,
        "备份的磁盘容量或逻辑扇区大小与当前镜像不一致"
    );
    let mut warnings = Vec::new();
    if include_boot {
        warnings.push("已选择同时还原各分区首个卷引导扇区，请确认目标卷数据匹配".into());
    }
    let affected = u64::from(disk.sector_size)
        .saturating_mul(if target.scheme == Scheme::Gpt { 68 } else { 2 });
    Ok(diff_disks(
        disk,
        &target,
        vec![format!(
            "还原 {} 分区表备份（{} 个分区）",
            target.scheme,
            target.partitions.len()
        )],
        affected,
        warnings,
        &BTreeMap::new(),
    ))
}

/// 在内存中模拟执行变更队列，返回提交前精确布局预览（LBA、容量、4K 对齐、受影响空间与风险提示）。
pub fn preview(disk: &Disk, ops: &[Edit]) -> Result<QueuePreview> {
    let ss = u64::from(disk.sector_size);
    let mut sim = disk.clone();
    let mut steps = Vec::with_capacity(ops.len());
    let mut warnings = Vec::new();
    let mut notes: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut affected_bytes = 0u64;

    if ops.iter().any(Edit::raw) && !ops.iter().all(Edit::raw) {
        warnings.push("原始扇区操作不能与分区表操作混合在同一批提交中".into());
    }

    for op in ops {
        steps.push(op.describe());
        match op {
            Edit::Init(scheme, count, fs) => {
                sim = Disk::new(disk.size, disk.sector_size, *scheme)?;
                if *count > 0 {
                    sim.quick(*count)?;
                    if !fs.is_empty() {
                        for p in &mut sim.partitions {
                            p.fs = fs.clone();
                            p.label = format!("DATA{}", p.number);
                        }
                    }
                }
                affected_bytes = disk.size;
                warnings.push("重建分区表将清除副本中原有分区结构".into());
            }
            Edit::Add(start, sectors, kind, name, logical) => {
                let num = if *logical {
                    sim.add_logical(*start, *sectors, kind)?
                } else {
                    sim.add(*start, *sectors, kind, name)?
                };
                affected_bytes = affected_bytes.saturating_add(sectors.saturating_mul(ss));
                notes.entry(num).or_default().push("新建未格式化分区".into());
            }
            Edit::System(at, len) => {
                let id = sim.add(*at, *len, layout::ESP, "EFI System")?;
                if let Ok(p) = sim.partition_mut(id) {
                    p.fs = "FAT32".into();
                    p.label = "SYSTEM".into();
                }
                let next = at.checked_add(*len).context("EFI 结束位置溢出")?;
                let msr_len = (16 << 20) / ss;
                let msr = sim.add(next, msr_len, layout::MSR, "Microsoft reserved")?;
                if let Ok(p) = sim.partition_mut(msr) {
                    p.attrs |= layout::NO_DRIVE_LETTER;
                }
                affected_bytes = affected_bytes.saturating_add((len + msr_len).saturating_mul(ss));
            }
            Edit::Remove(n) => {
                if let Ok(p) = sim.partition(*n) {
                    affected_bytes = affected_bytes.saturating_add(p.sectors.saturating_mul(ss));
                }
                sim.remove(*n)?;
                warnings.push(format!("删除分区 {n} 将移除其分区表项"));
            }
            Edit::Convert(scheme) => {
                let diag = sim.diagnose_convert(*scheme);
                warnings.extend(diag.warnings);
                for b in diag.blockers {
                    warnings.push(format!("转换阻塞：{}（{}）", b.reason, b.suggestion));
                }
                sim.convert(*scheme)?;
                affected_bytes = affected_bytes.saturating_add(68 * ss);
            }
            Edit::Extend(plan) => {
                for ch in &plan.changes {
                    let p = sim.partition_mut(ch.number)?;
                    p.start = ch.next;
                    p.sectors = ch.size;
                    affected_bytes = affected_bytes
                        .saturating_add(ch.count.max(ch.size).saturating_mul(ss));
                    notes
                        .entry(ch.number)
                        .or_default()
                        .push(format!("跨区扩容参与项（{} → {} 扇区）", ch.count, ch.size));
                }
                sim.validate()?;
            }
            Edit::Resize(n, sectors) => {
                let p = sim.partition_mut(*n)?;
                let diff = p.sectors.abs_diff(*sectors);
                p.sectors = *sectors;
                sim.validate()?;
                affected_bytes = affected_bytes.saturating_add(diff.saturating_mul(ss));
            }
            Edit::Move(n, new_start) => {
                let p = sim.partition_mut(*n)?;
                let len_bytes = p.sectors.saturating_mul(ss);
                p.start = *new_start;
                if p.logical {
                    p.ebr = new_start.checked_sub(1);
                }
                sim.validate()?;
                affected_bytes = affected_bytes.saturating_add(len_bytes);
            }
            Edit::Split(n, keep) => {
                let p = sim.partition(*n)?.clone();
                ensure!(*keep > 0 && *keep < p.sectors, "保留扇区须小于当前分区");
                sim.partition_mut(*n)?.sectors = *keep;
                let step = (1 << 20) / ss;
                let at = (p.start + *keep).div_ceil(step) * step;
                ensure!(at < p.start + p.sectors, "尾部没有可分配的对齐空间");
                let count = p.start + p.sectors - at;
                let new_num = if p.logical {
                    sim.add_logical(at, count, "07")?
                } else {
                    sim.add(at, count, "", "Data")?
                };
                notes.entry(new_num).or_default().push(format!("由分区 {n} 拆分生成"));
                affected_bytes = affected_bytes.saturating_add(count.saturating_mul(ss));
            }
            Edit::SplitWithFormat {
                number,
                keep_sectors,
                fs,
                label,
                ..
            } => {
                let p = sim.partition(*number)?.clone();
                ensure!(*keep_sectors > 0 && *keep_sectors < p.sectors, "保留扇区须小于当前分区");
                sim.partition_mut(*number)?.sectors = *keep_sectors;
                let step = (1 << 20) / ss;
                let at = (p.start + *keep_sectors).div_ceil(step) * step;
                ensure!(at < p.start + p.sectors, "尾部没有可分配的对齐空间");
                let count = p.start + p.sectors - at;
                let new_num = if p.logical {
                    sim.add_logical(at, count, "07")?
                } else {
                    sim.add(at, count, "", "Data")?
                };
                if !fs.is_empty() {
                    let np = sim.partition_mut(new_num)?;
                    np.fs = fs.clone();
                    np.label = label.clone();
                }
                notes.entry(new_num).or_default().push(format!("由分区 {number} 拆分并格式化"));
                affected_bytes = affected_bytes.saturating_add(count.saturating_mul(ss));
            }
            Edit::Merge(left, right, dir) => {
                let a = sim.partition(*left)?.clone();
                let b = sim.partition(*right)?.clone();
                let total_sectors = b.start + b.sectors - a.start;
                sim.remove(*right)?;
                sim.partition_mut(*left)?.sectors = total_sectors;
                sim.validate()?;
                notes
                    .entry(*left)
                    .or_default()
                    .push(format!("合并分区 {right} 至 /{dir}"));
                affected_bytes = affected_bytes.saturating_add(b.sectors.saturating_mul(ss));
            }
            Edit::Rename(n, name, kind, attrs) => {
                let gpt = sim.scheme == Scheme::Gpt;
                let p = sim.partition_mut(*n)?;
                if !kind.trim().is_empty() {
                    p.kind = kind.trim().to_ascii_uppercase();
                }
                if gpt {
                    p.name.clone_from(name);
                    p.attrs = *attrs;
                }
                notes.entry(*n).or_default().push("修改分区参数".into());
            }
            Edit::DiskId(id) => {
                sim.disk_id = id.trim().to_ascii_uppercase();
            }
            Edit::Active(n, yes) => sim.set_active(*n, *yes)?,
            Edit::Hidden(n, yes) => sim.partition_mut(*n)?.set_hidden(*yes)?,
            Edit::Format(n, fs, label, _) => {
                let p = sim.partition_mut(*n)?;
                affected_bytes = affected_bytes.saturating_add(p.sectors.saturating_mul(ss));
                p.fs = fs.clone();
                p.label = label.clone();
                notes.entry(*n).or_default().push(format!("格式化为 {fs}"));
                warnings.push(format!("格式化分区 {n} ({fs}) 将清除副本中该分区原有文件"));
            }
            Edit::Label(n, label) => {
                sim.partition_mut(*n)?.label = label.clone();
                notes.entry(*n).or_default().push(format!("卷标 → {label}"));
            }
            Edit::Logical(n, logical) => {
                let p = sim.partition(*n)?.clone();
                sim.remove(*n)?;
                if *logical {
                    sim.add_logical(p.start, p.sectors, &p.kind)?;
                } else {
                    sim.add(p.start, p.sectors, &p.kind, "")?;
                }
            }
            Edit::Recover(parts, scheme, keep) => {
                if !*keep {
                    sim = Disk::new(disk.size, disk.sector_size, *scheme)?;
                }
                for p in parts {
                    sim.recover(p)?;
                }
                affected_bytes = affected_bytes.saturating_add(68 * ss);
            }
            Edit::RestoreTable(path, include_boot) => {
                let data = read_limited(path, 64 << 20)?;
                let restored = layout::inspect_backup(&data)?;
                ensure!(
                    restored.size == disk.size && restored.sector_size == disk.sector_size,
                    "分区表备份尺寸与当前镜像不一致"
                );
                sim = restored;
                if *include_boot {
                    warnings.push("还原分区表将同时覆盖各分区首个引导扇区".into());
                }
                affected_bytes = affected_bytes.saturating_add(68 * ss);
            }
            Edit::Fill(s, _) | Edit::RestoreRange(s, _) | Edit::RestoreImage(s, ..) => {
                affected_bytes = affected_bytes.saturating_add(s.len);
            }
            Edit::Patch(_, v) => {
                affected_bytes = affected_bytes.saturating_add(v.len() as u64);
            }
            Edit::ClearFree(n) | Edit::ClearFreeWith(n, _) => {
                if let Ok(p) = sim.partition(*n) {
                    affected_bytes = affected_bytes.saturating_add(p.sectors.saturating_mul(ss));
                }
                notes.entry(*n).or_default().push("覆写空闲空间".into());
            }
            Edit::EraseFile(n, path) | Edit::EraseFileWith(n, path, _) => {
                notes.entry(*n).or_default().push(format!("彻底粉碎 {path}"));
            }
            Edit::Repair | Edit::RepairGpt(_) => {
                affected_bytes = affected_bytes.saturating_add(68 * ss);
            }
            Edit::RepairVolume(n) | Edit::AlignBackup(n) | Edit::Serial(n, _) => {
                affected_bytes = affected_bytes.saturating_add(ss * 24);
                notes.entry(*n).or_default().push(op.describe());
            }
            Edit::Import(n, path, _) => {
                notes.entry(*n).or_default().push(format!("导入 {path}"));
            }
            Edit::ImportTree(n, tree) => {
                affected_bytes = affected_bytes.saturating_add(tree.bytes);
                notes.entry(*n).or_default().push(format!("导入目录 {}", tree.destination));
            }
            Edit::RestorePoint(n, fs, _) => {
                let p = sim.partition_mut(*n)?;
                p.fs = fs.clone();
                affected_bytes = affected_bytes.saturating_add(p.sectors.saturating_mul(ss));
                warnings.push(format!("还原时间点将先重新格式化分区 {n}"));
            }
            Edit::MkDir(n, _) | Edit::RenameFile(n, ..) | Edit::Delete(n, _) => {
                notes.entry(*n).or_default().push(op.describe());
            }
            Edit::Bootstrap | Edit::RestoreBoot(_) => {
                affected_bytes = affected_bytes.saturating_add(440);
            }
        }
    }

    Ok(diff_disks(disk, &sim, steps, affected_bytes, warnings, &notes))
}

/// 在隔离临时文件上原子执行变更队列，记录逐步骤日志与输入/输出校验摘要；
/// 任何步骤出错或取消均自动销毁临时副本，绝不在目标路径留下脏文件。
pub fn apply_with_report(
    src: &Media,
    dest: &Path,
    ops: &[Edit],
    m: &Meter,
) -> Result<CommitReport> {
    ensure!(!ops.is_empty(), "请添加至少一项变更");
    src.source.protect(dest)?;
    for op in ops {
        if let Edit::ImportTree(_, tree) = op {
            tree.validate_destination(dest)?
        }
    }
    ensure!(ops.len() <= 256, "一次最多提交 256 项变更");
    ensure!(
        !ops.iter().any(Edit::raw) || ops.iter().all(Edit::raw),
        "原始扇区操作请与分区操作分开保存"
    );
    let mut r = src.source.open(m)?;
    let (source_sha256, output_sha256, steps) = new_file(dest, |w| {
        let src_hash = pump(&mut r, 0, src.len, w, m, "复制源数据到临时镜像")?;
        w.flush()?;
        let steps = run_at_with_log(w, src.len, src.sector, ops, m, dest.parent())?;
        w.flush()?;
        let out_hash = if src.len <= 2 << 30 {
            hash_range(w, 0, src.len, m)?
        } else {
            fingerprint(w, src.len)?
        };
        Ok((src_hash, out_hash, steps))
    })?;
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(source_sha256.as_bytes());
    hasher.update(output_sha256.as_bytes());
    for s in &steps {
        hasher.update(&(s.index as u64).to_le_bytes());
        hasher.update(s.description.as_bytes());
        hasher.update(&[u8::from(s.completed)]);
    }
    Ok(CommitReport {
        dest: dest.to_path_buf(),
        source_sha256,
        output_sha256,
        table_verified: !ops.iter().any(Edit::raw),
        journal_crc32: hasher.finalize(),
        steps,
    })
}
/// Reconstruct only a verified set of non-overlapping single-disk LDM simple volumes.
/// A fresh disk has a new partition table and no remnants of the LDM database.
pub use crate::basic::copy as basic_copy;
pub fn initialize(
    path: &Path,
    len: u64,
    ss: u32,
    scheme: Scheme,
    n: u32,
    fs: &str,
    m: &Meter,
) -> Result<()> {
    create_raw(path, len, ss, (scheme, n, fs), false, m)
}

/// Optional sparse allocation is confined to newly created staging files.
/// It never changes the attributes of a source image or of an existing file.
pub fn create_raw(
    path: &Path,
    len: u64,
    ss: u32,
    layout: (Scheme, u32, &str),
    sparse: bool,
    m: &Meter,
) -> Result<()> {
    let (scheme, n, fs) = layout;
    ensure!(
        (1 << 20..=128u64 << 40).contains(&len)
            && matches!(ss, 512 | 4096)
            && len.is_multiple_of(ss as u64),
        "请选择 1 MiB 到 128 TiB 的对齐容量"
    );
    if scheme != Scheme::Raw {
        if sparse {
            ensure!((1..=128).contains(&n), "分区数应在 1 到 128 之间");
        } else {
            ensure!(n <= 128, "分区数应在 0 到 128 之间");
        }
        ensure!(
            !sparse
                || matches!(
                    fs,
                    "" | "FAT" | "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS" | "XFS" | "HFS+" | "HFSX"
                ),
            "稀疏镜像支持仅分区、FAT、exFAT、NTFS、XFS 与 HFS+。ext 或 Btrfs 需要完整写入，请取消稀疏选项"
        );
    }
    new_file(path, |w| {
        if sparse {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;
            crate::deploy::sparse(w)?;
            ensure!(
                w.metadata()?.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0,
                "文件系统没有确认稀疏属性，已停止创建"
            );
        }
        w.set_len(len).context(
            "设置新文件长度失败，请核对所在卷的单文件上限和剩余空间。稀疏文件也有逻辑长度上限",
        )?;
        if scheme != Scheme::Raw {
            run(w, len, ss, &[Edit::Init(scheme, n, fs.into())], m)?
        }
        m.check()
    })
}
pub fn run(w: &mut File, len: u64, ss: u32, ops: &[Edit], m: &Meter) -> Result<()> {
    run_at(w, len, ss, ops, m, None)
}
fn run_at(
    w: &mut File,
    len: u64,
    ss: u32,
    ops: &[Edit],
    m: &Meter,
    tmp: Option<&Path>,
) -> Result<()> {
    run_at_with_log(w, len, ss, ops, m, tmp).map(|_| ())
}
fn run_at_with_log(
    w: &mut File,
    len: u64,
    ss: u32,
    ops: &[Edit],
    m: &Meter,
    tmp: Option<&Path>,
) -> Result<Vec<StepReceipt>> {
    ensure!(w.metadata()?.len() == len, "工作副本大小与来源不符");
    let mut receipts = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        let started = Instant::now();
        let desc = op.describe();
        m.check()?;
        m.begin(desc.clone(), 0, true);
        let pg = |a, b| m.progress(a, b);
        match op {
            Edit::Patch(at, v) => {
                Span::new(*at, v.len() as u64, len)?;
                w.seek(SeekFrom::Start(*at))?;
                w.write_all(v)?;
                ensure!(read_at(w, *at, v.len())? == *v, "修改后回读不一致");
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::Fill(s, v) => {
                Span::new(s.start, s.len, len)?;
                fill(w, s.start, s.len, *v, m)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::RestoreImage(s, st, base) => {
                use crate::media::Source;
                Span::new(s.start, s.len, len)?;
                let mut f = st.open()?;
                let (mut r, expected): (Reader, Option<String>) =
                    if crate::vault::is_archive(&mut f)? {
                        let reference = base
                            .as_ref()
                            .map(|b| crate::vault::reference(b, m))
                            .transpose()?;
                        let archive = crate::vault::Archive::open(f, reference, m)?;
                        ensure!(
                            archive.info.len == s.len && archive.info.sector == ss,
                            "备份长度或逻辑扇区与所选范围不符"
                        );
                        let expected = archive.info.sha256.clone();
                        (Box::new(archive), Some(expected))
                    } else {
                        ensure!(base.is_none(), "此类型不需要差分基准");
                        let data = Media::image(&st.path, None, None, m)?;
                        ensure!(
                            data.len == s.len && ("RAW" == data.bus || data.sector == ss),
                            "来源长度或扇区大小与所选目标不一致"
                        );
                        if let Source::Recovery { index, .. } = &data.source {
                            ensure!(
                                index.status().missing == 0,
                                "救援分段仍有读错范围，已停止还原"
                            );
                        }
                        (data.source.open(m)?, None)
                    };
                w.seek(SeekFrom::Start(s.start))?;
                let checksum = pump(&mut r, 0, s.len, w, m, "还原所选范围")?;
                ensure!(
                    expected.as_ref().is_none_or(|v| v == &checksum),
                    "源备份校验失败，已放弃副本"
                );
                w.flush()?;
                ensure!(
                    checksum == hash_range(w, s.start, s.len, m)?,
                    "还原后回读不一致"
                );
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::RestoreRange(s, st) => {
                Span::new(s.start, s.len, len)?;
                let mut src = st.open()?;
                ensure!(
                    src.metadata()?.len() == s.len,
                    "请输入与所选范围等长的 RAW 镜像"
                );
                w.seek(SeekFrom::Start(s.start))?;
                let h = pump(&mut src, 0, s.len, w, m, "还原扇区范围")?;
                ensure!(h == hash_range(w, s.start, s.len, m)?, "回读校验失败");
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::Bootstrap => {
                let disk = layout::read(w, len, ss)?;
                ensure!(
                    ss == 512
                        && disk.scheme == Scheme::Mbr
                        && !disk.read_only
                        && disk.issues.is_empty(),
                    "仅支持已校验的 512 字节 MBR 磁盘"
                );
                let active: Vec<_> = disk.partitions.iter().filter(|p| p.active).collect();
                ensure!(
                    active.len() == 1 && !active[0].logical && active[0].number <= 4,
                    "需要唯一的活动主分区"
                );
                let boot = read_at(w, active[0].start * 512, 512)?;
                ensure!(
                    boot[510..] == [0x55, 0xaa] && boot[..3].iter().any(|x| *x != 0),
                    "活动分区缺少有效的卷引导标记"
                );
                let mut expected = read_at(w, 0, 512)?;
                let code: &[u8; 440] = include_bytes!("boot/active.bin");
                expected[..440].copy_from_slice(code);
                w.rewind()?;
                w.write_all(code)?;
                w.flush()?;
                ensure!(read_at(w, 0, 512)? == expected, "MBR 回读校验不一致");
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::RestoreBoot(st) => {
                ensure!(len >= 512, "镜像过小");
                let mut src = st.open()?;
                let sz = src.metadata()?.len();
                ensure!(sz == 440 || sz == 512, "请选择 440 或 512 字节引导代码备份");
                let v = read_at(&mut src, 0, 440)?;
                w.rewind()?;
                w.write_all(&v)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::RestoreTable(p, boot) => {
                let data = read_limited(p, 64 << 20)?;
                layout::restore(w, len, ss, &data, *boot)?;
                let d = layout::read(w, len, ss)?;
                d.validate()?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::RepairGpt(mode) => {
                let repaired = layout::repair_gpt(w, len, ss, *mode)?;
                ensure!(
                    repaired.scheme == Scheme::Gpt
                        && repaired.primary_valid
                        && repaired.backup_valid,
                    "GPT 深度修复后校验未通过"
                );
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            _ => {}
        }
        let mut d = match op {
            Edit::Init(s, ..) | Edit::Recover(_, s, false) => Disk::new(len, ss, *s)?,
            _ => layout::read(w, len, ss)?,
        };
        ensure!(
            !d.read_only,
            "存在未解决的结构冲突，请先从分区表备份、GPT 深度修复或搜索结果重建"
        );
        match op {
            Edit::Init(_, count, fs) => {
                if *count > 0 {
                    d.quick(*count)?;
                    d.save(w)?;
                    if !fs.is_empty() {
                        for n in d.partitions.iter().map(|p| p.number).collect::<Vec<_>>() {
                            m.begin(format!("格式化分区 {n} · {fs}"), 0, true);
                            d.format(w, n, fs, &format!("DATA{n}"), pg)?;
                        }
                    }
                }
            }
            Edit::Add(a, n, kind, name, log) => {
                let num = if *log {
                    d.add_logical(*a, *n, kind)?
                } else {
                    d.add(*a, *n, kind, name)?
                };
                if d.scheme == Scheme::Gpt {
                    let default_attrs = Partition::default_gpt_attrs(&d.partition(num)?.kind);
                    if default_attrs != 0 {
                        d.partition_mut(num)?.attrs |= default_attrs;
                    }
                }
            }
            Edit::System(a, n) => {
                ensure!(d.scheme == Scheme::Gpt, "EFI / MSR 快捷操作需要 GPT");
                let id = d.add(*a, *n, layout::ESP, "EFI System")?;
                let next = a.checked_add(*n).context("EFI 结束位置超出范围")?;
                let msr = d.add(
                    next,
                    (16 << 20) / ss as u64,
                    layout::MSR,
                    "Microsoft reserved",
                )?;
                d.partition_mut(msr)?.attrs |= layout::NO_DRIVE_LETTER;
                d.format(w, id, "FAT32", "SYSTEM", pg)?;
            }
            Edit::Remove(n) => {
                d.remove(*n)?;
            }
            Edit::Convert(s) => d.convert(*s)?,
            Edit::Extend(plan) => {
                plan.execute(w, &mut d, m)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::Resize(n, v) => d.resize(w, *n, *v, pg)?,
            Edit::Move(n, v) => d.move_partition(w, *n, *v, pg)?,
            Edit::Merge(n, right, name) => {
                if let Some(dir) = tmp {
                    let mut scratch = tempfile::tempfile_in(dir)?;
                    d.merge_with_scratch(w, *n, *right, name, &mut scratch, pg)?;
                } else {
                    d.merge(w, *n, *right, name, pg)?;
                }
            }
            Edit::Split(n, v) => {
                split_partition(w, &mut d, ss, *n, *v, "", "", 0, m)?;
            }
            Edit::SplitWithFormat {
                number,
                keep_sectors,
                fs,
                label,
                cluster,
            } => {
                split_partition(w, &mut d, ss, *number, *keep_sectors, fs, label, *cluster, m)?;
            }
            Edit::Rename(n, name, kind, attrs) => {
                ensure!(d.scheme != Scheme::Raw, "该镜像没有分区表");
                let gpt = d.scheme == Scheme::Gpt;
                let p = d.partition_mut(*n)?;
                if !kind.trim().is_empty() {
                    p.kind = kind.trim().to_ascii_uppercase()
                }
                if gpt {
                    ensure!(
                        name.encode_utf16().count() <= 36 && !name.contains('\0'),
                        "GPT 名称最多 36 个 UTF-16 单元"
                    );
                    p.name.clone_from(name);
                    p.attrs = *attrs;
                }
            }
            Edit::DiskId(id) => {
                ensure!(d.scheme != Scheme::Raw, "裸卷没有磁盘标识");
                d.disk_id = id.trim().to_ascii_uppercase();
            }
            Edit::Active(n, yes) => d.set_active(*n, *yes)?,
            Edit::Hidden(n, yes) => d.partition_mut(*n)?.set_hidden(*yes)?,
            Edit::Format(n, fs, label, cluster) => {
                d.format_with_cluster(w, *n, fs, label, *cluster, pg)?
            }
            Edit::Label(n, label) => d.set_label(w, *n, label)?,
            Edit::AlignBackup(n) => {
                use crate::redistribute::manifest;
                let mut previous = d.partition(*n)?.clone();
                let boot = d.inspect_boot(w, *n)?;
                let gap = boot
                    .short_ntfs(previous.sectors)
                    .context("未检测到 NTFS 主备同时有效且卷尾提前的情况")?;
                previous.sectors -= gap;
                let before = manifest(w, &previous, ss, m, "对齐前")?;
                d.align_ntfs_backup(w, *n, pg)?;
                let after = manifest(w, d.partition(*n)?, ss, m, "对齐后")?;
                ensure!(before == after, "对齐后目录或文件数据变化，已放弃副本");
            }
            Edit::RepairVolume(n) => {
                let r = d.repair_boot(w, *n)?;
                ensure!(
                    r.primary_valid && r.backup_valid && !r.conflict && r.identical,
                    "主备卷引导区修复验证失败"
                );
            }
            Edit::Repair => ensure!(
                d.scheme != Scheme::Raw,
                "未识别有效分区表，请从备份或扫描结果重建"
            ),
            Edit::Recover(parts, s, keep) => {
                ensure!(!parts.is_empty(), "请选择一个候选卷");
                ensure!(!*keep || *s == d.scheme, "保留现有分区要求分区表类型一致");
                for p in parts {
                    d.recover(p)?;
                }
            }
            Edit::RestorePoint(n, fs, point) => point.write_to(&mut d, w, *n, fs, m)?,
            Edit::ImportTree(n, tree) => tree.apply(&mut d, w, *n, ss, m)?,
            Edit::Import(n, path, st) => {
                let mut f = st.open()?;
                let size = f.metadata()?.len();
                d.write_file(w, *n, path, &mut f, size, pg)?
            }
            Edit::MkDir(n, path) => d.mkdir(w, *n, path)?,
            Edit::RenameFile(n, a, b) => d.rename(w, *n, a, b)?,
            Edit::Delete(n, path) => d.delete(w, *n, path)?,
            Edit::EraseFile(n, path) => {
                crate::space::erase(w, &d, *n, path, m)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::EraseFileWith(n, path, mode) => {
                crate::space::erase_with(w, &d, *n, path, *mode, m)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::Logical(n, logical) => {
                ensure!(d.scheme == Scheme::Mbr, "仅 MBR 有主分区与逻辑分区之分");
                let p = d.partition(*n)?.clone();
                ensure!(p.logical != *logical, "类型没有变化");
                d.remove(*n)?;
                if *logical {
                    ensure!(!p.active, "请先取消活动标记");
                    d.add_logical(p.start, p.sectors, &p.kind)?;
                } else {
                    d.add(p.start, p.sectors, &p.kind, "")?;
                }
            }
            Edit::Serial(n, num) => {
                d.set_serial(w, *n, *num)?;
                ensure!(d.volume_serial(w, *n)? == *num, "序列号回读不匹配");
            }
            Edit::ClearFree(n) => {
                crate::space::clear(w, d.partition(*n)?, ss, m)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            Edit::ClearFreeWith(n, mode) => {
                crate::space::clear_with(w, d.partition(*n)?, ss, *mode, m)?;
                receipts.push(StepReceipt {
                    index: idx,
                    description: desc,
                    duration_ms: started.elapsed().as_millis() as u64,
                    completed: true,
                });
                continue;
            }
            _ => bail!("不适用的变更"),
        }
        m.check()?;
        d.validate()?;
        d.save(w)?;
        let check = layout::read(w, len, ss)?;
        ensure!(
            !check.read_only && check.scheme == d.scheme,
            "保存后分区类型或结构校验失败"
        );
        if check.scheme == Scheme::Gpt {
            ensure!(
                check.primary_valid && check.backup_valid,
                "保存后 GPT 校验失败"
            )
        }
        for p in &d.partitions {
            ensure!(
                check
                    .partitions
                    .iter()
                    .any(|a| a.start == p.start && a.sectors == p.sectors),
                "保存后未找到分区 {}",
                p.number
            )
        }
        receipts.push(StepReceipt {
            index: idx,
            description: desc,
            duration_ms: started.elapsed().as_millis() as u64,
            completed: true,
        });
    }
    ensure!(len == w.metadata()?.len(), "镜像长度发生意外变化");
    m.check()?;
    Ok(receipts)
}

#[allow(clippy::too_many_arguments)]
fn split_partition(
    w: &mut File,
    d: &mut Disk,
    ss: u32,
    n: u32,
    keep: u64,
    fs: &str,
    label: &str,
    cluster: u32,
    m: &Meter,
) -> Result<()> {
    ensure!(d.scheme != Scheme::Raw, "拆分需要 MBR 或 GPT");
    let p = d.partition(n)?.clone();
    ensure!(keep > 0 && keep < p.sectors, "新长度需小于当前分区");
    let verify_fs = matches!(
        p.fs.as_str(),
        "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS"
    );
    let before = if verify_fs {
        Some(crate::redistribute::manifest(w, &p, ss, m, "拆分前")?)
    } else {
        None
    };
    let pg = |a, b| m.progress(a, b);
    d.resize(w, n, keep, pg)?;
    let step = (1 << 20) / ss as u64;
    let at = (p.start + keep).div_ceil(step) * step;
    ensure!(at < p.start + p.sectors, "尾部没有可分配的对齐空间");
    let count = p.start + p.sectors - at;
    let new_num = if p.logical {
        d.add_logical(at, count, "07")?
    } else {
        d.add(at, count, "", "Data")?
    };
    if !fs.is_empty() {
        m.begin(format!("格式化拆分出的新分区 {new_num} · {fs}"), 0, true);
        d.format_with_cluster(w, new_num, fs, label, cluster, pg)?;
    }
    if let Some(expected) = before {
        let after = crate::redistribute::manifest(w, d.partition(n)?, ss, m, "拆分后")?;
        ensure!(
            expected == after,
            "拆分后源分区文件清单或内容发生意外变化，已放弃副本"
        );
    }
    Ok(())
}
#[cfg(test)]
mod boot_tests {
    use super::*;
    #[test]
    fn preserve_disk_id_table_and_volume() -> Result<()> {
        let mut f = tempfile::tempfile()?;
        let len = 4u64 << 20;
        f.set_len(len)?;
        let mut disk = Disk::new(len, 512, Scheme::Mbr)?;
        let n = disk.add(2048, 4096, "07", "")?;
        disk.save(&mut f)?;
        let apply = |file: &mut File| run(file, len, 512, &[Edit::Bootstrap], &Meter::default());
        assert!(apply(&mut f).is_err());
        disk.set_active(n, true)?;
        disk.save(&mut f)?;
        assert!(apply(&mut f).is_err());
        f.seek(SeekFrom::Start(1 << 20))?;
        f.write_all(&[0xeb, 0xfe, 0x90])?;
        f.seek(SeekFrom::Start((1 << 20) + 510))?;
        f.write_all(&[0x55, 0xaa])?;
        let before = read_at(&mut f, 0, len as usize)?;
        apply(&mut f)?;
        let after = read_at(&mut f, 0, len as usize)?;
        assert_eq!(after[..440], include_bytes!("boot/active.bin")[..]);
        assert_ne!(before[..440], after[..440]);
        assert_eq!(before[440..], after[440..]);
        Ok(())
    }
}
