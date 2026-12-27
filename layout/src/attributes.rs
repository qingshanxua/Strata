//! Carry DOS attributes and representable timestamps to new directory entries.
//! Run this after all descendant writes so even read-only folders can be copied.
use crate::{format::fail, fsedit::ExDisk, util::*};
use ferrosys::{Timestamp, exfat, fat};
use fs_exfat::timestamp::Timestamp as ExTime;
use std::{
    collections::BTreeMap,
    io::{Read, Result, Seek, Write},
};

#[derive(Clone, Copy, Debug)]
struct Stamp {
    time: Timestamp,
    offset: Option<i32>,
}
impl Stamp {
    fn utc(time: Timestamp) -> Self {
        Self { time, offset: None }
    }
    fn local(self) -> Result<ExTime> {
        let secs = self.time.secs + i64::from(self.offset.unwrap_or(0)) * 60;
        let local = Timestamp::from_secs(secs).civil();
        ensure(
            (1980..=2107).contains(&local.year),
            "时间戳超出目标文件系统范围",
        )?;
        Ok(ExTime {
            year: local.year as u16,
            month: local.month as u8,
            day: local.day as u8,
            hour: local.hour as u8,
            minute: local.minute as u8,
            second: local.second as u8,
            millisecond: (self.time.nanos / 1_000_000) as u16,
            utc_offset_minutes: self.offset.map(|m| m as i16),
        })
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Metadata {
    pub flags: u16,
    created: Option<Stamp>,
    accessed: Option<Stamp>,
    modified: Option<Stamp>,
}
impl Metadata {
    pub(crate) fn matches(self, after: Self, fs: &str) -> Result<bool> {
        if self.flags != after.flags {
            return Ok(false);
        }
        if fs == "exFAT" {
            for (a, b) in [
                (self.created, after.created),
                (self.modified, after.modified),
                (self.accessed, after.accessed),
            ] {
                if let Some(a) = a {
                    let Some(b) = b else { return Ok(false) };
                    if a.time != b.time || (a.offset.is_some() && a.offset != b.offset) {
                        return Ok(false);
                    }
                }
            }
            return Ok(true);
        }
        let (date, time, _) = fat_date(self.modified)?;
        let (after_date, after_time, _) = fat_date(after.modified)?;
        Ok(fat_date(self.created)? == fat_date(after.created)?
            && fat_date(self.accessed)?.0 == fat_date(after.accessed)?.0
            && (date, time) == (after_date, after_time))
    }
}

impl From<&fat::Node> for Metadata {
    fn from(n: &fat::Node) -> Self {
        let mut out = Self {
            flags: u16::from(n.attributes.bits()) & 0x27,
            ..Self::default()
        };
        if let Some(t) = &n.times {
            out.created = t.create.map(Stamp::utc);
            out.accessed = t.access.map(Stamp::utc);
            out.modified = Some(Stamp::utc(t.modify));
        }
        out
    }
}
impl From<&exfat::Node> for Metadata {
    fn from(n: &exfat::Node) -> Self {
        let mut out = Self {
            flags: n.attributes.bits() & 0x27,
            ..Self::default()
        };
        if let Some(t) = &n.times {
            out.created = Some(Stamp {
                time: t.create,
                offset: t.create_offset,
            });
            out.accessed = Some(Stamp {
                time: t.access,
                offset: t.access_offset,
            });
            out.modified = Some(Stamp {
                time: t.modify,
                offset: t.modify_offset,
            });
        }
        out
    }
}

fn fat_date(stamp: Option<Stamp>) -> Result<(u16, u16, u8)> {
    if let Some(t) = stamp {
        let t = t.local()?;
        let date = ((t.year - 1980) << 9) | (u16::from(t.month) << 5) | u16::from(t.day);
        let time = (u16::from(t.hour) << 11) | (u16::from(t.minute) << 5) | u16::from(t.second / 2);
        let fraction = (t.second % 2) * 100 + (t.millisecond / 10) as u8;
        Ok((date, time, fraction))
    } else {
        Ok((0, 0, 0))
    }
}

fn set_slot(slot: &mut [u8], data: Metadata) -> Result<()> {
    let (date, time, ticks) = fat_date(data.created)?;
    slot[11] = (slot[11] & 0x10) | (data.flags as u8);
    slot[13] = ticks;
    w16(slot, 14, time);
    w16(slot, 16, date);
    w16(slot, 18, fat_date(data.accessed)?.0);
    let (date, time, _) = fat_date(data.modified)?;
    w16(slot, 22, time);
    w16(slot, 24, date);
    Ok(())
}

fn short_name(raw: &[u8]) -> Vec<u8> {
    let mut key = raw[..8].to_vec();
    while key.last() == Some(&b' ') {
        key.pop();
    }
    if raw[8] != b' ' {
        key.push(b'.');
        key.extend_from_slice(&raw[8..11]);
        while key.last() == Some(&b' ') {
            key.pop();
        }
    }
    key.make_ascii_uppercase();
    key
}

fn apply_fat(
    rw: &mut (impl Read + Write + Seek),
    list: &[(&str, Metadata)],
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let b = get(rw, 0, 512)?;
    let (kind, _, cluster_size) = crate::probe::fat(&b).ok_or_else(|| bad("目标 FAT 参数无效"))?;
    let ss = u64::from(u16le(&b, 11));
    let fat_sectors = if kind == "FAT32" {
        u64::from(u32le(&b, 36))
    } else {
        u64::from(u16le(&b, 22))
    };
    let first = (u64::from(u16le(&b, 14)) + u64::from(b[16]) * fat_sectors) * ss
        + align(u64::from(u16le(&b, 17)) * 32, ss);
    // Every new entry is inside a new subdirectory, so even on FAT12/16
    // the parent always owns a cluster chain. The fixed root is never patched.
    let mut groups: BTreeMap<&str, BTreeMap<&[u8], Metadata>> = BTreeMap::new();
    for &(path, value) in list {
        let (dir, name) = path.rsplit_once('/').ok_or_else(|| bad("目录层次不明确"))?;
        ensure(!dir.is_empty() && !name.is_empty(), "禁止更改根目录")?;
        groups
            .entry(dir)
            .or_default()
            .insert(name.as_bytes(), value);
    }
    let mut done = 0u64;
    let total = list.len() as u64;
    for (dir, targets) in groups {
        progress(cb, done, total)?;
        let mut names = BTreeMap::new();
        let chain = {
            let mut reader = fat::Reader::open(&mut *rw).map_err(fail)?;
            let node = reader.lookup(dir.as_bytes()).map_err(fail)?;
            let fat::Storage::Chain(first) = node.storage else {
                return Err(bad("目标目录没有簇链"));
            };
            ensure(node.is_dir(), "目标已不是目录")?;
            for e in reader.read_dir(&node).map_err(fail)? {
                if let Some(meta) = targets.get(e.name.as_slice()) {
                    let key = e.short_name.to_ascii_uppercase();
                    ensure(names.insert(key, *meta).is_none(), "目标短文件名发生冲突")?;
                }
            }
            ensure(names.len() == targets.len(), "未能定位新文件的目录项")?;
            reader.chain(first).map_err(fail)?
        };
        for c in chain {
            progress(cb, done, total)?;
            let start = first + (u64::from(c) - 2) * u64::from(cluster_size);
            let mut buf = get(rw, start, cluster_size as usize)?;
            for (n, slot) in buf.as_chunks_mut::<32>().0.iter_mut().enumerate() {
                if slot[0] == 0 {
                    break;
                }
                if slot[0] == 0xe5 || slot[0] == b'.' || slot[11] & 8 != 0 {
                    continue;
                }
                if let Some(meta) = names.remove(&short_name(slot)) {
                    set_slot(slot, meta)?;
                    put(rw, start + n as u64 * 32, slot)?;
                    done += 1;
                }
            }
            if names.is_empty() {
                break;
            }
        }
        ensure(names.is_empty(), "部分目录项未能保留属性")?;
    }
    Ok(())
}

pub(crate) fn apply(
    rw: &mut (impl Read + Write + Seek + Send),
    pos: u64,
    len: u64,
    fs: &str,
    list: &[(&str, Metadata)],
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    if list.is_empty() {
        return Ok(());
    }
    if fs == "exFAT" {
        let mut vol =
            fs_exfat::write::WriteVolume::mount(ExDisk::new(rw, pos, len)).map_err(fail)?;
        for (i, &(path, meta)) in list.iter().rev().enumerate() {
            progress(cb, i as u64, list.len() as u64)?;
            let times = fs_exfat::write::SetTimes {
                created: meta.created.map(Stamp::local).transpose()?,
                accessed: meta.accessed.map(Stamp::local).transpose()?,
                modified: meta.modified.map(Stamp::local).transpose()?,
            };
            vol.set_times(path, times).map_err(fail)?;
            vol.set_attributes(path, meta.flags).map_err(fail)?;
        }
        vol.unmount().map_err(fail)
    } else {
        apply_fat(&mut Region::new(rw, pos, len), list, cb)
    }
}
