//! Copy all known simple volumes to a new basic disk. No source writes.
//! The first LBA of every volume stays fixed to preserve its boot geometry.
use crate::{flow::*, media::Stamp};
use anyhow::{Context, Result, ensure};
use layout::{Disk, Scheme};
use serde::Serialize;
use std::{
    io::{Seek, SeekFrom},
    path::Path,
};
use vdisk::{LdmLinear, LdmRange};

const DATA: &str = "AF9B60A0-1431-4F62-BC68-3311714A69AD";
const META: &str = "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3";

#[derive(Serialize)]
pub struct Checked {
    pub start_lba: u64,
    pub bytes: u64,
    pub ranges: usize,
    pub sha256: String,
    pub retained: bool,
}
struct Transfer {
    start: u64,
    sectors: u64,
    kind: String,
    name: String,
    attrs: u64,
    active: bool,
    parts: Vec<LdmRange>,
    retained: bool,
}
fn plan(source: &Disk, scheme: Scheme, volumes: Vec<LdmLinear>) -> Result<(Disk, Vec<Transfer>)> {
    ensure!(
        matches!(source.scheme, Scheme::Gpt | Scheme::Mbr)
            && source.sector_size == 512
            && !source.read_only,
        "源分区表需要完整可读且采用 512 B 逻辑扇区"
    );
    if source.scheme == Scheme::Gpt {
        ensure!(
            source.primary_valid && source.backup_valid && !source.using_backup,
            "源 GPT 主备表必须均可用"
        )
    }
    source.validate()?;
    let mut normal = vec![];
    let mut areas = vec![];
    for p in &source.partitions {
        match p.kind.as_str() {
            DATA | "42" => areas.push((p.start, p.end() + 1)),
            META => (),
            _ => {
                ensure!(
                    source.scheme == scheme,
                    "还有非动态分区，需选择与源盘相同的分区表类型"
                );
                ensure!(!p.logical, "动态盘还包含 MBR 逻辑卷，已停止转换");
                normal.push(Transfer {
                    start: p.start,
                    sectors: p.sectors,
                    kind: p.kind.clone(),
                    name: p.name.clone(),
                    attrs: p.attrs,
                    active: p.active,
                    parts: vec![LdmRange {
                        disk: 0,
                        offset: p.start * 512,
                        len: p.sectors * 512,
                    }],
                    retained: true,
                });
            }
        }
    }
    ensure!(
        !areas.is_empty() && !volumes.is_empty(),
        "缺少动态数据区或简单卷"
    );
    let mut physical = Vec::new();
    for item in volumes {
        let mut len = 0;
        for r in &item.ranges {
            ensure!(
                r.disk == 0
                    && r.offset.is_multiple_of(512)
                    && r.len != 0
                    && r.len.is_multiple_of(512),
                "区段来自其他盘或未按扇区对齐"
            );
            let end = r.offset.checked_add(r.len).context("区段尾部溢出")?;
            ensure!(
                areas
                    .iter()
                    .any(|&(a, b)| r.offset >= a * 512 && end <= b * 512),
                "动态卷有区段超出已知动态数据区，已停止转换"
            );
            physical.push((r.offset, end));
            len = u64::checked_add(len, r.len).context("卷长度溢出")?;
        }
        ensure!(len == item.volume.len && len != 0, "卷的总长度不符");
        let start = item.ranges[0].offset / 512;
        let sectors = len / 512;
        let end = start.checked_add(sectors).context("目标位置溢出")?;
        ensure!(
            areas.iter().any(|&(a, b)| start >= a && end <= b),
            "原卷起点后没有足够的连续动态区，请按卷单独导出"
        );
        let kind = if scheme == Scheme::Gpt {
            layout::BASIC.to_owned()
        } else {
            match item.volume.mbr_type {
                0x01 | 0x04 | 0x06 | 0x07 | 0x0b | 0x0c | 0x0e | 0x11 | 0x12 | 0x14 | 0x16
                | 0x17 | 0x1b | 0x1c | 0x1e | 0x27 | 0x83 => {
                    format!("{:02X}", item.volume.mbr_type)
                }
                _ => "07".to_owned(),
            }
        };
        let name = if scheme == Scheme::Gpt {
            format!("Basic {}", normal.len() + 1)
        } else {
            String::new()
        };
        normal.push(Transfer {
            start,
            sectors,
            kind,
            name,
            attrs: 0,
            active: false,
            parts: item.ranges,
            retained: false,
        });
    }
    physical.sort_unstable();
    ensure!(
        physical.windows(2).all(|v| v[0].1 <= v[1].0),
        "源卷之间存在复用区段"
    );
    normal.sort_by_key(|v| v.start);
    ensure!(
        normal
            .windows(2)
            .all(|v| v[0].start + v[0].sectors <= v[1].start),
        "整理简单卷会与另一分区重叠，请改用按卷导出"
    );
    let mut dest = Disk::new(source.size, 512, scheme)?;
    for v in &normal {
        let n = dest.add(v.start, v.sectors, &v.kind, &v.name)?;
        let p = dest.partition_mut(n)?;
        p.attrs = v.attrs;
        p.active = v.active;
    }
    dest.validate()?;
    Ok((dest, normal))
}
pub fn copy(src: &Stamp, dest: &Path, scheme: Scheme, m: &Meter) -> Result<Vec<Checked>> {
    m.check()?;
    let mut input = vdisk::Disk::from_file(src.open()?)?;
    ensure!(
        matches!(scheme, Scheme::Gpt | Scheme::Mbr) && input.sector_size() == 512,
        "仅支持 512 B 逻辑扇区的单盘简单卷"
    );
    let len = input.len();
    let source = layout::read(&mut input, len, 512)?;
    let volumes = vdisk::ldm_linear_volumes(&mut input)?;
    let (target, transfers) = plan(&source, scheme, volumes)?;
    new_file(dest, |w| {
        w.set_len(len)?;
        target.save(w)?;
        let mut report = Vec::new();
        for v in &transfers {
            let mut offset = v.start * 512;
            for fragment in &v.parts {
                w.seek(SeekFrom::Start(offset))?;
                let expected = pump(
                    &mut input,
                    fragment.offset,
                    fragment.len,
                    w,
                    m,
                    if v.retained {
                        "保留普通分区"
                    } else {
                        "按逻辑顺序写入简单卷"
                    },
                )?;
                ensure!(
                    hash_range(w, offset, fragment.len, m)? == expected,
                    "目标区段内容不一致"
                );
                offset += fragment.len;
            }
            ensure!(offset == (v.start + v.sectors) * 512, "目标分区覆盖不完整");
            let sha256 = hash_range(w, v.start * 512, v.sectors * 512, m)?;
            report.push(Checked {
                start_lba: v.start,
                bytes: v.sectors * 512,
                ranges: v.parts.len(),
                sha256,
                retained: v.retained,
            });
        }
        let d = layout::read(w, len, 512)?;
        d.validate()?;
        ensure!(
            d.scheme == target.scheme && !d.read_only && d.partitions.len() == transfers.len(),
            "回读分区表失败"
        );
        for v in transfers {
            ensure!(
                d.partitions.iter().any(|p| p.start == v.start
                    && p.sectors == v.sectors
                    && p.kind == v.kind
                    && p.attrs == v.attrs
                    && p.active == v.active
                    && p.name == v.name),
                "回读分区范围或属性不符"
            )
        }
        if d.scheme == Scheme::Gpt {
            ensure!(d.primary_valid && d.backup_valid, "新 GPT 主备表检查失败")
        }
        m.check()?;
        Ok(report)
    })
}
