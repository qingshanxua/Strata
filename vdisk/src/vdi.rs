//! VirtualBox VDI 1.1, dynamic and fixed. Entries count physical blocks.
use crate::{
    mapped::{Source, Span},
    util::*,
    writer::Job,
    Disk, Format,
};
use std::io;

pub(crate) fn open(mut src: Source, parent: Option<Disk>) -> io::Result<Disk> {
    let h = src.get(0, 456)?;
    ensure(
        le32(&h, 68) == 0x1_0001 && le32(&h, 72) >= 384,
        "仅支持 VDI 1.1 文件头",
    )?;
    let typ = le32(&h, 76);
    let child = matches!(typ, 3 | 4);
    if !matches!(typ, 1..=4) || child == zeros(&h[424..440]) || (!child && !zeros(&h[440..456])) {
        return Err(unsupported("VDI 类型或父盘信息异常"));
    }
    if child && parent.is_none() {
        return Err(unsupported("差分 VDI 需要显式选择父盘"));
    }
    ensure(child == parent.is_some(), "此 VDI 不需要父盘")?;
    let table = u64::from(le32(&h, 340));
    let data = u64::from(le32(&h, 344));
    let sector = le32(&h, 360);
    let size = le64(&h, 368);
    let block = u64::from(le32(&h, 376));
    let extra = u64::from(le32(&h, 380));
    let entries = u64::from(le32(&h, 384));
    let allocated = le32(&h, 388);
    ensure(
        (512..=128 * MIB).contains(&block) && block.is_power_of_two() && extra <= block,
        "VDI 块大小无效",
    )?;
    ensure(
        entries >= size.div_ceil(block) && u64::from(allocated) <= entries,
        "VDI 块数量不匹配",
    )?;
    ensure(
        table >= 72 + u64::from(le32(&h, 72)) && data <= src.len,
        "VDI 表偏移无效",
    )?;
    range(table, entries * 4, data)?;
    let uid = crate::Identity::Vdi(
        h[392..408].try_into().unwrap(),
        h[408..424].try_into().unwrap(),
    );
    if let Some(p) = &parent {
        let Some(crate::Identity::Vdi(base, revision)) = p.identity else {
            return Err(bad("请选择 VDI 父盘"));
        };
        ensure(
            base == h[424..440]
                && (zeros(&h[440..456]) || revision == h[440..456])
                && p.len() == size
                && p.sector == sector,
            "VDI 父盘 ID、版本或容量不匹配",
        )?;
    }
    let kind = if typ == 1 {
        "动态分配"
    } else if child {
        "差分"
    } else {
        "固定分配"
    };
    let mut image = Disk::mapped_parent(
        src,
        Format::Vdi,
        size,
        sector,
        format!("VDI · {kind} · {allocated}/{entries} 块已分配"),
        parent,
        move |src, at| {
            let i = src.le32(table + 4 * (at / block))?;
            let d = at % block;
            if i == u32::MAX {
                return Ok(Span::absent(child, block - d));
            }
            if i == 0xffff_fffe {
                return Ok(Span::Zero(block - d));
            }
            ensure(i < allocated, "VDI 块索引指向未分配区")?;
            let offset = data + u64::from(i) * (block + extra) + extra;
            Ok(Span::Data(offset + d, block - d))
        },
    )?;
    image.identity = Some(uid);
    Ok(image)
}
pub(crate) fn write(job: &mut Job<'_>) -> io::Result<()> {
    ensure(job.len <= 64 * TIB, "VDI 输出上限为 64 TiB")?;
    let block = MIB;
    let entries = job.len.div_ceil(block);
    let table = 512;
    let data = round(table + entries * 4, 512)?;
    job.out.set_len(data)?;
    let unused = vec![0xff; MIB as usize];
    for pos in (table..data).step_by(MIB as usize) {
        job.report(0)?;
        put_file(job.out, pos, &unused[..MIB.min(data - pos) as usize])?;
    }
    let mut count = 0u32;
    job.blocks(block, |file, i, buf| {
        put_file(file, data + u64::from(count) * block, buf)?;
        put_file(file, table + i * 4, &count.to_le_bytes())?;
        count += 1;
        Ok(())
    })?;
    let mut h = [0; 512];
    bytes(&mut h, 0, b"<<< Strata Virtual Disk Image >>>\n");
    p32(&mut h, 64, 0xbeda107f);
    p32(&mut h, 68, 0x1_0001);
    p32(&mut h, 72, 400); // Header plus LCHS geometry
    p32(&mut h, 76, 1);
    p32(&mut h, 340, table as u32);
    p32(&mut h, 344, data as u32);
    p32(&mut h, 360, 512);
    p64(&mut h, 368, job.len);
    p32(&mut h, 376, block as u32);
    p32(&mut h, 384, entries as u32);
    p32(&mut h, 388, count);
    bytes(&mut h, 392, &uuid::Uuid::new_v4().to_bytes_le());
    bytes(&mut h, 408, &uuid::Uuid::new_v4().to_bytes_le());
    p32(&mut h, 468, 512);
    put_file(job.out, 0, &h)
}
