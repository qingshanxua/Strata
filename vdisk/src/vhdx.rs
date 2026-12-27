//! MS-VHDX base images and explicit differencing chains. Refuse active logs.
use crate::{
    mapped::{Source, Span},
    util::*,
    writer::Job,
    Disk, Format,
};
use std::io;
use uuid::Uuid;

type Guid = [u8; 16];
const fn guid(n: u128) -> Guid {
    Uuid::from_u128(n).to_bytes_le()
}
const BAT: Guid = guid(0x2dc27766_f623_4200_9d64_115e9bfd4a08);
const META: Guid = guid(0x8b7ca206_4790_4b9a_b8fe_575f050f886e);
const PARAM: Guid = guid(0xcaa16737_fa36_4d43_b3b6_33f0aa44e76b);
const SIZE: Guid = guid(0x2fa54224_cd1b_4876_b211_5dbed83bf4b8);
const ID: Guid = guid(0xbeca12ab_b2e6_4523_93ef_c309e000c746);
const LOGICAL: Guid = guid(0x8141bf1d_a96f_4709_ba47_f233a8faab5f);
const PHYSICAL: Guid = guid(0xcda348c7_445d_4471_9cc9_e9885251c556);
const PARENT: Guid = guid(0xa8d35f2d_b30b_454d_abf7_d3d84834ab0c);
const ITEMS: [Guid; 5] = [PARAM, SIZE, ID, LOGICAL, PHYSICAL];
const SLOT: u64 = 64 * KIB;

fn seal(buf: &mut [u8]) {
    p32(buf, 4, 0);
    let check = crc32c(buf);
    p32(buf, 4, check);
}
fn valid(buf: &mut [u8], magic: &[u8; 4]) -> bool {
    if &buf[..4] != magic {
        return false;
    }
    let old = le32(buf, 4);
    seal(buf);
    le32(buf, 4) == old
}
fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.0 + b.1 && b.0 < a.0 + a.1
}
fn bat_entries(len: u64, block: u64, ratio: u64) -> u64 {
    let n = len.div_ceil(block);
    n + (n - 1) / ratio
}

// The image can contain a UNC path or a raw-device path. Parse linkage IDs
// only. A path is never returned to the caller or passed to the operating system.
fn parent_links(data: &[u8]) -> io::Result<Vec<[u8; 16]>> {
    ensure(
        data.len() >= 20 && data[..16] == guid(0xb04aefb7_d19e_4a81_b789_25b8e9445913),
        "VHDX 父盘定位器类型不匹配",
    )?;
    let count = le16(data, 18) as usize;
    let table_end = 20 + count * 12;
    ensure(count > 0 && table_end <= data.len(), "VHDX 父盘定位表越界")?;
    let mut id = [None; 2];
    for i in 0..count {
        let entry = 20 + i * 12;
        let field = |idx: usize| -> io::Result<&[u8]> {
            let start = le32(data, entry + 4 * idx) as usize;
            let len = le16(data, entry + 8 + 2 * idx) as usize;
            ensure(
                start >= table_end
                    && len != 0
                    && len % 2 == 0
                    && start <= data.len()
                    && len <= data.len() - start,
                "VHDX 父盘定位项越界",
            )?;
            Ok(&data[start..start + len])
        };
        let decode = |bytes: &[u8]| -> io::Result<String> {
            let words: Vec<u16> = bytes.chunks_exact(2).map(|b| le16(b, 0)).collect();
            String::from_utf16(&words).map_err(|_| bad("VHDX 父盘标识编码无效"))
        };
        let key = field(0)?;
        let val = field(1)?;
        if key.len() > 64 {
            continue;
        }
        let slot = match decode(key)?.trim_end_matches('\0') {
            "parent_linkage" => 0,
            "parent_linkage2" => 1,
            _ => continue,
        };
        ensure(
            val.len() <= 80 && id[slot].is_none(),
            "VHDX 父盘标识长度异常或重复",
        )?;
        let value = decode(val)?;
        let uuid = uuid::Uuid::parse_str(value.trim_end_matches('\0'))
            .map_err(|_| bad("VHDX 父盘 GUID 格式异常"))?;
        // Windows writes a nil parent_linkage2 as a spare slot. It conveys
        // no identity and must never authorize a parent with an empty GUID.
        ensure(slot == 1 || !uuid.is_nil(), "VHDX 主父盘 GUID 为空")?;
        id[slot] = Some(uuid.to_bytes_le());
    }
    ensure(id[0].is_some(), "VHDX 缺少父盘版本标识")?;
    Ok(id
        .into_iter()
        .flatten()
        .filter(|value| !zeros(value))
        .collect())
}

pub(crate) fn open(mut src: Source, parent: Option<Disk>) -> io::Result<Disk> {
    let mut h1 = src.get(SLOT, 4096)?;
    let mut h2 = src.get(2 * SLOT, 4096)?;
    let header = match (valid(&mut h1, b"head"), valid(&mut h2, b"head")) {
        (false, false) => return Err(bad("VHDX 两个文件头均校验失败")),
        (true, false) => h1,
        (false, true) => h2,
        (true, true) => {
            let a = le64(&h1, 8);
            let b = le64(&h2, 8);
            ensure(a != b, "VHDX 两个文件头序号冲突")?;
            if a > b {
                h1
            } else {
                h2
            }
        }
    };
    ensure(le16(&header, 66) == 1, "未知 VHDX 版本")?;
    let uid = crate::Identity::Vhdx(header[32..48].try_into().unwrap());
    if !zeros(&header[48..64]) {
        return Err(unsupported("VHDX 含未回放的日志，拒绝使用过期分配表"));
    }
    let log = (le64(&header, 72), u64::from(le32(&header, 68)));
    ensure(
        log.0 >= MIB && log.0 % MIB == 0 && log.1 >= MIB && log.1 % MIB == 0,
        "VHDX 日志区未对齐",
    )?;
    range(log.0, log.1, src.len)?;
    let mut regions = vec![(0, MIB), log];
    let mut r1 = src.get(3 * SLOT, SLOT)?;
    let mut r2 = src.get(4 * SLOT, SLOT)?;
    let table = match (valid(&mut r1, b"regi"), valid(&mut r2, b"regi")) {
        (true, true) => {
            ensure(r1 == r2, "VHDX 区域表副本不一致")?;
            r1
        }
        (true, false) => r1,
        (false, true) => r2,
        _ => return Err(bad("VHDX 主备区域表均校验失败")),
    };
    let count = le32(&table, 8) as usize;
    ensure(count <= 2047, "VHDX 区域表溢出")?;
    let (mut bat, mut meta) = (None, None);
    for entry in table[16..].chunks_exact(32).take(count) {
        let id: Guid = entry[..16].try_into().unwrap();
        let region = (le64(entry, 16), u64::from(le32(entry, 24)));
        range(region.0, region.1, src.len)?;
        ensure(
            region.0 % MIB == 0
                && region.1 % MIB == 0
                && region.1 != 0
                && !regions.iter().any(|&r| overlaps(r, region)),
            "VHDX 区域重叠或未对齐",
        )?;
        regions.push(region);
        match id {
            BAT => ensure(bat.replace(region).is_none(), "VHDX 包含重复 BAT")?,
            META => ensure(meta.replace(region).is_none(), "VHDX 包含重复元数据表")?,
            _ if le32(entry, 28) & 1 != 0 => return Err(unsupported("VHDX 含未知必需区域")),
            _ => (),
        }
    }
    let bat = bat.ok_or_else(|| bad("VHDX 缺少 BAT"))?;
    let meta = meta.ok_or_else(|| bad("VHDX 缺少元数据"))?;
    let table = src.get(meta.0, SLOT)?;
    let count = le16(&table, 10) as usize;
    ensure(
        &table[..8] == b"metadata" && count <= 2047,
        "VHDX 元数据表损坏",
    )?;
    let mut found = [false; 5];
    let (mut block, mut size, mut sector, mut fixed) = (0, 0, 0, false);
    let mut child = false;
    let mut links = None;
    let mut used = Vec::new();
    for entry in table[32..].chunks_exact(32).take(count) {
        let item: Guid = entry[..16].try_into().unwrap();
        let start = u64::from(le32(entry, 16));
        let n = u64::from(le32(entry, 20));
        if n > 0 {
            range(start, n, meta.1)?;
            ensure(
                start >= SLOT && n <= MIB && !used.iter().any(|&r| overlaps(r, (start, n))),
                "VHDX 元数据互相重叠或越界",
            )?;
            used.push((start, n));
        }
        if item == PARENT {
            if parent.is_none() {
                return Err(unsupported("差分 VHDX 需要显式选择父盘"));
            }
            ensure(links.is_none() && n >= 20, "VHDX 父盘定位器重复或缺失")?;
            links = Some(parent_links(&src.get(meta.0 + start, n)?)?);
            continue;
        }
        let Some(i) = ITEMS.iter().position(|id| *id == item) else {
            if le32(entry, 24) & 4 != 0 {
                return Err(unsupported("VHDX 含未知必需元数据"));
            }
            continue;
        };
        ensure(
            !found[i] && start >= SLOT && n == [8, 8, 16, 4, 4][i],
            "VHDX 元数据条目重复或字段异常",
        )?;
        found[i] = true;
        range(start, n, meta.1)?;
        let value = src.get(meta.0 + start, n)?;
        match item {
            PARAM => {
                block = u64::from(le32(&value, 0));
                fixed = le32(&value, 4) & 1 != 0;
                child = le32(&value, 4) & 2 != 0;
            }
            SIZE => size = le64(&value, 0),
            LOGICAL => sector = le32(&value, 0),
            PHYSICAL => ensure(
                matches!(le32(&value, 0), 512 | 4096),
                "VHDX 物理扇区参数无效",
            )?,
            _ => (),
        }
    }
    ensure(
        found.into_iter().all(|v| v)
            && matches!(sector, 512 | 4096)
            && size > 0
            && size <= 64 * TIB
            && size % u64::from(sector) == 0
            && (MIB..=256 * MIB).contains(&block)
            && block.is_power_of_two(),
        "VHDX 元数据缺失或容量、扇区、块大小无效",
    )?;
    let ratio = (1u64 << 23) * u64::from(sector) / block;
    ensure(
        child == links.is_some() && child == parent.is_some(),
        "VHDX 差分标志与父盘信息不符",
    )?;
    if let (Some(p), Some(ids)) = (&parent, links) {
        let Some(crate::Identity::Vhdx(id)) = p.identity else {
            return Err(bad("请选择 VHDX 父盘"));
        };
        ensure(
            ids.contains(&id) && p.len() == size && p.sector == sector,
            "VHDX 父盘数据版本、扇区大小或容量不匹配",
        )?;
    }
    let required = if child {
        size.div_ceil(block).div_ceil(ratio) * (ratio + 1)
    } else {
        bat_entries(size, block, ratio)
    };
    ensure(required * 8 <= bat.1, "VHDX BAT 容量不足")?;
    let kind = if child {
        "差分"
    } else if fixed {
        "固定"
    } else {
        "动态"
    };
    let mut image = Disk::mapped_parent(
        src,
        Format::Vhdx,
        size,
        sector,
        format!("VHDX · {kind} · {} MiB/块", block / MIB),
        parent,
        move |src, at| {
            let index = at / block;
            let rel = at % block;
            let raw = src.le64(bat.0 + 8 * (index + index / ratio))?;
            ensure(raw & 0x000f_fff8 == 0, "VHDX BAT 保留位非零")?;
            match raw & 7 {
                0 => Ok(Span::absent(child, block - rel)),
                1..=3 => Ok(Span::Zero(block - rel)),
                6 | 7 => {
                    let base = raw & !(MIB - 1);
                    range(base, block, src.len)?;
                    ensure(
                        !regions.iter().any(|&r| overlaps((base, block), r)),
                        "VHDX 块覆盖元数据",
                    )?;
                    if raw & 7 == 7 {
                        ensure(child, "独立 VHDX 出现部分分配块")?;
                        let sb_entry = (index / ratio) * (ratio + 1) + ratio;
                        let sb = src.le64(bat.0 + 8 * sb_entry)?;
                        ensure(sb & (MIB - 1) == 6, "VHDX 部分分配块缺少扇区位图")?;
                        let bitmap = sb & !(MIB - 1);
                        range(bitmap, MIB, src.len)?;
                        ensure(
                            !overlaps((bitmap, MIB), (base, block))
                                && !regions.iter().any(|&r| overlaps((bitmap, MIB), r)),
                            "VHDX 扇区位图与数据或元数据重叠",
                        )?;
                        let unit = u64::from(sector);
                        let bit = ((index % ratio) * block + rel) / unit;
                        // Read consecutive sectors from the same layer in one
                        // request, bounded by one cache request and this block.
                        let first = bit % 8;
                        let remaining = (block - rel).div_ceil(unit);
                        let end = (first + remaining).min(4096 * 8);
                        let bits = src.meta(bitmap + bit / 8, end.div_ceil(8) as usize)?;
                        let present = |i: u64| bits[(i / 8) as usize] & (1 << (i % 8)) != 0;
                        let child_data = present(first);
                        let mut i = first + 1;
                        while i < end {
                            if i % 8 == 0
                                && i + 8 <= end
                                && bits[(i / 8) as usize] == if child_data { 0xff } else { 0 }
                            {
                                i += 8
                            } else if present(i) == child_data {
                                i += 1
                            } else {
                                break;
                            }
                        }
                        let count = unit * (i - first) - rel % unit;
                        return Ok(if child_data {
                            Span::Data(base + rel, count)
                        } else {
                            Span::Inherited(count)
                        });
                    }
                    Ok(Span::Data(base + rel, block - rel))
                }
                _ => Err(bad("VHDX BAT 状态无效")),
            }
        },
    )?;
    image.identity = Some(uid);
    Ok(image)
}

pub(crate) fn write(job: &mut Job<'_>) -> io::Result<()> {
    ensure(job.len <= 64 * TIB, "VHDX 上限为 64 TiB")?;
    let block = if job.len <= 2 * TIB { 2 * MIB } else { 8 * MIB };
    let sector = u64::from(job.sector);
    let ratio = (1u64 << 23) * sector / block;
    let bat = 2 * MIB;
    let bat_len = round(bat_entries(job.len, block, ratio) * 8, MIB)?;
    let meta = bat + bat_len;
    let mut next = meta + MIB;
    job.out.set_len(next)?;
    job.blocks(block, |file, i, buf| {
        put_file(file, next, buf)?;
        put_file(file, bat + 8 * (i + i / ratio), &(next | 6).to_le_bytes())?;
        next += block;
        Ok(())
    })?;
    let mut table = vec![0u8; SLOT as usize];
    bytes(&mut table, 0, b"metadata");
    p16(&mut table, 10, 5);
    let mut offset = SLOT;
    for (i, value) in [
        block.to_le_bytes().to_vec(),
        job.len.to_le_bytes().to_vec(),
        Uuid::new_v4().to_bytes_le().to_vec(),
        (sector as u32).to_le_bytes().to_vec(),
        4096u32.to_le_bytes().to_vec(),
    ]
    .iter()
    .enumerate()
    {
        let pos = 32 + i * 32;
        bytes(&mut table, pos, &ITEMS[i]);
        p32(&mut table, pos + 16, offset as u32);
        p32(&mut table, pos + 20, value.len() as u32);
        p32(&mut table, pos + 24, if i == 0 { 4 } else { 6 });
        put_file(job.out, meta + offset, value)?;
        offset += value.len() as u64;
    }
    put_file(job.out, meta, &table)?;
    table.fill(0);
    bytes(&mut table, 0, b"regi");
    p32(&mut table, 8, 2);
    for (i, (id, at, len)) in [(BAT, bat, bat_len), (META, meta, MIB)].iter().enumerate() {
        let pos = 16 + i * 32;
        bytes(&mut table, pos, id);
        p64(&mut table, pos + 16, *at);
        p32(&mut table, pos + 24, *len as u32);
        p32(&mut table, pos + 28, 1);
    }
    seal(&mut table);
    put_file(job.out, 3 * SLOT, &table)?;
    put_file(job.out, 4 * SLOT, &table)?;
    let mut header = [0u8; 4096];
    bytes(&mut header, 0, b"head");
    bytes(&mut header, 16, &Uuid::new_v4().to_bytes_le());
    bytes(&mut header, 32, &Uuid::new_v4().to_bytes_le());
    p16(&mut header, 66, 1);
    p32(&mut header, 68, MIB as u32);
    p64(&mut header, 72, MIB);
    for i in [1, 2] {
        p64(&mut header, 8, i);
        seal(&mut header);
        put_file(job.out, i * SLOT, &header)?;
    }
    let mut id = [0; 64];
    bytes(&mut id, 0, b"vhdxfile");
    for (i, c) in "Strata".encode_utf16().enumerate() {
        p16(&mut id, 8 + 2 * i, c)
    }
    put_file(job.out, 0, &id)
}

#[test]
fn crc32c_vector() {
    assert_eq!(crc32c(b"123456789"), 0xe3069283);
}
