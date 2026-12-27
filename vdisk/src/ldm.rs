//! Windows dynamic disks (Logical Disk Manager). This module accepts complete
//! disk *images* and exposes read-only volume views. It never changes the MBR,
//! GPT, LDM database, volume boot sector or the host's list of online devices.
use crate::{util::*, Disk, Format};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};
use uuid::Uuid;
mod private;
mod records;
use private::Local;
use records::{Catalog, Component, Extent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LdmRange {
    /// Index in the caller's selected images.
    pub disk: usize,
    /// Absolute byte offset in the corresponding logical disk.
    pub offset: u64,
    pub len: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdmVolume {
    /// Human-readable group/volume identity.
    pub name: String,
    pub len: u64,
    pub available: bool,
    pub detail: String,
    /// Present only for contiguous single-component nonredundant volumes with
    /// a verified primary layout. Never use an individual mirror as a basic partition.
    pub simple: Option<LdmRange>,
    pub mbr_type: u8,
    pub hint: String,
}

/// Only volumes having at least one extent on the selected images are shown.
/// A missing stripe or span remains visible with available=false.
pub fn ldm_volumes(disks: &mut [Disk]) -> io::Result<Vec<LdmVolume>> {
    Ok(plans(disks)?.into_iter().map(|p| p.info).collect())
}
/// Validate *all* volumes on a single disk before planning a new basic-disk
/// copy. The caller must also preserve unrelated partitions and revalidate its
/// destination partition table; this function returns no writing capability.
pub fn ldm_simple_ranges(disk: &mut Disk) -> io::Result<Vec<LdmRange>> {
    let volumes = ldm_volumes(std::slice::from_mut(disk))?;
    if volumes.is_empty() {
        return Err(bad("动态磁盘没有可转换的简单卷"));
    }
    let mut v = volumes
        .iter()
        .map(|volume| {
            volume.simple.ok_or_else(|| {
                unsupported(format!(
                    "{} 含非连续、跨盘、冗余或未核准的卷布局",
                    volume.name
                ))
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    v.sort_by_key(|r| r.offset);
    Ok(v)
}
/// A single-disk, non-redundant linear volume and its ranges in volume order.
/// Non-contiguous extents have to be concatenated into a fresh partition.
#[derive(Clone, Debug)]
pub struct LdmLinear {
    pub volume: LdmVolume,
    pub ranges: Vec<LdmRange>,
}

pub fn ldm_linear_volumes(disk: &mut Disk) -> io::Result<Vec<LdmLinear>> {
    let entries = plans(std::slice::from_mut(disk))?;
    ensure(!entries.is_empty(), "动态盘上没有可转换的简单卷")?;
    let mut result = Vec::new();
    for entry in entries {
        if !entry.single_linear {
            return Err(unsupported(format!(
                "{} 包含跨盘、冗余、带区或未核准的元数据，已停止转换",
                entry.info.name
            )));
        }
        let [View::Linear(parts)] = entry.copies.as_slice() else {
            return Err(bad("动态卷布局不一致"));
        };
        let mut end = 0;
        let mut ranges = Vec::new();
        for (at, part) in parts {
            ensure(
                *at == end && part.disk == 0 && part.len > 0,
                "动态卷缺少连续的逻辑区间",
            )?;
            end = plus(end, part.len)?;
            ranges.push(*part);
        }
        ensure(end == entry.info.len && end > 0, "动态卷长度未覆盖")?;
        result.push(LdmLinear {
            volume: entry.info,
            ranges,
        });
    }
    result.sort_by_key(|v| v.ranges[0].offset);
    Ok(result)
}

pub fn open_ldm(mut disks: Vec<Disk>, name: &str) -> io::Result<Disk> {
    let plan = plans(&mut disks)?
        .into_iter()
        .find(|p| p.info.name == name)
        .ok_or_else(|| arg("未找到指定的动态卷"))?;
    if !plan.info.available {
        return Err(unsupported(plan.info.detail));
    }
    let about = format!("LDM · {} · {}", plan.info.name, plan.info.detail);
    Disk::new(Format::Ldm, plan.info.len, 512, about, move |at, bytes| {
        let (primary, others) = plan
            .copies
            .split_first()
            .ok_or_else(|| bad("LDM 无可用副本"))?;
        primary.read(&mut disks, at, bytes)?;
        if !others.is_empty() {
            let mut compare = vec![0; bytes.len().min(MIB as usize)];
            for copy in others {
                for (i, chunk) in bytes.chunks(MIB as usize).enumerate() {
                    copy.read(&mut disks, at + i as u64 * MIB, &mut compare[..chunk.len()])?;
                    ensure(
                        chunk == &compare[..chunk.len()],
                        "LDM 镜像内容不一致，请分别检查副本",
                    )?;
                }
            }
        }
        Ok(())
    })
}

fn label(bytes: &[u8]) -> String {
    let raw = &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())];
    String::from_utf8_lossy(raw)
        .trim()
        .chars()
        .filter(|&c| !c.is_control() && c != '/')
        .collect()
}
fn uid(data: &[u8]) -> io::Result<Uuid> {
    let s = label(data);
    Uuid::parse_str(&s).map_err(|_| bad("无效 LDM GUID"))
}
struct Plan {
    info: LdmVolume,
    copies: Vec<View>,
    single_linear: bool,
}
enum View {
    Linear(Vec<(u64, LdmRange)>),
    Stripe {
        parts: Vec<Option<LdmRange>>,
        unit: u64,
        parity: bool,
    },
}

impl View {
    fn read(&self, disks: &mut [Disk], mut at: u64, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            let take = match self {
                Self::Linear(parts) => {
                    let i = parts.partition_point(|(base, p)| *base + p.len <= at);
                    let (base, p) = parts.get(i).ok_or_else(|| bad("LDM 逻辑位置越界"))?;
                    let offset = at - *base;
                    let n = (out.len() as u64).min(p.len - offset) as usize;
                    disks[p.disk].exact(p.offset + offset, &mut out[..n])?;
                    n
                }
                Self::Stripe {
                    parts,
                    unit,
                    parity,
                } => {
                    let count = parts.len() as u64;
                    let cols = count - u64::from(*parity);
                    let row = (at / unit) / cols;
                    let data = (at / unit) % cols;
                    let index = if *parity {
                        (count - row % count + data) % count
                    } else {
                        data
                    };
                    let pos = row * unit + at % unit;
                    let n = (out.len() as u64).min(unit - at % unit).min(MIB) as usize;
                    if let Some(p) = parts[index as usize] {
                        disks[p.disk].exact(p.offset + pos, &mut out[..n])?;
                    } else {
                        ensure(*parity, "缺少 LDM 带区卷成员")?;
                        let mut tmp = vec![0; n];
                        out[..n].fill(0);
                        for p in parts.iter().flatten() {
                            disks[p.disk].exact(p.offset + pos, &mut tmp)?;
                            for (a, b) in out[..n].iter_mut().zip(&tmp) {
                                *a ^= b
                            }
                        }
                    }
                    n
                }
            };
            ensure(take != 0, "LDM 区段无效")?;
            at += take as u64;
            out = &mut out[take..];
        }
        Ok(())
    }
    fn simple(&self) -> Option<LdmRange> {
        let Self::Linear(parts) = self else {
            return None;
        };
        let mut total = parts.first()?.1;
        for (_, p) in &parts[1..] {
            if p.disk != total.disk || p.offset != total.offset + total.len {
                return None;
            }
            total.len += p.len;
        }
        Some(total)
    }
}
type Member<'a> = (&'a Extent, Option<LdmRange>);
fn resolve(group: &Component, mut entries: Vec<Member<'_>>, len: u64) -> io::Result<View> {
    ensure(
        entries.len() as u64 == group.parts && group.parts > 0,
        "LDM 卷组件成员数量不符",
    )?;
    if group.kind == 2 {
        entries.sort_by_key(|(p, _)| p.relative);
        let mut segments = Vec::new();
        let mut base = 0;
        for (entry, physical) in entries {
            let part = physical.ok_or_else(|| bad("跨区卷缺少成员镜像"))?;
            ensure(
                times(entry.relative, 512)? == base,
                "LDM 卷段重叠或中间缺失",
            )?;
            segments.push((base, part));
            base = plus(base, part.len)?;
        }
        ensure(len == base, "LDM 卷长与区段总长度不符")?;
        Ok(View::Linear(segments))
    } else if matches!(group.kind, 1 | 3) {
        let parity = group.kind == 3;
        let unit = times(group.stripe, 512)?;
        ensure(
            group.columns == group.parts
                && (2 + u64::from(parity)..=64).contains(&group.parts)
                && (512..=64 * MIB).contains(&unit),
            "LDM 条带参数无效",
        )?;
        entries.sort_by_key(|(p, _)| p.index);
        // LDM omits the optional column number on slot zero.
        let first = entries[0].0.index.unwrap_or(0);
        let mut parts = Vec::new();
        let cols = group.parts - u64::from(parity);
        ensure(
            first <= 1 && len % times(unit, cols)? == 0,
            "LDM 条带起点或长度不齐",
        )?;
        for (i, (entry, physical)) in entries.into_iter().enumerate() {
            ensure(
                entry.index.unwrap_or(0) == first + i as u64
                    && times(entry.len, 512)? == len / cols,
                "LDM 条带列号或成员长度不符",
            )?;
            parts.push(physical)
        }
        ensure(
            parts.iter().filter(|p| p.is_none()).count() <= usize::from(parity),
            "LDM 带区卷缺少成员，或 RAID 5 缺失超过一盘",
        )?;
        Ok(View::Stripe {
            parts,
            unit,
            parity,
        })
    } else {
        Err(unsupported("LDM 组件布局未知"))
    }
}

struct Group {
    name: String,
    cat: Catalog,
    locals: BTreeMap<Uuid, Local>,
}
fn plans(disks: &mut [Disk]) -> io::Result<Vec<Plan>> {
    if disks.is_empty() || disks.len() > 64 {
        return Err(arg("请提供 1 到 64 个完整 LDM 磁盘镜像"));
    }
    let mut grouped: BTreeMap<Uuid, Group> = BTreeMap::new();
    for (i, disk) in disks.iter_mut().enumerate() {
        let (local, cat) = private::load(disk, i)?;
        if let Some(g) = grouped.get_mut(&local.group) {
            ensure(
                g.cat == cat,
                "LDM 组成员配置版本或卷关系不符，请检查是否来自同一时间点",
            )?;
            ensure(
                g.locals.insert(local.id, local).is_none(),
                "重复选择 LDM 磁盘",
            )?;
        } else {
            let mut g = Group {
                name: local.name.clone(),
                cat,
                locals: BTreeMap::new(),
            };
            let id = local.group;
            g.locals.insert(local.id, local);
            grouped.insert(id, g);
        }
    }
    let mut result = Vec::new();
    let mut names = BTreeSet::new();
    for g in grouped.into_values() {
        let mut used = Vec::<LdmRange>::new();
        let mut by_component: BTreeMap<u64, Vec<Member<'_>>> = BTreeMap::new();
        let mut touched = BTreeSet::new();
        for p in g.cat.parts.values() {
            let guid = g
                .cat
                .disks
                .get(&p.disk)
                .ok_or_else(|| bad("LDM 区段缺少所属磁盘"))?;
            let physical = if let Some(d) = g.locals.get(guid) {
                range(p.offset, p.len, d.size)?;
                let first = plus(d.start, p.offset)?;
                if !d.gpt_ranges.is_empty() {
                    ensure(
                        d.gpt_ranges
                            .iter()
                            .any(|&(a, b)| a <= first && first + p.len <= b),
                        "LDM 卷段超出 GPT 动态数据区",
                    )?;
                }
                let r = LdmRange {
                    disk: d.index,
                    offset: times(first, 512)?,
                    len: times(p.len, 512)?,
                };
                used.push(r);
                touched.insert(p.owner);
                Some(r)
            } else {
                None
            };
            by_component.entry(p.owner).or_default().push((p, physical));
        }
        used.sort_by_key(|p| (p.disk, p.offset));
        ensure(
            used.windows(2)
                .all(|v| v[0].disk != v[1].disk || v[0].offset + v[0].len <= v[1].offset),
            "LDM 声明了重叠的物理区段",
        )?;
        let mut by_volume = BTreeMap::<u64, Vec<(u64, &Component)>>::new();
        for (&id, group) in &g.cat.groups {
            by_volume.entry(group.owner).or_default().push((id, group));
        }
        for (&id, volume) in &g.cat.volumes {
            let components = by_volume.remove(&id).unwrap_or_default();
            if !components.iter().any(|(key, _)| touched.contains(key)) {
                continue;
            }
            ensure(
                components.len() as u64 == volume.components,
                "LDM 卷的镜像副本数量异常",
            )?;
            let name = format!("{}/{}", g.name, volume.name);
            ensure(
                names.insert(name.clone()),
                "存在同名动态卷，请分别选择磁盘组",
            )?;
            let len = times(volume.len, 512)?;
            let mirror = components.len() > 1;
            let mut copies = Vec::new();
            let mut error = None;
            for (key, group) in components {
                match resolve(group, by_component.remove(&key).unwrap_or_default(), len) {
                    Ok(view) => copies.push(view),
                    Err(e) => error = Some(e.to_string()),
                }
            }
            let backup = g.locals.values().any(|d| d.backup);
            let simple = if !mirror && !backup {
                copies.first().and_then(View::simple)
            } else {
                None
            };
            let available = !copies.is_empty();
            let mut detail = if !available {
                error.unwrap_or_else(|| "动态卷缺少镜像".into())
            } else if mirror {
                format!("镜像卷 · 可读副本 {}/{}", copies.len(), volume.components)
            } else {
                match &copies[0] {
                    View::Linear(v) if v.len() == 1 => "简单卷".into(),
                    View::Linear(v) => format!("跨区或多区段卷 · {} 段", v.len()),
                    View::Stripe {
                        parts,
                        unit,
                        parity,
                    } => {
                        let kind = if *parity { "RAID 5" } else { "带区卷" };
                        format!(
                            "{kind} · {}/{} 个成员 · {} B/条带单元",
                            parts.iter().flatten().count(),
                            parts.len(),
                            unit
                        )
                    }
                }
            };
            if backup {
                detail.push_str(" · 使用备用元数据，仅供提取")
            }
            if !volume.hint.is_empty() {
                detail.push_str(&format!(" · 原盘符 {}", volume.hint))
            }
            let info = LdmVolume {
                name,
                len,
                available,
                detail,
                simple,
                mbr_type: volume.mbr,
                hint: volume.hint.clone(),
            };
            let single_linear =
                !mirror && !backup && matches!(copies.as_slice(), [View::Linear(_)]);
            result.push(Plan {
                info,
                copies,
                single_linear,
            });
        }
    }
    result.sort_by(|a, b| a.info.name.cmp(&b.info.name));
    Ok(result)
}
