//! Microsoft Virtual Hard Disk (VHD) v1. All multibyte numbers are big-endian.
use crate::{
    mapped::{Source, Span},
    util::*,
    writer::Job,
    Disk, Format,
};
use std::{
    io,
    time::{SystemTime, UNIX_EPOCH},
};

fn checksum(data: &[u8], field: usize) -> u32 {
    !data[..field]
        .iter()
        .chain(data[field + 4..].iter())
        .map(|&v| u32::from(v))
        .sum::<u32>()
}
pub(crate) fn valid_footer(data: &[u8]) -> bool {
    data.len() == 512 && data.starts_with(b"conectix") && checksum(data, 64) == be32(data, 64)
}

pub(crate) fn open(mut src: Source, f: &[u8], parent: Option<Disk>) -> io::Result<Disk> {
    ensure(be32(f, 12) == 0x1_0000, "未知 VHD 结构版本")?;
    let size = be64(f, 48);
    ensure(
        size > 0 && size % 512 == 0 && size <= 2 * TIB,
        "VHD 容量非法",
    )?;
    let uid = crate::Identity::Vhd(f[68..84].try_into().unwrap());
    let child = be32(f, 60) == 4;
    if child && parent.is_none() {
        return Err(unsupported("差分 VHD 需要显式选择父盘"));
    }
    ensure(child == parent.is_some(), "此 VHD 不需要父盘")?;
    match be32(f, 60) {
        2 => {
            ensure(size == src.len - 512, "固定 VHD 数据与页脚容量不符")?;
            let mut image = Disk::mapped(
                src,
                Format::VhdFixed,
                size,
                512,
                "VHD · 固定分配",
                move |_, at| Ok(Span::Data(at, size - at)),
            )?;
            image.identity = Some(uid);
            return Ok(image);
        }
        3 | 4 => (),
        _ => return Err(unsupported("未知 VHD 类型")),
    }
    let backup = src.get(src.len - 512, 512)? != f;
    let data_end = if backup { src.len } else { src.len - 512 };
    let header_at = be64(f, 16);
    ensure(header_at >= 512 && header_at % 512 == 0, "VHD 动态头未对齐")?;
    let header = src.get(header_at, 1024)?;
    ensure(
        &header[..8] == b"cxsparse"
            && be32(&header, 24) == 0x1_0000
            && checksum(&header, 36) == be32(&header, 36),
        "VHD 动态头签名、版本或校验和异常",
    )?;
    if let Some(p) = &parent {
        let needed = crate::Identity::Vhd(header[40..56].try_into().unwrap());
        ensure(
            !zeros(&header[40..56]) && p.identity == Some(needed) && p.len() == size,
            "VHD 父盘标识或容量不匹配",
        )?;
    }
    let bat = be64(&header, 16);
    let entries = u64::from(be32(&header, 28));
    let block = u64::from(be32(&header, 32));
    ensure(
        (512..=16 * MIB).contains(&block) && block.is_power_of_two(),
        "VHD 块大小超出范围",
    )?;
    ensure(
        bat % 512 == 0 && bat >= header_at + 1024 && entries >= size.div_ceil(block),
        "VHD 分配表缺失",
    )?;
    range(bat, entries * 4, data_end)?;
    let first = round(bat + entries * 4, 512)?;
    let bitmap = round(block.div_ceil(4096), 512)?;
    let note = if backup { " · 采用备用页脚" } else { "" };
    let mut image = Disk::mapped_parent(
        src,
        Format::VhdDynamic,
        size,
        512,
        format!("VHD · 动态分配 · {} KiB/块{note}", block / KIB),
        parent,
        move |src, at| {
            let relative = at % block;
            let base = src.be32(bat + at / block * 4)?;
            if base == u32::MAX {
                return Ok(Span::absent(child, block - relative));
            }
            let addr = u64::from(base) * 512;
            ensure(addr >= first, "VHD 数据块指向元数据")?;
            range(addr, bitmap + block, data_end)?;
            let bits = src.meta(addr, bitmap as usize)?;
            let bit = relative / 512;
            let present = |b: u64| bits[(b / 8) as usize] & (0x80 >> (b % 8)) != 0;
            let set = present(bit);
            // A clear bit inherits the parent, or zero on independent media.
            let mut end = bit + 1;
            while end < block / 512 {
                if end % 8 == 0 && bits[(end / 8) as usize] == if set { 0xff } else { 0 } {
                    end += 8
                } else if present(end) == set {
                    end += 1
                } else {
                    break;
                }
            }
            let n = (end * 512).min(block) - relative;
            Ok(if set {
                Span::Data(addr + bitmap + relative, n)
            } else {
                Span::absent(child, n)
            })
        },
    )?;
    image.identity = Some(uid);
    Ok(image)
}
fn geometry(n: u64) -> (u16, u8, u8) {
    let n = n.min(65_535 * 16 * 255);
    let (mut heads, mut sectors) = (16, 255);
    if n < 65_535 * 16 * 63 {
        sectors = 17;
        let rows = n / sectors;
        heads = rows.div_ceil(1024).max(4);
        if rows >= heads * 1024 || heads > 16 {
            heads = 16;
            sectors = 31
        }
        if n / sectors >= heads * 1024 {
            heads = 16;
            sectors = 63
        }
    }
    ((n / (heads * sectors)) as u16, heads as u8, sectors as u8)
}
fn footer(size: u64, fixed: bool) -> [u8; 512] {
    let mut f = [0; 512];
    bytes(&mut f, 0, b"conectix");
    b32(&mut f, 8, 2);
    b32(&mut f, 12, 0x1_0000);
    b64(&mut f, 16, if fixed { u64::MAX } else { 512 });
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(946_684_800);
    b32(&mut f, 24, seconds.min(u32::MAX as u64) as u32);
    bytes(&mut f, 28, b"STRT");
    b32(&mut f, 32, 0x1_0000);
    bytes(&mut f, 36, b"Wi2k");
    b64(&mut f, 40, size);
    b64(&mut f, 48, size);
    let (mut c, mut h, mut s) = geometry(size / 512);
    // Older VPC drivers including QEMU 8 select CHS for unknown creators,
    // truncating the final tracks. Saturated geometry selects CurrentSize.
    if u64::from(c) * u64::from(h) * u64::from(s) != size / 512 {
        (c, h, s) = (u16::MAX, 16, 255);
    }
    b16(&mut f, 56, c);
    f[58] = h;
    f[59] = s;
    b32(&mut f, 60, if fixed { 2 } else { 3 });
    bytes(&mut f, 68, &id());
    let crc = checksum(&f, 64);
    b32(&mut f, 64, crc);
    f
}
pub(crate) fn write(job: &mut Job<'_>, fixed: bool) -> io::Result<()> {
    ensure(job.len <= 2040 * GIB, "VHD 最大支持 2040 GiB，请换用 VHDX")?;
    let f = footer(job.len, fixed);
    if fixed {
        job.flat()?;
        return put_file(job.out, job.len, &f);
    }
    let block = 2 * MIB;
    let entries = job.len.div_ceil(block);
    let mut header = [0u8; 1024];
    bytes(&mut header, 0, b"cxsparse");
    b64(&mut header, 8, u64::MAX);
    b64(&mut header, 16, 1536);
    b32(&mut header, 24, 0x1_0000);
    b32(&mut header, 28, entries as u32);
    b32(&mut header, 32, block as u32);
    let crc = checksum(&header, 36);
    b32(&mut header, 36, crc);
    let mut bat = vec![0xff; round(entries * 4, 512)? as usize];
    let mut next = 1536 + bat.len() as u64;
    let size = job.len;
    job.blocks(block, |file, i, buf| {
        b32(&mut bat, i as usize * 4, (next / 512) as u32);
        let sectors = block.min(size - i * block) / 512;
        let mut bitmap = [0; 512];
        bitmap[..(sectors / 8) as usize].fill(0xff);
        if sectors % 8 != 0 {
            bitmap[(sectors / 8) as usize] = 0xff << (8 - sectors % 8)
        }
        put_file(file, next, &bitmap)?;
        put_file(file, next + 512, buf)?;
        next += 512 + block;
        Ok(())
    })?;
    put_file(job.out, 0, &f)?;
    put_file(job.out, 512, &header)?;
    put_file(job.out, 1536, &bat)?;
    put_file(job.out, next, &f)
}
