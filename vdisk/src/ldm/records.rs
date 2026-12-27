//! Decode the committed variable-length records in a Windows LDM VMDB.
//! No descriptor names are interpreted as paths.
use super::*;
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Volume {
    pub name: String,
    pub len: u64,
    pub components: u64,
    pub mbr: u8,
    pub hint: String,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Component {
    pub owner: u64,
    pub kind: u8,
    pub parts: u64,
    pub stripe: u64,
    pub columns: u64,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Extent {
    pub owner: u64,
    pub disk: u64,
    pub offset: u64,
    pub len: u64,
    pub relative: u64,
    pub index: Option<u64>,
}
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Catalog {
    pub seq: u64,
    pub disks: BTreeMap<u64, Uuid>,
    pub parts: BTreeMap<u64, Extent>,
    pub groups: BTreeMap<u64, Component>,
    pub volumes: BTreeMap<u64, Volume>,
}
struct Fields<'a>(&'a [u8]);
impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        ensure(n <= self.0.len(), "LDM 可变长记录截断")?;
        let (v, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(v)
    }
    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn blob(&mut self) -> io::Result<&'a [u8]> {
        let n = self.byte()?;
        self.take(n as usize)
    }
    fn number(&mut self) -> io::Result<u64> {
        let b = self.blob()?;
        ensure(b.len() <= 8, "LDM 变长整数溢出")?;
        Ok(b.iter().fold(0u64, |v, &x| v << 8 | u64::from(x)))
    }
    fn text(&mut self) -> io::Result<String> {
        Ok(label(self.blob()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(be64(self.take(8)?, 0))
    }
}

fn record(data: &[u8], c: &mut Catalog) -> io::Result<()> {
    ensure(data.len() >= 8, "LDM 记录头不完整")?;
    let kind = data[3];
    let flags = data[2];
    if matches!(kind, 0 | 0x35 | 0x45) {
        return Ok(());
    }
    let n = be32(data, 4) as usize;
    ensure(n > 0 && n <= data.len() - 8, "LDM 记录声明长度超出分片")?;
    ensure(be16(data, 0) == 0, "LDM 记录未提交")?;
    let mut row = Fields(&data[8..8 + n]);
    let id = row.number()?;
    let name = row.text()?;
    let duplicate = match kind {
        0x34 | 0x44 => {
            let guid = if kind == 0x34 {
                uid(row.blob()?)?
            } else {
                Uuid::from_slice(row.take(16)?).map_err(|_| bad("LDM 磁盘 GUID 无效"))?
            };
            c.disks.insert(id, guid).is_some()
        }
        0x33 => {
            row.take(12)?;
            let offset = row.u64()?;
            let relative = row.u64()?;
            let len = row.number()?;
            let owner = row.number()?;
            let disk = row.number()?;
            let index = if flags & 8 != 0 {
                Some(row.number()?)
            } else {
                None
            };
            ensure(len != 0, "LDM 区段长度为零")?;
            c.parts
                .insert(
                    id,
                    Extent {
                        owner,
                        disk,
                        offset,
                        len,
                        relative,
                        index,
                    },
                )
                .is_some()
        }
        0x32 => {
            row.blob()?;
            let kind = row.byte()?;
            row.take(4)?;
            let parts = row.number()?;
            row.take(16)?;
            let owner = row.number()?;
            row.take(1)?;
            let (stripe, columns) = if flags & 16 != 0 {
                (row.number()?, row.number()?)
            } else {
                (0, 0)
            };
            c.groups
                .insert(
                    id,
                    Component {
                        owner,
                        kind,
                        parts,
                        stripe,
                        columns,
                    },
                )
                .is_some()
        }
        0x51 => {
            row.blob()?;
            row.blob()?;
            row.take(14)?;
            let class = row.byte()?;
            ensure(matches!(class, 3 | 4), "LDM 卷类别未知")?;
            row.take(6)?;
            let components = row.number()?;
            row.take(16)?;
            let len = row.number()?;
            row.take(4)?;
            let mbr = row.byte()?;
            row.take(16)?;
            if flags & 8 != 0 {
                row.blob()?;
            }
            if flags & 32 != 0 {
                row.blob()?;
            }
            if flags & 128 != 0 {
                row.number()?;
            }
            let hint = if flags & 2 != 0 {
                row.text()?
            } else {
                String::new()
            };
            ensure(
                len > 0 && components > 0 && !name.is_empty(),
                "LDM 卷名称或大小无效",
            )?;
            c.volumes
                .insert(
                    id,
                    Volume {
                        name,
                        len,
                        components,
                        mbr,
                        hint,
                    },
                )
                .is_some()
        }
        _ => return Err(unsupported(format!("未知 LDM 记录类型 0x{kind:02X}"))),
    };
    ensure(!duplicate, "重复的 LDM 对象编号")
}

pub(super) fn parse(data: &[u8], group: Uuid) -> io::Result<Catalog> {
    ensure(
        data.len() >= 512 && &data[..4] == b"VMDB",
        "缺少 LDM 数据库",
    )?;
    let count = be32(data, 4) as usize;
    let step = be32(data, 8) as usize;
    let first = be32(data, 12) as usize;
    ensure(
        (64..=4096).contains(&step)
            && count <= 65536
            && first >= 512
            && first <= count * step
            && count * step <= data.len(),
        "LDM 数据库槽位范围异常",
    )?;
    ensure(
        be16(data, 16) == 1 && be16(data, 18) == 4 && be16(data, 20) == 10,
        "LDM 数据库存在待完成事务或未知版本",
    )?;
    let seq = be64(data, 117);
    ensure(
        seq == be64(data, 125) && uid(&data[53..117])? == group,
        "LDM 数据库版本或组 ID 不一致",
    )?;
    let mut cat = Catalog {
        seq,
        ..Default::default()
    };
    let mut fragments = BTreeMap::<u32, Vec<Option<&[u8]>>>::new();
    for slot in data[first..count * step].chunks_exact(step) {
        if zeros(slot) {
            continue;
        }
        ensure(&slot[..4] == b"VBLK", "LDM 槽位签名异常")?;
        let total = be16(slot, 14) as usize;
        let index = be16(slot, 12) as usize;
        if total == 0 {
            continue;
        }
        ensure(total <= 16 && index < total, "LDM 记录分片数量或次序异常")?;
        if total == 1 {
            record(&slot[16..], &mut cat)?;
            continue;
        }
        let group = fragments
            .entry(be32(slot, 8))
            .or_insert_with(|| vec![None; total]);
        ensure(
            total == group.len() && group[index].replace(&slot[16..]).is_none(),
            "LDM 记录分片冲突",
        )?;
    }
    for chunks in fragments.into_values() {
        let mut joined = Vec::new();
        for part in chunks {
            joined.extend_from_slice(part.ok_or_else(|| bad("LDM 记录缺失分片"))?)
        }
        record(&joined, &mut cat)?;
    }
    for (i, actual) in [
        cat.volumes.len(),
        cat.groups.len(),
        cat.parts.len(),
        cat.disks.len(),
    ]
    .into_iter()
    .enumerate()
    {
        ensure(
            be32(data, 133 + i * 4) as usize == actual,
            "LDM 已提交记录数量不符",
        )?;
    }
    ensure(
        cat.groups
            .values()
            .all(|g| cat.volumes.contains_key(&g.owner))
            && cat
                .parts
                .values()
                .all(|p| cat.groups.contains_key(&p.owner) && cat.disks.contains_key(&p.disk)),
        "LDM 存在悬空对象引用",
    )?;
    Ok(cat)
}
