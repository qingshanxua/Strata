//! Experimental, file-only Microsoft Storage Spaces support.
//! Supports single-column and multi-column striped Simple / Mirror spaces,
//! automatic profile detection, and explicit thin-provisioning diagnostics.
//! Unrecognised mappings, thin gaps and ambiguous replicas are never inferred.
mod parser;
use crate::{flow::*, media::Stamp};
use anyhow::{Context, Result, bail, ensure};
use parser::{Db, Space};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};
use uuid::Uuid;
use vdisk::Disk;

const UNIT: u64 = 256 << 20;
const RESERVE: u64 = 2 * UNIT;
const DEFAULT_INTERLEAVE: u64 = 256 << 10;
const MAX_DISKS: usize = 32;
const MAX_COLUMNS: usize = 32;
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub enum Profile {
    Win8,
    #[default]
    Win10,
    Win11,
    Server2016,
    Server2019,
}
impl Profile {
    pub const ALL: [Self; 5] = [
        Self::Win10,
        Self::Win11,
        Self::Win8,
        Self::Server2016,
        Self::Server2019,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Win8 => "Windows 8.1 / Server 2012",
            Self::Win10 => "Windows 10",
            Self::Win11 => "Windows 11",
            Self::Server2016 => "Server 2016",
            Self::Server2019 => "Server 2019",
        }
    }
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "8" | "8.1" | "2012" => Self::Win8,
            "10" => Self::Win10,
            "11" => Self::Win11,
            "2016" => Self::Server2016,
            "2019" => Self::Server2019,
            _ => bail!("存储池创建版本应为 8.1、10、11、2012、2016 或 2019"),
        })
    }
    fn capacity_unit(self) -> u64 {
        match self {
            Self::Win8 | Self::Server2016 => 1,
            _ => 16,
        }
    }
    fn width(self) -> u64 {
        if self == Self::Server2019 { 4 } else { 1 }
    }
}

#[derive(Clone, Debug)]
struct FileRef {
    file: Stamp,
    identity: Uuid,
    digest: [u8; 32],
    base: u64,
    bytes: u64,
}
#[derive(Clone, Debug)]
struct Extent {
    idx: usize,
    offset: u64,
}
#[derive(Clone, Debug)]
pub struct View {
    pub name: String,
    pub id: u64,
    pub len: u64,
    profile: Profile,
    pool: Uuid,
    space: Uuid,
    files: Arc<Vec<FileRef>>,
    block: u64,
    columns: usize,
    interleave: u64,
    /// `rows[slab_row][column][replica]`
    rows: Vec<Vec<Vec<Extent>>>,
    missing: usize,
}
#[derive(Serialize, Debug)]
pub struct Member {
    pub id: u64,
    pub name: String,
    pub guid: String,
    pub image: Option<String>,
    pub base: Option<u64>,
    pub available: Option<u64>,
}
#[derive(Serialize, Debug)]
pub struct Volume {
    pub id: u64,
    pub name: String,
    pub guid: String,
    pub description: String,
    pub size: u64,
    pub locations: usize,
    pub members: Vec<u64>,
    pub columns: usize,
    pub interleave: u64,
    pub allocated_slabs: usize,
    pub total_slabs: usize,
    pub thin_provisioned: bool,
    pub replicas: usize,
    pub unavailable: usize,
    pub reason: Option<String>,
    #[serde(skip)]
    pub view: Option<Arc<View>>,
}
#[derive(Serialize, Debug)]
pub struct Catalog {
    pub pool: String,
    pub profile: Profile,
    pub members: Vec<Member>,
    pub volumes: Vec<Volume>,
    pub db_slots_used: usize,
    pub reference_time: u64,
    pub experimental: bool,
}
impl Catalog {
    pub fn view(&self, id: u64) -> Result<Arc<View>> {
        let item = self
            .volumes
            .iter()
            .find(|v| v.id == id)
            .context("没有此虚拟磁盘编号")?;
        item.view.clone().with_context(|| {
            item.reason
                .clone()
                .unwrap_or_else(|| "未完成只读组装".into())
        })
    }
}

struct PlanSummary {
    view: View,
    copies: usize,
    columns: usize,
    interleave: u64,
    allocated_slabs: usize,
    total_slabs: usize,
}

fn plan(
    space: &Space,
    db: &Db,
    files: Arc<Vec<FileRef>>,
    profile: Profile,
) -> Result<PlanSummary> {
    let width = profile.width();
    let block = width * UNIT;
    ensure!(space.units.is_multiple_of(width), "容量不是整分配单元");
    let total_units = usize::try_from(space.units / width)?;
    ensure!(
        total_units > 0 && total_units <= parser::MAX_SLOTS,
        "虚拟磁盘的容量不在已验证范围"
    );

    // Group entries by (logical_row, column) while checking global physical disjointness.
    let mut by_row_col: BTreeMap<(u64, u64), Vec<_>> = BTreeMap::new();
    let mut max_col = 0u64;
    let mut used: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for entry in &db.map {
        if entry.space == space.id {
            ensure!(
                entry.column < MAX_COLUMNS as u64,
                "存储空间列数超过支持上限（最多 32 列）"
            );
            max_col = max_col.max(entry.column);
            ensure!(
                entry.logical < space.units && entry.logical % width == 0,
                "虚拟位置不满足分配单元边界"
            );
            ensure!(entry.mirror < 3, "超过三副本或存在未知副本编号");
            by_row_col
                .entry((entry.logical / width, entry.column))
                .or_default()
                .push(entry);
        }
        ensure!(
            used.entry(entry.disk).or_default().insert(entry.physical),
            "存储空间之间存在共用或重叠的物理范围"
        );
    }
    if width > 1 {
        for list in used.values() {
            ensure!(
                list.iter()
                    .zip(list.iter().skip(1))
                    .all(|(a, b)| b - a >= width),
                "存储空间的物理范围重叠"
            );
        }
    }

    let columns = (max_col + 1) as usize;
    ensure!(
        total_units.is_multiple_of(columns),
        "存储空间容量与推导列数（{columns} 列）不整除，可能为校验布局或元数据不完整"
    );
    let row_count = total_units / columns;
    let allocated_slabs = by_row_col.len();
    if allocated_slabs < total_units {
        bail!(
            "含未分配范围或瘦配置空洞（已分配 {allocated_slabs}/{total_units} 个 slab，{columns} 列），拒绝补零组装"
        );
    }
    ensure!(
        allocated_slabs == total_units,
        "逻辑映射条目数超出容量预期，停止组装"
    );

    let mut rows_out = Vec::with_capacity(row_count);
    let mut copies = None;
    let mut missing = 0;

    for r_idx in 0..row_count as u64 {
        let mut cols_out = Vec::with_capacity(columns);
        let mut row_disks = BTreeSet::new();
        for c_idx in 0..columns as u64 {
            let group = by_row_col
                .get(&(r_idx, c_idx))
                .or_else(|| {
                    // Some layouts key logical slab index directly as r_idx * columns.
                    by_row_col.get(&(r_idx * columns as u64, c_idx))
                })
                .with_context(|| format!("第 {} 行第 {} 列缺少分配记录", r_idx + 1, c_idx + 1))?;
            ensure!(
                copies.get_or_insert(group.len()) == &group.len() && group.len() <= 3,
                "不同范围或列的副本数不相同"
            );
            let mut col_disks = BTreeSet::new();
            let mut replicas = Vec::with_capacity(group.len());
            for (replica, p) in group.iter().enumerate() {
                ensure!(
                    p.mirror == replica as u64 && col_disks.insert(p.disk),
                    "副本序号不连续或同一列副本位于同一设备"
                );
                if columns > 1 {
                    row_disks.insert(p.disk);
                }
                let d = db.drives.get(&p.disk).context("缺少成员盘记录")?;
                let Some((idx, file)) = files.iter().enumerate().find(|(_, x)| x.identity == d.guid)
                else {
                    missing += 1;
                    continue;
                };
                let offset = p
                    .physical
                    .checked_mul(UNIT)
                    .and_then(|v| v.checked_add(RESERVE))
                    .context("物理位置溢出")?;
                ensure!(
                    offset
                        .checked_add(block)
                        .is_some_and(|end| end <= file.bytes),
                    "分配位置超出成员镜像，或版本设置不符"
                );
                replicas.push(Extent {
                    idx,
                    offset: file.base + offset,
                });
            }
            ensure!(
                !replicas.is_empty(),
                "第 {} 行第 {} 列缺少可用成员，停止组装",
                r_idx + 1,
                c_idx + 1
            );
            cols_out.push(replicas);
        }
        rows_out.push(cols_out);
    }

    let interleave = if columns > 1 {
        DEFAULT_INTERLEAVE
    } else {
        block
    };
    let view = View {
        name: space.label.clone(),
        len: space.units * UNIT,
        id: space.id,
        files,
        rows: rows_out,
        block,
        columns,
        interleave,
        missing,
        profile,
        pool: db.pool,
        space: space.guid,
    };
    Ok(PlanSummary {
        view,
        copies: copies.unwrap_or_default(),
        columns,
        interleave,
        allocated_slabs,
        total_slabs: total_units,
    })
}

/// Automatically probe all supported Windows Storage Spaces profiles and return
/// the first catalog whose SDBC/SDBB metadata validates consistently across all members.
pub fn inspect_auto(input: Vec<Stamp>, m: &Meter) -> Result<Catalog> {
    let mut errors = Vec::new();
    for profile in Profile::ALL {
        m.check()?;
        match inspect(input.clone(), profile, m) {
            Ok(cat) => return Ok(cat),
            Err(e) => errors.push(format!("{}: {e}", profile.label())),
        }
    }
    bail!(
        "未能自动匹配受支持的存储池版本配置（已尝试全部 5 种配置）：\n{}",
        errors.join("\n")
    )
}

pub fn inspect(input: Vec<Stamp>, profile: Profile, m: &Meter) -> Result<Catalog> {
    ensure!(
        (1..=MAX_DISKS).contains(&input.len()),
        "请选择 1 至 32 个存储池成员镜像"
    );
    m.begin("识别存储池元数据", input.len() as u64, false);
    let mut canonical: Option<(u64, Db)> = None;
    let mut files = vec![];
    let mut ids = BTreeSet::new();
    let total = input.len() as u64;
    for (idx, file) in input.into_iter().enumerate() {
        m.check()?;
        let mut disk = Disk::from_file(file.open()?)?;
        let h = parser::header(&mut disk, profile, m)
            .with_context(|| format!("第 {} 个成员 · {}", idx + 1, file.name()))?;
        ensure!(ids.insert(h.identity), "检测到同一成员盘的重复镜像");
        if let Some((stamp, db)) = &canonical {
            ensure!(db.pool == h.db.pool, "选中的镜像属于不同存储池");
            ensure!(
                db == &h.db && *stamp == h.stamp,
                "不同成员的存储空间目录、映射或更新时间不一致，请核对备份批次"
            );
        } else {
            canonical = Some((h.stamp, h.db))
        }
        files.push(FileRef {
            file,
            identity: h.identity,
            base: h.base,
            bytes: h.bytes,
            digest: h.digest,
        });
        m.progress(idx as u64 + 1, total);
    }
    let (stamp, db) = canonical.context("未能读取元数据")?;
    let files = Arc::new(files);
    let members = db
        .drives
        .values()
        .map(|p| {
            let file = files.iter().find(|f| f.identity == p.guid);
            Member {
                id: p.id,
                name: p.label.clone(),
                guid: p.guid.to_string(),
                image: file.map(|f| f.file.name()),
                base: file.map(|f| f.base),
                available: file.map(|f| f.bytes),
            }
        })
        .collect();
    let mut volumes = Vec::with_capacity(db.spaces.len());
    ensure!(
        db.map.len().saturating_mul(db.spaces.len()) <= 2_000_000,
        "存储池记录数量超过处理范围"
    );
    let width = profile.width();
    for space in db.spaces.values() {
        m.check()?;
        let rows = db
            .map
            .iter()
            .filter(|p| p.space == space.id)
            .collect::<Vec<_>>();
        let members = rows
            .iter()
            .map(|p| p.disk)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let max_col = rows.iter().map(|p| p.column).max().unwrap_or(0) as usize + 1;
        let unique_slabs = rows
            .iter()
            .map(|p| (p.logical, p.column))
            .collect::<BTreeSet<_>>()
            .len();
        let total_slabs = (space.units / width.max(1)) as usize;
        let mut v = Volume {
            id: space.id,
            name: space.label.clone(),
            guid: space.guid.to_string(),
            description: space.note.clone(),
            size: space.units * UNIT,
            members,
            columns: max_col,
            interleave: if max_col > 1 {
                DEFAULT_INTERLEAVE
            } else {
                width * UNIT
            },
            allocated_slabs: unique_slabs,
            total_slabs,
            thin_provisioned: unique_slabs < total_slabs,
            locations: rows.len(),
            replicas: 0,
            unavailable: 0,
            view: None,
            reason: None,
        };
        match plan(space, &db, files.clone(), profile) {
            Ok(summary) => {
                v.replicas = summary.copies;
                v.columns = summary.columns;
                v.interleave = summary.interleave;
                v.allocated_slabs = summary.allocated_slabs;
                v.total_slabs = summary.total_slabs;
                v.thin_provisioned = summary.allocated_slabs < summary.total_slabs;
                v.unavailable = summary.view.missing;
                v.view = Some(Arc::new(summary.view));
            }
            Err(e) => v.reason = Some(e.to_string()),
        }
        volumes.push(v);
    }
    Ok(Catalog {
        pool: db.pool.to_string(),
        profile,
        volumes,
        members,
        db_slots_used: db.map.len(),
        reference_time: stamp,
        experimental: true,
    })
}

impl View {
    pub fn columns(&self) -> usize {
        self.columns
    }
    pub fn interleave(&self) -> u64 {
        self.interleave
    }
    pub fn description(&self) -> String {
        format!(
            "离线存储池 · 实验性 · {} · {} 列条带（{}） · {} 行 · 缺少 {} 份副本 · {}",
            self.profile.label(),
            self.columns,
            if self.columns > 1 {
                format!("交错 {}", bytes(self.interleave))
            } else {
                "单列顺序".into()
            },
            self.rows.len(),
            self.missing,
            self.space
        )
    }
    pub fn open(self: &Arc<Self>, m: &Meter) -> Result<Reader> {
        let mut inputs = Vec::with_capacity(self.files.len());
        for src in self.files.iter() {
            m.check()?;
            let mut disk = Disk::from_file(src.file.open()?)?;
            let h = parser::header(&mut disk, self.profile, m)?;
            ensure!(
                h.identity == src.identity
                    && h.digest == src.digest
                    && h.base == src.base
                    && h.bytes == src.bytes
                    && h.db.pool == self.pool,
                "存储池成员已变化，请重新读取"
            );
            inputs.push(disk);
        }
        Ok(Box::new(Stream {
            view: self.clone(),
            inputs,
            pos: 0,
            check: vec![],
        }))
    }
}

struct Stream {
    view: Arc<View>,
    inputs: Vec<Disk>,
    pos: u64,
    check: Vec<u8>,
}
impl Seek for Stream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let n = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.view.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "超出存储空间地址范围"))?;
        self.pos = n;
        Ok(n)
    }
}
impl Read for Stream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.view.len || out.is_empty() {
            return Ok(0);
        }
        let cols = self.view.columns as u64;
        let row_bytes = self.view.block * cols;
        let row_idx = (self.pos / row_bytes) as usize;
        let in_row = self.pos % row_bytes;
        let (col_idx, col_offset, remaining) = if cols == 1 {
            (0usize, in_row, self.view.block - in_row)
        } else {
            let interleave = self.view.interleave;
            let stripe_idx = in_row / interleave;
            let col = (stripe_idx % cols) as usize;
            let stripe_row = stripe_idx / cols;
            let rel = in_row % interleave;
            (col, stripe_row * interleave + rel, interleave - rel)
        };
        let n = out.len().min(1 << 20).min(remaining as usize);
        let replicas = &self.view.rows[row_idx][col_idx];
        // Do not return data from a mirror without checking every supplied
        // copy. A disagreement is an I/O error, never a reason to vote.
        if replicas.len() > 1 {
            self.check.resize(n, 0)
        }
        for (i, extent) in replicas.iter().enumerate() {
            let r = &mut self.inputs[extent.idx];
            r.seek(SeekFrom::Start(extent.offset + col_offset))?;
            if i == 0 {
                r.read_exact(&mut out[..n])?
            } else {
                r.read_exact(&mut self.check[..n])?;
                if out[..n] != self.check[..n] {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("存储空间的镜像副本在逻辑偏移 {} 附近不一致", self.pos),
                    ));
                }
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}
