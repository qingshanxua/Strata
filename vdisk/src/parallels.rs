//! Parallels expanding single-file images. The extended format records cluster
//! numbers in its block table; the original variant records 512-byte sectors.
use crate::{
    mapped::{Source, Span},
    util::*,
    writer::Job,
    Disk, Format,
};
use std::io;

pub(crate) fn open(mut src: Source) -> io::Result<Disk> {
    let h = src.get(0, 64)?;
    let extended = &h[..16] == b"WithouFreSpacExt";
    ensure(le32(&h, 16) == 2, "未知 Parallels 镜像版本")?;
    ensure(le32(&h, 44) == 0, "Parallels 镜像被占用或未正常关闭")?;
    let block = u64::from(le32(&h, 28)) * 512;
    let entries = u64::from(le32(&h, 32));
    let sectors = if extended {
        le64(&h, 36)
    } else {
        u64::from(le32(&h, 36))
    };
    let size = times(sectors, 512)?;
    ensure(
        block > 0 && entries >= size.div_ceil(block),
        "Parallels 块参数无效",
    )?;
    let first = (u64::from(le32(&h, 48)) * 512).max(round(64 + entries * 4, 512)?);
    ensure(first <= src.len, "Parallels 块表截断")?;
    let unit = if extended { block } else { 512 };
    Disk::mapped(
        src,
        Format::Parallels,
        size,
        512,
        format!("Parallels · 单文件 · {} KiB/块", block / KIB),
        move |src, at| {
            let i = src.le32(64 + 4 * (at / block))?;
            let d = at % block;
            if i == 0 {
                return Ok(Span::Zero(block - d));
            }
            let base = times(u64::from(i), unit)?;
            ensure(base >= first, "Parallels 块指向元数据")?;
            Ok(Span::Data(plus(base, d)?, block - d))
        },
    )
}
pub(crate) fn write(job: &mut Job<'_>) -> io::Result<()> {
    ensure(job.len <= 64 * TIB, "Parallels 输出上限为 64 TiB")?;
    let block = MIB;
    let entries = job.len.div_ceil(block);
    let data = round(64 + entries * 4, block)?;
    job.out.set_len(data)?;
    let mut next = data;
    job.blocks(block, |file, i, buf| {
        put_file(file, next, buf)?;
        put_file(file, 64 + 4 * i, &((next / block) as u32).to_le_bytes())?;
        next += block;
        Ok(())
    })?;
    let mut h = [0; 64];
    bytes(&mut h, 0, b"WithouFreSpacExt");
    p32(&mut h, 16, 2);
    p32(&mut h, 20, 16);
    p32(&mut h, 24, ((job.len / 512) / (16 * 32)) as u32);
    p32(&mut h, 28, (block / 512) as u32);
    p32(&mut h, 32, entries as u32);
    p64(&mut h, 36, job.len / 512);
    p32(&mut h, 48, (data / 512) as u32);
    put_file(job.out, 0, &h)
}
