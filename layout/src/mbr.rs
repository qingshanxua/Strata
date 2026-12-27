//! Legacy primary slots plus the EBR list. An EBR data LBA is EBR-relative;
//! its next-EBR link is relative to the base of the whole extended container.
use crate::{Disk, MAX_PARTITIONS, Partition, Scheme, types::code, util::*};
use std::collections::HashSet;
use std::io::{Read, Result, Seek, Write};

fn extended(c: u8) -> bool {
    matches!(c, 0x05 | 0x0f | 0x85)
}
#[derive(Debug, Clone)]
pub(crate) struct Geometry {
    slot: u32,
    kind: u8,
    container_end: u64,
}
impl Default for Geometry {
    fn default() -> Self {
        Self {
            slot: 4,
            kind: 0x0f,
            container_end: 0,
        }
    }
}
#[derive(Clone, Copy)]
struct Entry {
    boot: u8,
    kind: u8,
    start: u64,
    count: u64,
}
fn records(b: &[u8]) -> impl Iterator<Item = (u32, Entry)> + '_ {
    b[446..510]
        .as_chunks::<16>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, e)| e[4] != 0)
        .map(|(i, e)| {
            (
                i as u32 + 1,
                Entry {
                    boot: e[0],
                    kind: e[4],
                    start: u64::from(u32le(e, 8)),
                    count: u64::from(u32le(e, 12)),
                },
            )
        })
}

fn problem(d: &mut Disk, s: impl Into<String>) {
    d.issues.push(s.into());
    d.read_only = true
}

pub(crate) fn load(r: &mut (impl Read + Seek), size: u64, ss: u32, mbr: &[u8]) -> Result<Disk> {
    let mut d = Disk::new(size, ss, Scheme::Mbr)?;
    d.primary_valid = true;
    d.disk_id = format!("{:08X}", u32le(mbr, 440));
    let mut container = None;
    for (idx, e) in records(mbr) {
        if !matches!(e.boot, 0 | 0x80) {
            d.issues.push(format!("MBR 槽 {idx} 的活动标志无效"))
        }
        if extended(e.kind) {
            if container.is_some() {
                problem(&mut d, "存在多条扩展分区链");
                continue;
            }
            container = Some(e);
            d.mbr = Geometry {
                slot: idx,
                kind: e.kind,
                container_end: e.start + e.count,
            };
        } else {
            d.partitions.push(Partition {
                number: idx,
                kind: format!("{:02X}", e.kind),
                start: e.start,
                sectors: e.count,
                active: e.boot == 0x80,
                ..Default::default()
            });
        }
    }
    if let Some(ext) = container {
        if ext.start == 0 || ext.count == 0 || d.mbr.container_end > d.sectors() {
            problem(&mut d, "扩展分区范围超出镜像")
        } else {
            if d.partitions
                .iter()
                .any(|p| p.start < d.mbr.container_end && p.end() >= ext.start)
            {
                problem(&mut d, "扩展分区和主分区重叠");
            }
            let mut pos = ext.start;
            let mut visited = HashSet::new();
            let mut number = 5;
            loop {
                if pos < ext.start || pos >= d.mbr.container_end {
                    problem(&mut d, "EBR 链超出扩展分区");
                    break;
                }
                if !visited.insert(pos) {
                    problem(&mut d, format!("EBR 链在 LBA {pos} 出现循环"));
                    break;
                }
                if visited.len() + 3 > MAX_PARTITIONS as usize {
                    problem(&mut d, "EBR 链过长");
                    break;
                }
                let sector = match get(r, pos * u64::from(ss), ss as usize) {
                    Ok(v) => v,
                    Err(e) => {
                        problem(&mut d, format!("读取 EBR {pos} 失败，{e}"));
                        break;
                    }
                };
                if u16le(&sector, 510) != 0xaa55 {
                    problem(&mut d, format!("EBR {pos} 缺少签名"));
                    break;
                }
                let mut data = None;
                let mut next = None;
                for (_, e) in records(&sector) {
                    if extended(e.kind) {
                        if next.is_some() {
                            problem(&mut d, "EBR 有多个后继")
                        }
                        next = Some(ext.start + e.start);
                    } else {
                        if data.is_some() {
                            problem(&mut d, "单个 EBR 中存在多个卷")
                        }
                        data = Some(e);
                    }
                }
                if let Some(e) = data {
                    let start = pos + e.start;
                    if e.count == 0 || e.start == 0 || start + e.count > d.mbr.container_end {
                        problem(&mut d, format!("逻辑分区 {number} 超出扩展分区"))
                    }
                    if e.boot != 0 {
                        problem(&mut d, "EBR 含非标准启动标志")
                    }
                    d.partitions.push(Partition {
                        number,
                        kind: format!("{:02X}", e.kind),
                        start,
                        sectors: e.count,
                        logical: true,
                        ebr: Some(pos),
                        ..Default::default()
                    });
                    number += 1;
                } else {
                    problem(&mut d, "EBR 缺少逻辑卷，保留链结构只读")
                }
                if let Some(link) = next {
                    pos = link
                } else {
                    break;
                }
            }
        }
    }
    d.partitions.sort_by_key(|p| p.start);
    d.primary_valid = d.validate().is_ok();
    Ok(d)
}

pub(crate) struct Chain<'a> {
    logical: Vec<&'a Partition>,
    base: u64,
    end: u64,
    slot: u32,
    kind: u8,
}

pub(crate) fn chain(d: &Disk) -> Result<Chain<'_>> {
    let mut logical: Vec<_> = d.partitions.iter().filter(|p| p.logical).collect();
    let mut out = Chain {
        logical: Vec::new(),
        base: 0,
        end: 0,
        slot: d.mbr.slot,
        kind: d.mbr.kind,
    };
    if logical.is_empty() {
        return Ok(out);
    }
    let free = |idx: u32| !d.partitions.iter().any(|p| p.number == idx);
    if !free(out.slot) {
        out.slot = (1..=4)
            .find(|&idx| free(idx))
            .ok_or_else(|| bad("扩展分区需要一个空的 MBR 主槽"))?
    }
    logical.sort_by_key(|p| p.number);
    let base = logical[0]
        .ebr
        .ok_or_else(|| bad("请在逻辑卷前保留一个 EBR 扇区"))?;
    ensure(base >= 1, "EBR 与主引导区重叠")?;
    let mut used = HashSet::new();
    let mut end = base;
    for (i, p) in logical.iter().enumerate() {
        let ebr = p.ebr.ok_or_else(|| bad("逻辑卷没有 EBR 位置"))?;
        ensure(p.number == i as u32 + 5, "逻辑分区序号应从 5 起连续")?;
        ensure(
            ebr >= base && ebr < p.start && used.insert(ebr),
            "逻辑分区 EBR 顺序或位置冲突",
        )?;
        ensure(
            !d.partitions
                .iter()
                .any(|part| part.start <= ebr && part.end() >= ebr),
            "EBR 与分区数据重叠，请为逻辑卷预留一个扇区",
        )?;
        end = end.max(p.start + p.sectors);
    }
    let conflict = |e: u64| {
        d.partitions
            .iter()
            .any(|p| !p.logical && p.start < e && p.end() >= base)
    };
    ensure(!conflict(end), "主分区不可位于扩展分区内部")?;
    let old = d.mbr.container_end;
    if old > end && old <= d.last_usable + 1 && !conflict(old) {
        end = old
    }
    ensure(
        end - base <= u64::from(u32::MAX),
        "扩展分区长度超出 32 位表示范围",
    )?;
    out.logical = logical;
    out.base = base;
    out.end = end;
    Ok(out)
}

fn chs(lba: u64) -> [u8; 3] {
    let cyl = lba / (255 * 63);
    if cyl > 1023 {
        return [0xfe, 0xff, 0xff];
    }
    [
        ((lba / 63) % 255) as u8,
        (lba % 63 + 1) as u8 | (((cyl >> 8) as u8) << 6),
        cyl as u8,
    ]
}
fn record(b: &mut [u8], slot: u32, origin: u64, start: u64, count: u64, kind: u8, active: bool) {
    let base = 446 + 16 * (slot as usize - 1);
    let slot = &mut b[base..base + 16];
    slot[0] = if active { 0x80 } else { 0 };
    slot[1..4].copy_from_slice(&chs(start));
    slot[4] = kind;
    slot[5..8].copy_from_slice(&chs(start + count - 1));
    w32(slot, 8, (start - origin) as u32);
    w32(slot, 12, count as u32)
}

pub(crate) fn save(d: &Disk, rw: &mut (impl Read + Write + Seek)) -> Result<()> {
    let ss = d.sector_size as usize;
    let s = ss as u64;
    let c = chain(d)?;
    let mut mbr = get(rw, 0, ss)?;
    // A deliberately repartitioned superfloppy must not advertise its old
    // volume boot record in front of the newly written partition table.
    if crate::probe::is_vbr(&mbr) {
        mbr[..446].fill(0)
    }
    w32(&mut mbr, 440, parse_hex(&d.disk_id)?);
    mbr[446..510].fill(0);
    w16(&mut mbr, 510, 0xaa55);
    for p in d.partitions.iter().filter(|p| !p.logical) {
        record(
            &mut mbr,
            p.number,
            0,
            p.start,
            p.sectors,
            code(&p.kind)?,
            p.active,
        )
    }
    if !c.logical.is_empty() {
        record(&mut mbr, c.slot, 0, c.base, c.end - c.base, c.kind, false);
        for (i, p) in c.logical.iter().enumerate().rev() {
            let pos = p.ebr.unwrap();
            let mut ebr = get(rw, pos * s, ss)?;
            if u16le(&ebr, 510) != 0xaa55 {
                ebr[..446].fill(0)
            }
            ebr[446..510].fill(0);
            w16(&mut ebr, 510, 0xaa55);
            record(&mut ebr, 1, pos, p.start, p.sectors, code(&p.kind)?, false);
            if let Some(next) = c.logical.get(i + 1) {
                let link = next.ebr.unwrap();
                record(
                    &mut ebr,
                    2,
                    c.base,
                    link,
                    next.start + next.sectors - link,
                    c.kind,
                    false,
                )
            }
            put(rw, pos * s, &ebr)?
        }
    }
    // A leftover valid GPT backup would be mistaken for the active table by some readers.
    // Clear only the eight signature bytes, only outside all live data and EBR ranges.
    for lba in [1, d.sectors() - 1] {
        if d.partitions
            .iter()
            .any(|p| p.ebr == Some(lba) || (p.start <= lba && p.end() >= lba))
        {
            continue;
        }
        let mut sector = get(rw, lba * s, ss)?;
        if sector.starts_with(b"EFI PART") {
            sector[..8].fill(0);
            put(rw, lba * s, &sector)?
        }
    }
    put(rw, 0, &mbr)
}
