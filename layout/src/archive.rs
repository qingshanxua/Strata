//! Portable, checksummed table archive. Sector addresses are re-derived from
//! the embedded partition table before any destination byte can be touched.
use crate::{Disk, Scheme, read, read_table, util::*};
use std::collections::BTreeMap;
use std::io::{Read, Result, Seek, SeekFrom, Write};

const MAGIC: &[u8; 8] = b"STRAPT01";
const LIMIT: usize = 64 * 1024 * 1024;
const HEADER: usize = 32;

fn locations(d: &Disk, boot: bool) -> Result<BTreeMap<u64, bool>> {
    ensure(d.scheme != Scheme::Raw, "整卷镜像没有可备份的分区表")?;
    d.validate()?;
    let mut map = BTreeMap::from([(0, false)]);
    match d.scheme {
        Scheme::Gpt => {
            map.insert(1, false);
            map.insert(d.sectors() - 1, false);
            for base in d.gpt.arrays {
                for pos in base..base + d.gpt.array_sectors(d.sector_size) {
                    map.insert(pos, false);
                }
            }
        }
        Scheme::Mbr => {
            for loc in d.partitions.iter().filter_map(|p| p.ebr) {
                map.insert(loc, false);
            }
        }
        _ => {}
    }
    if boot {
        for p in &d.partitions {
            map.insert(p.start, true);
        }
    }
    Ok(map)
}

/// Save exact metadata sectors. The optional volume payload is only each partition's first sector.
pub fn backup(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
    include_boot: bool,
) -> Result<Vec<u8>> {
    let d = read_table(r, size, sector_size)?;
    let map = locations(&d, include_boot)?;
    let len = HEADER + (8 + sector_size as usize) * map.len() + 4;
    ensure(len <= LIMIT, "备份超过 64 MiB 限制")?;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&sector_size.to_le_bytes());
    out.extend_from_slice(&u32::from(include_boot).to_le_bytes());
    out.extend_from_slice(&(map.len() as u64).to_le_bytes());
    for pos in map.keys() {
        out.extend_from_slice(&pos.to_le_bytes());
        out.extend_from_slice(&get(r, pos * u64::from(sector_size), sector_size as usize)?)
    }
    out.extend_from_slice(&crc32fast::hash(&out).to_le_bytes());
    // A changed source or sparse-table inconsistency must be detected before returning a backup.
    inspect_backup(&out)?;
    Ok(out)
}

struct Sparse<'a> {
    pos: u64,
    ss: u64,
    size: u64,
    map: BTreeMap<u64, &'a [u8]>,
}
impl Read for Sparse<'_> {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        let n = (self.size - self.pos).min(out.len() as u64) as usize;
        let mut off = 0;
        while off < n {
            let at = (self.pos % self.ss) as usize;
            let take = (self.ss as usize - at).min(n - off);
            if let Some(buf) = self.map.get(&(self.pos / self.ss)) {
                out[off..off + take].copy_from_slice(&buf[at..at + take])
            } else {
                out[off..off + take].fill(0)
            }
            self.pos += take as u64;
            off += take;
        }
        Ok(n)
    }
}
impl Seek for Sparse<'_> {
    fn seek(&mut self, from: SeekFrom) -> Result<u64> {
        let pos = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
            SeekFrom::End(by) => self.size.checked_add_signed(by),
        };
        self.pos = pos
            .filter(|&p| p <= self.size)
            .ok_or_else(|| bad("备份中的扇区位置越界"))?;
        Ok(self.pos)
    }
}

fn decode(bytes: &[u8]) -> Result<(Disk, Sparse<'_>, bool)> {
    ensure(
        (HEADER + 4..=LIMIT).contains(&bytes.len()) && bytes.starts_with(MAGIC),
        "不是受支持的 STRAPT01 分区表备份",
    )?;
    let end = bytes.len() - 4;
    ensure(
        crc32fast::hash(&bytes[..end]) == u32le(bytes, end),
        "分区表备份校验失败",
    )?;
    let size = u64le(bytes, 8);
    let ss = u32le(bytes, 16);
    let n = geometry(size, ss)?;
    let stride = ss as usize + 8;
    ensure(
        u32le(bytes, 20) <= 1
            && (end - HEADER).is_multiple_of(stride)
            && u64le(bytes, 24) == ((end - HEADER) / stride) as u64,
        "分区表备份长度或标记错误",
    )?;
    let boot = u32le(bytes, 20) == 1;
    let mut reader = Sparse {
        pos: 0,
        ss: ss as u64,
        size,
        map: BTreeMap::new(),
    };
    for record in bytes[HEADER..end].chunks_exact(stride) {
        let lba = u64le(record, 0);
        ensure(
            lba < n && reader.map.insert(lba, &record[8..]).is_none(),
            "备份中的扇区越界或重复",
        )?;
    }
    let d = read_table(&mut reader, size, ss)?;
    let expected = locations(&d, boot)?;
    ensure(
        expected.keys().eq(reader.map.keys()),
        "备份记录与其分区表结构不一致",
    )?;
    Ok((d, reader, boot))
}

/// Inspect the archived layout and verify its records before opening a writable destination.
pub fn inspect_backup(bytes: &[u8]) -> Result<Disk> {
    decode(bytes).map(|t| t.0)
}

/// Restore only declared table sectors to an equally sized copy, optionally including VBRs.
/// CRC32 checks accidental damage, not authenticity. Use trusted archives only.
pub fn restore(
    rw: &mut (impl Read + Write + Seek),
    size: u64,
    sector_size: u32,
    bytes: &[u8],
    include_boot: bool,
) -> Result<Disk> {
    let (d, reader, boot) = decode(bytes)?;
    ensure(
        size == d.size && sector_size == d.sector_size,
        "目标大小或扇区尺寸与备份不一致",
    )?;
    let s = u64::from(sector_size);
    let selected = locations(&d, boot && include_boot)?;
    for lba in selected.keys().rev() {
        put(rw, lba * s, reader.map[lba])?;
    }
    if d.scheme == Scheme::Mbr {
        // Eliminate stale GPT signatures only if the restored table leaves them unallocated.
        for lba in [1, d.sectors() - 1] {
            if d.partitions
                .iter()
                .any(|p| p.ebr == Some(lba) || (p.start <= lba && p.end() >= lba))
            {
                continue;
            }
            let mut sector = get(rw, lba * s, sector_size as usize)?;
            if sector.starts_with(b"EFI PART") {
                sector[..8].fill(0);
                put(rw, lba * s, &sector)?
            }
        }
    }
    rw.flush()?;
    for lba in selected.keys() {
        ensure(
            get(rw, lba * s, sector_size as usize)? == reader.map[lba],
            "写回后的分区表内容与备份不符",
        )?;
    }
    let restored = read(rw, size, sector_size)?;
    restored.validate()?;
    ensure(
        restored.scheme == d.scheme
            && restored.disk_id == d.disk_id
            && restored.partitions.len() == d.partitions.len(),
        "恢复后的分区表校验失败",
    )?;
    Ok(restored)
}
