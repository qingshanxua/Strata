//! VMware sparse extents. Names in a descriptor are metadata, never paths to open.
use crate::{
    mapped::{Packed, Source, Span},
    util::*,
    writer::Job,
    Disk, Format,
};
use std::io;
mod parts;
pub use parts::{vmdk_parts, VmdkPart};

#[derive(Default)]
struct Desc {
    cid: Option<u32>,
    parent: Option<u32>,
}
fn descriptor(data: &[u8]) -> io::Result<Desc> {
    let data = &data[..data.iter().position(|&b| b == 0).unwrap_or(data.len())];
    let mut desc = Desc::default();
    let mut hint = false;
    let mut parent_field = false;
    for line in String::from_utf8_lossy(data).lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_matches('"');
        if key.eq_ignore_ascii_case("parentFileNameHint") {
            hint = true
        } else if key.eq_ignore_ascii_case("parentCID") {
            ensure(!parent_field, "VMDK 父盘标识重复")?;
            parent_field = true;
            let id = u32::from_str_radix(val, 16).map_err(|_| bad("VMDK 父盘标识无效"))?;
            if id != u32::MAX {
                desc.parent = Some(id)
            }
        } else if key.eq_ignore_ascii_case("CID") {
            let id = u32::from_str_radix(val, 16).map_err(|_| bad("VMDK 标识无效"))?;
            ensure(desc.cid.replace(id).is_none(), "VMDK 标识重复")?;
        }
    }
    ensure(!hint || desc.parent.is_some(), "VMDK 父盘缺少可核对的 CID")?;
    Ok(desc)
}
pub(crate) fn open(mut src: Source, parent: Option<Disk>) -> io::Result<Disk> {
    let mut h = src.get(0, 512)?;
    if le64(&h, 56) == u64::MAX {
        ensure(src.len >= 1536, "VMDK 缺少结尾头部")?;
        let f = src.get(src.len - 1024, 512)?;
        ensure(
            f[..4] == *b"KDMV" && le64(&f, 12) == le64(&h, 12) && le64(&f, 20) == le64(&h, 20),
            "VMDK 尾部信息不匹配",
        )?;
        h = f;
    }
    ensure(
        matches!(le32(&h, 4), 1..=3) && h[72] == 0,
        "VMDK 版本未知或未干净关闭",
    )?;
    let flags = le32(&h, 8);
    let total = times(le64(&h, 12), 512)?;
    let grain = times(le64(&h, 20), 512)?;
    let per = u64::from(le32(&h, 44));
    ensure(
        (4096..=8 * MIB).contains(&grain)
            && grain.is_power_of_two()
            && (1..=65536).contains(&per)
            && per.is_power_of_two(),
        "VMDK 粒度或粒度表大小无效",
    )?;
    let desc = times(le64(&h, 28), 512)?;
    let length = times(le64(&h, 36), 512)?;
    let info = if desc > 0 && length > 0 {
        ensure(length <= MIB, "VMDK 内嵌描述符过大")?;
        descriptor(&src.get(desc, length)?)?
    } else {
        Desc::default()
    };
    let child = info.parent.is_some();
    if child && parent.is_none() {
        return Err(unsupported("差分 VMDK 需要显式选择父盘"));
    }
    if let Some(p) = &parent {
        ensure(
            child && p.identity == info.parent.map(crate::Identity::Vmdk) && p.len() == total,
            "VMDK 父盘 CID 或容量不符",
        )?;
    }
    let directory = times(le64(&h, 56), 512)?;
    ensure(directory >= 512, "VMDK 粒度目录偏移无效")?;
    range(directory, times(total.div_ceil(grain * per), 4)?, src.len)?;
    let first = times(le64(&h, 64), 512)?;
    let compression = le16(&h, 77);
    if !matches!(compression, 0 | 1) || (flags & 0x10000 != 0) != (compression == 1) {
        return Err(unsupported("不支持此 VMDK 压缩方式"));
    }
    let mode = if compression != 0 {
        "流式压缩"
    } else {
        "稀疏"
    };
    let mut image = Disk::mapped_parent(
        src,
        Format::Vmdk,
        total,
        512,
        format!("VMDK · {mode} · {} KiB/粒度", grain / KIB),
        parent,
        move |src, at| {
            let index = at / grain;
            let d = at % grain;
            let table = u64::from(src.le32(directory + 4 * (index / per))?) * 512;
            if table == 0 {
                return Ok(Span::absent(child, grain * per - at % (grain * per)));
            }
            range(table, per * 4, src.len)?;
            let entry = src.le32(table + 4 * (index % per))?;
            if entry == 0 {
                return Ok(Span::absent(child, grain - d));
            }
            if entry == 1 && flags & 4 != 0 {
                return Ok(Span::Zero(grain - d));
            }
            let base = u64::from(entry) * 512;
            ensure(base >= first, "VMDK 数据粒度覆盖系统区")?;
            if compression == 1 {
                let info = src.meta(base, 12)?;
                ensure(
                    le64(info, 0) == index * (grain / 512),
                    "VMDK 压缩粒度逻辑地址不匹配",
                )?;
                let packed = u64::from(le32(info, 8));
                let min_output = grain.min(total - grain * index);
                return Ok(Span::Compressed(
                    Packed {
                        at: base + 12,
                        packed,
                        capacity: grain,
                        zlib: true,
                        min_output,
                    },
                    d,
                ));
            }
            Ok(Span::Data(base + d, grain - d))
        },
    )?;
    image.identity = info.cid.map(crate::Identity::Vmdk);
    Ok(image)
}

pub(crate) fn write(job: &mut Job<'_>) -> io::Result<()> {
    if job.name.is_empty()
        || job.name.len() > 1024
        || job
            .name
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '"' | ':') || c.is_control())
    {
        return Err(arg("VMDK 描述符只允许本地文件名"));
    }
    let grain = 64 * KIB;
    let grains = job.len.div_ceil(grain);
    let count = grains.div_ceil(512);
    let dir_len = round(count * 4, 512)?;
    let copy_size = dir_len + count * 2048;
    let redundant = 21 * 512;
    let primary = redundant + copy_size;
    let first = round(primary + copy_size, grain)?;
    ensure(
        first + grains * grain <= 2 * TIB,
        "单文件 VMDK 超过 32 位扇区寻址空间",
    )?;
    job.out.set_len(first)?;
    let mut directory = vec![0u8; dir_len as usize];
    for at in [redundant, primary] {
        for i in 0..count {
            p32(
                &mut directory,
                4 * i as usize,
                ((at + dir_len + i * 2048) / 512) as u32,
            )
        }
        put_file(job.out, at, &directory)?;
    }
    let mut next = first;
    job.blocks(grain, |file, i, buf| {
        put_file(file, next, buf)?;
        let loc = ((next / 512) as u32).to_le_bytes();
        for at in [redundant, primary] {
            put_file(file, at + dir_len + i * 4, &loc)?
        }
        next += grain;
        Ok(())
    })?;
    let mut h = [0; 512];
    bytes(&mut h, 0, b"KDMV");
    p32(&mut h, 4, 1);
    p32(&mut h, 8, 3);
    p64(&mut h, 12, job.len / 512);
    p64(&mut h, 20, grain / 512);
    p64(&mut h, 28, 1); // embedded disk descriptor
    p64(&mut h, 36, 20);
    p32(&mut h, 44, 512);
    p64(&mut h, 48, redundant / 512);
    p64(&mut h, 56, primary / 512);
    p64(&mut h, 64, first / 512);
    bytes(&mut h, 73, b"\n \r\n");
    let sectors = job.len / 512;
    let cid = le32(&id(), 0).min(0xffff_fffe);
    let cylinders = (sectors / (16 * 63)).clamp(1, 65535);
    let name = job.name;
    let desc = format!(
        r#"# Disk DescriptorFile
version=1
encoding="UTF-8"
CID={cid:08x}
parentCID=ffffffff
createType="monolithicSparse"

# Extent description
RW {sectors} SPARSE "{name}"

# The Disk Data Base
#DDB
ddb.virtualHWVersion = "7"
ddb.geometry.cylinders = "{cylinders}"
ddb.geometry.heads = "16"
ddb.geometry.sectors = "63"
ddb.adapterType = "lsilogic"
"#
    );
    put_file(job.out, 512, desc.as_bytes())?;
    put_file(job.out, 0, &h)
}
