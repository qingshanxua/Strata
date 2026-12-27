//! Locate LDM on an MBR or GPT disk. The resulting extents remain relative to
//! the private header's public data area until all member IDs are reconciled.
use super::records::{self, Catalog};
use super::*;

const META: [u8; 16] = Uuid::from_u128(0x5808c8aa_7e8f_42e0_85d2_e1e90434cfb3).to_bytes_le();
const DATA: [u8; 16] = Uuid::from_u128(0xaf9b60a0_1431_4f62_bc68_3311714a69ad).to_bytes_le();
pub(super) struct Local {
    pub id: Uuid,
    pub group: Uuid,
    pub name: String,
    pub start: u64,
    pub size: u64,
    pub index: usize,
    pub gpt_ranges: Vec<(u64, u64)>,
    pub backup: bool,
}

fn read(d: &mut Disk, lba: u64, n: u64) -> io::Result<Vec<u8>> {
    ensure(n <= 8 * MIB, "LDM 元数据超出读取上限")?;
    let mut buf = vec![0; n as usize];
    d.exact(times(lba, 512)?, &mut buf)?;
    Ok(buf)
}
fn checksum(h: &[u8]) -> bool {
    let total: u32 = h[..8].iter().chain(&h[12..]).map(|&b| u32::from(b)).sum();
    total == be32(h, 8)
}
struct Locator {
    at: u64,
    fallback: u64,
    gpt_meta: Option<(u64, u64)>,
    ranges: Vec<(u64, u64)>,
    backup: bool,
}
fn gpt(d: &mut Disk, at: u64) -> io::Result<Locator> {
    let mut h = read(d, at, 512)?;
    ensure(
        &h[..8] == b"EFI PART" && le64(&h, 24) == at,
        "GPT 主备头或地址无效",
    )?;
    let size = le32(&h, 12) as usize;
    let crc = le32(&h, 16);
    p32(&mut h, 16, 0);
    ensure(
        (92..=512).contains(&size) && crc32fast::hash(&h[..size]) == crc,
        "GPT 头校验失败",
    )?;
    let num = u64::from(le32(&h, 80));
    let step = u64::from(le32(&h, 84));
    ensure(num > 0 && (128..=4096).contains(&step), "GPT 表项参数无效")?;
    let entries = read(d, le64(&h, 72), num * step)?;
    ensure(
        crc32fast::hash(&entries) == le32(&h, 88),
        "GPT 分区数组校验失败",
    )?;
    let mut meta = None;
    let mut ranges = Vec::new();
    for e in entries.chunks_exact(step as usize) {
        if e[..16] != META && e[..16] != DATA {
            continue;
        }
        let first = le64(e, 32);
        let last = le64(e, 40);
        ensure(
            first <= last && first >= le64(&h, 40) && last <= le64(&h, 48) && last < d.size / 512,
            "GPT 动态磁盘分区边界无效",
        )?;
        if e[..16] == META {
            ensure(
                meta.replace((first, last)).is_none(),
                "存在多个 GPT LDM 元数据区",
            )?;
        } else {
            ranges.push((first, last + 1))
        }
    }
    let (first, last) = meta.ok_or_else(|| bad("GPT 未找到动态磁盘元数据分区"))?;
    ensure(
        !ranges.is_empty() && first + 1856 < last,
        "缺少 GPT LDM 数据区或元数据区太短",
    )?;
    Ok(Locator {
        at: last,
        fallback: first + 1856,
        gpt_meta: meta,
        ranges,
        backup: at != 1,
    })
}
fn locate(d: &mut Disk) -> io::Result<Locator> {
    if d.sector != 512 {
        return Err(unsupported("当前 LDM 读取限 512 字节逻辑扇区"));
    }
    ensure(d.size >= MIB && d.size % 512 == 0, "请选择完整磁盘镜像")?;
    let b = read(d, 0, 512)?;
    ensure(b[510..] == [0x55, 0xaa], "缺少磁盘引导扇区签名")?;
    let types = [b[450], b[466], b[482], b[498]];
    if types.contains(&0xee) {
        return gpt(d, 1).or_else(|_| gpt(d, d.size / 512 - 1));
    }
    ensure(types.contains(&0x42), "未发现 MBR 动态分区 0x42 或 GPT LDM")?;
    Ok(Locator {
        at: 6,
        fallback: d.size / 512 - 1,
        gpt_meta: None,
        ranges: Vec::new(),
        backup: false,
    })
}
fn header(d: &mut Disk, sector: u64) -> io::Result<Vec<u8>> {
    let head = read(d, sector, 512)?;
    ensure(
        head.starts_with(b"PRIVHEAD") && checksum(&head),
        "LDM 私有头或校验和无效",
    )?;
    ensure(
        be16(&head, 12) == 2 && matches!(be16(&head, 14), 11 | 12),
        "不支持的 LDM 私有头版本",
    )?;
    Ok(head)
}
fn config_index(d: &mut Disk, lba: u64, total: u64) -> io::Result<(u64, u64)> {
    let toc = read(d, lba, 512)?;
    ensure(
        toc.starts_with(b"TOCBLOCK") && checksum(&toc),
        "LDM 目录校验失败",
    )?;
    for at in [36, 70] {
        if &toc[at..at + 7] == b"config\0" {
            let start = be64(&toc, at + 10);
            let len = be64(&toc, at + 18);
            ensure(start > 0 && len > 0, "LDM 配置索引空白")?;
            range(start, len, total)?;
            return Ok((start, len));
        }
    }
    Err(bad("LDM 目录缺少配置位置"))
}
pub(super) fn load(d: &mut Disk, index: usize) -> io::Result<(Local, Catalog)> {
    let place = locate(d)?;
    let mut backup = place.backup;
    let h = header(d, place.at).or_else(|_| {
        backup = true;
        header(d, place.fallback)
    })?;
    let id = uid(&h[48..112])?;
    let group = uid(&h[176..240])?;
    let mut name = label(&h[240..272]);
    if name.is_empty() {
        name = group.to_string()
    }
    let start = be64(&h, 283);
    let size = be64(&h, 291);
    let db = be64(&h, 299);
    let blocks = be64(&h, 307);
    ensure(
        start > 0 && size > 0 && (16..=16384).contains(&blocks),
        "LDM 数据区或配置区大小异常",
    )?;
    range(db, blocks, d.size / 512)?;
    range(start, size, d.size / 512)?;
    ensure(
        start + size <= db || db + blocks <= start,
        "LDM 配置区与数据区重叠",
    )?;
    if let Some((first, last)) = place.gpt_meta {
        ensure(
            db == first && db + blocks == last + 1,
            "LDM 配置区与 GPT 定义不符",
        )?;
    }
    let (where_, len) = config_index(d, db + 2, blocks)
        .or_else(|_| {
            backup = true;
            config_index(d, db + 1, blocks)
        })
        .or_else(|_| config_index(d, db + blocks - 3, blocks))
        .or_else(|_| config_index(d, db + blocks - 2, blocks))?;
    let bytes = read(d, db + where_, times(len, 512)?)?;
    let cat = records::parse(&bytes, group)?;
    ensure(
        cat.disks.values().filter(|&&v| v == id).count() == 1,
        "LDM 组件 ID 未唯一匹配到物理盘",
    )?;
    Ok((
        Local {
            id,
            group,
            name,
            start,
            size,
            index,
            gpt_ranges: place.ranges,
            backup,
        },
        cat,
    ))
}
