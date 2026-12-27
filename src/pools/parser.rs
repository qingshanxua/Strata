//! SPACEDB/SDBC and fixed 64-byte SDBB records, read-only.
//! Parses observed Storage Spaces SDBB/SPACEDB on-disk profiles. All offsets passed to
//! the reader are relative to the selected member partition.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(super) const MAX_SLOTS: usize = 65536;
const SLOT: usize = 64;
const FRAG: usize = 48;
const MAX_RECORD: usize = 64 << 10;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Drive {
    pub id: u64,
    pub guid: Uuid,
    pub label: String,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Space {
    pub id: u64,
    pub guid: Uuid,
    pub label: String,
    pub note: String,
    pub units: u64,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Location {
    pub space: u64,
    pub logical: u64,
    pub column: u64,
    pub mirror: u64,
    pub disk: u64,
    pub physical: u64,
}

#[derive(Default, Debug, Eq, PartialEq)]
pub(super) struct Db {
    pub pool: Uuid,
    pub drives: BTreeMap<u64, Drive>,
    pub spaces: BTreeMap<u64, Space>,
    pub map: Vec<Location>,
}
#[derive(Debug)]
pub(super) struct Header {
    pub db: Db,
    pub identity: Uuid,
    pub base: u64,
    pub bytes: u64,
    pub digest: [u8; 32],
    pub stamp: u64,
}

struct Fields<'a>(&'a [u8]);
impl<'a> Fields<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (d, t) = self
            .0
            .split_at_checked(len)
            .context("SDBB 字段超出了记录长度")?;
        self.0 = t;
        Ok(d)
    }
    fn field(&mut self) -> Result<&'a [u8]> {
        let n = self.take(1)?[0] as usize;
        self.take(n)
    }
    fn number(&mut self) -> Result<u64> {
        let raw = self.field()?;
        ensure!(raw.len() <= 8, "SDBB 数字太长");
        Ok(raw.iter().fold(0u64, |a, b| (a << 8) | *b as u64))
    }
    fn guid(&mut self) -> Result<Uuid> {
        guid(self.take(16)?)
    }
    fn name(&mut self) -> Result<String> {
        let n = u16::from_be_bytes(self.take(2)?.try_into()?) as usize;
        ensure!(n <= 2048, "存储空间名称或描述过长");
        let raw = self.take(n * 2)?;
        let words = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect::<Vec<_>>();
        let s = String::from_utf16(&words).context("存储池元数据中的文字编码异常")?;
        Ok(s.trim_matches('\0')
            .chars()
            .filter(|c| !c.is_control())
            .collect())
    }
}

fn guid(a: &[u8]) -> Result<Uuid> {
    let id = Uuid::from_slice_le(a)?;
    ensure!(!id.is_nil() && !id.is_max(), "存储池 GUID 无效");
    Ok(id)
}
fn word(a: &[u8]) -> u16 {
    u16::from_be_bytes([a[0], a[1]])
}
fn dword(a: &[u8]) -> u32 {
    u32::from_be_bytes([a[0], a[1], a[2], a[3]])
}

fn parse_space(mut f: Fields<'_>, profile: Profile, prefix: bool) -> Result<Space> {
    let id = f.number()?;
    if prefix {
        ensure!(f.field()?.len() == 1, "虚拟磁盘标记无效")
    }
    let guid = f.guid()?;
    let label = f.name()?;
    let note = f.name()?;
    f.take(3)?;
    let size = f.number()?;
    let factor = profile.capacity_unit();
    ensure!(
        size > 0 && size % factor == 0 && size / factor <= 1 << 26,
        "此容量不符合所选版本的完整分配单元"
    );
    Ok(Space {
        id,
        guid,
        label,
        note,
        units: size / factor,
    })
}
fn mapping(mut f: Fields<'_>, profile: Profile) -> Result<Location> {
    for _ in 0..3 {
        f.field()?;
    }
    match profile {
        Profile::Win8 => (),
        Profile::Win11 => {
            f.take(1)?;
            f.field()?;
        }
        _ => {
            f.field()?;
            f.field()?;
        }
    }
    let space = f.number()?;
    let logical = f.number()?;
    let column = f.number()?;
    let mirror = if profile == Profile::Win8 {
        0
    } else {
        let copy = f.number()?;
        f.field()?;
        copy
    };
    let disk = f.number()?;
    let physical = f.number()?;
    Ok(Location {
        space,
        logical,
        column,
        mirror,
        disk,
        physical,
    })
}
fn decode(raw: &[u8], profile: Profile, pool: Uuid, m: &Meter) -> Result<Db> {
    // Each slot contributes 48 bytes. Consecutive fragments of different
    // records may be interleaved in the metadata table.
    let mut groups = BTreeMap::<u32, Vec<(u16, &[u8])>>::new();
    for (i, slot) in raw.as_chunks::<SLOT>().0.iter().enumerate() {
        if i % 512 == 0 {
            m.check()?
        }
        if word(&slot[14..]) == 0 {
            continue;
        }
        ensure!(&slot[..4] == b"SDBB", "第 {} 个 SDBB 槽位缺少标记", i + 8);
        let key = dword(&slot[8..]);
        let seq = word(&slot[12..]);
        let v = groups.entry(key).or_default();
        ensure!(
            v.len() < (MAX_RECORD + 8).div_ceil(FRAG),
            "SDBB 单条记录太大"
        );
        v.push((seq, &slot[16..]));
    }
    let mut db = Db {
        pool,
        ..Default::default()
    };
    let mut found = false;
    for (_key, mut slots) in groups {
        slots.sort_unstable_by_key(|p| p.0);
        ensure!(
            slots[0].0 <= 1
                && slots
                    .windows(2)
                    .all(|p| p[0].0.checked_add(1) == Some(p[1].0)),
            "SDBB 分片不连续或编号重复"
        );
        let mut buf = Vec::with_capacity(slots.len() * FRAG);
        for (_, part) in slots {
            buf.extend_from_slice(part)
        }
        let n = dword(&buf[4..]) as usize;
        ensure!(
            n <= MAX_RECORD && (n + 8).div_ceil(FRAG) == buf.len() / FRAG,
            "SDBB 分片数与记录长度不符"
        );
        let body = &buf[8..8 + n];
        let mut values = Fields(body);
        match buf[0] {
            1 => {
                values.field()?;
                values.field()?;
                ensure!(!found && values.guid()? == pool, "存储池标识存在冲突");
                found = true;
            }
            2 => {
                let id = values.number()?;
                values.field()?;
                let item = Drive {
                    id,
                    guid: values.guid()?,
                    label: values.name()?,
                };
                ensure!(
                    db.drives.insert(id, item).is_none() && db.drives.len() <= 1024,
                    "物理盘编号重复或过多"
                );
            }
            3 => {
                let with_flag = parse_space(Fields(body), profile, true);
                let without_flag = parse_space(Fields(body), profile, false);
                let space = match (with_flag, without_flag) {
                    (Ok(_), Ok(_)) => bail!("虚拟磁盘记录有两种解释，停止组装"),
                    (Ok(v), _) | (_, Ok(v)) => v,
                    (Err(e), _) => {
                        return Err(e).context("虚拟磁盘记录不匹配，请检查创建时的系统版本");
                    }
                };
                ensure!(
                    db.spaces.insert(space.id, space).is_none() && db.spaces.len() <= 1024,
                    "存储空间编号重复或过多"
                );
            }
            4 => db.map.push(mapping(values, profile)?),
            _ => (),
        }
    }
    ensure!(found && !db.drives.is_empty(), "未找到存储池及成员盘记录");
    let mut unique = std::collections::HashSet::new();
    ensure!(
        db.drives.values().all(|d| unique.insert(d.guid))
            && db.spaces.values().all(|d| unique.insert(d.guid)),
        "存在重复的磁盘标识"
    );
    ensure!(
        db.map
            .iter()
            .all(|p| db.drives.contains_key(&p.disk) && db.spaces.contains_key(&p.space)),
        "分配表引用了未知的设备或空间"
    );
    db.map.sort_unstable();
    Ok(db)
}

fn locate(disk: &mut Disk) -> Result<(u64, u64)> {
    let len = disk.len();
    ensure!(len >= 8192, "成员镜像太短");
    if read_at(disk, 0, 8)? == b"SPACEDB " {
        return Ok((0, len));
    }
    // Never assume a fixed partition index or a fixed partition offset.
    for size in [512u64, 4096] {
        if !len.is_multiple_of(size) || read_at(disk, size, 8)? != b"EFI PART" {
            continue;
        }
        let table = layout::read(disk, len, size as u32)?;
        ensure!(
            table.scheme == layout::Scheme::Gpt
                && table.primary_valid
                && table.backup_valid
                && table.issues.is_empty(),
            "成员盘的 GPT 主备表不完整，请另用完整的存储池分区镜像"
        );
        let mut candidate = None;
        for p in table.partitions {
            let at = p.start.checked_mul(size).context("分区起点溢出")?;
            let bytes = p.sectors.checked_mul(size).context("分区长度溢出")?;
            ensure!(at <= len && bytes <= len - at, "分区范围越界");
            if bytes >= 8192 && read_at(disk, at, 8)? == b"SPACEDB " {
                ensure!(
                    candidate.is_none(),
                    "同一镜像有多个存储池分区，请单独导出所需分区"
                );
                candidate = Some((at, bytes));
            }
        }
        return candidate.context("GPT 中没有以 SPACEDB 开始的分区");
    }
    bail!("请选择存储池成员的 GPT 整盘镜像或 SPACEDB 分区镜像")
}

pub(super) fn header(disk: &mut Disk, profile: Profile, m: &Meter) -> Result<Header> {
    m.check()?;
    let (base, bytes) = locate(disk)?;
    let h = read_at(disk, base, 0x1200)?;
    let pos = if profile == Profile::Win8 { 16 } else { 32 };
    let pool = guid(&h[pos..pos + 16])?;
    let identity = guid(&h[pos + 16..pos + 32])?;
    let control = &h[4096..];
    ensure!(
        &control[..8] == b"SDBC    " && guid(&control[16..32])? == pool && pool != identity,
        "SPACEDB 与 SDBC 不一致，请核对创建时的系统版本"
    );
    ensure!(
        dword(&control[36..]) == SLOT as u32,
        "仅支持每条 64 字节的 SDBB 槽位"
    );
    let end = dword(&control[40..]) as usize;
    ensure!((9..=MAX_SLOTS).contains(&end), "超出可解析的记录数量");
    let size = (end - 8) * SLOT;
    ensure!(size as u64 <= bytes - 0x1200, "存储池记录超出分区");
    let raw = read_at(disk, base + 0x1200, size)?;
    let db = decode(&raw, profile, pool, m)?;
    ensure!(
        db.drives.values().any(|p| p.guid == identity),
        "当前成员盘未在存储池目录中登记"
    );
    let stamp = u64::from_be_bytes(control[72..80].try_into()?);
    let digest = Sha256::new()
        .chain_update(h)
        .chain_update(raw)
        .finalize()
        .into();
    Ok(Header {
        db,
        identity,
        base,
        bytes,
        digest,
        stamp,
    })
}
