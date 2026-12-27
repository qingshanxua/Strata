//! QEMU QCOW2 v2/v3 addressing and v3 sparse writer, no external dependencies.
use crate::{
    mapped::{Packed, Source, Span},
    util::*,
    writer::Job,
    Disk, Format,
};
use std::io;
mod compressed;
pub(crate) fn write_compressed(job: &mut Job<'_>) -> io::Result<()> {
    compressed::write(job)
}

const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const OFFSET: u64 = 0x00ff_ffff_ffff_fe00;

// A backing filename supplies no identity. Where the format extension exists,
// at least reject a user-selected parent whose container format is different.
fn check_backing_format(bytes: &[u8], selected: Format) -> io::Result<()> {
    let mut cursor = 0;
    let mut seen = false;
    while cursor < bytes.len() {
        ensure(bytes.len() - cursor >= 8, "QCOW2 文件头扩展截断")?;
        let kind = be32(bytes, cursor);
        let n = be32(bytes, cursor + 4) as usize;
        if kind == 0 {
            break;
        }
        cursor += 8;
        ensure(n <= bytes.len() - cursor, "QCOW2 文件头扩展超出父盘记录")?;
        if kind == 0xe2792aca {
            ensure(!seen, "QCOW2 父盘格式声明重复")?;
            seen = true;
            let ok = match &bytes[cursor..cursor + n] {
                b"raw" => matches!(
                    selected,
                    Format::Raw | Format::Raid | Format::Lvm | Format::Ldm
                ),
                b"qcow2" => selected == Format::Qcow2,
                b"vmdk" => selected == Format::Vmdk,
                b"vpc" => matches!(selected, Format::VhdFixed | Format::VhdDynamic),
                b"vhdx" => selected == Format::Vhdx,
                b"vdi" => selected == Format::Vdi,
                b"parallels" => selected == Format::Parallels,
                _ => return Err(unsupported("QCOW2 声明的父盘格式尚未支持")),
            };
            ensure(ok, "所选父盘格式与 QCOW2 中的记录不匹配")?;
        }
        cursor += n.next_multiple_of(8);
    }
    Ok(())
}

pub(crate) fn open(mut src: Source, parent: Option<Disk>) -> io::Result<Disk> {
    let h = src.get(0, 104)?;
    let ver = be32(&h, 4);
    if !matches!(ver, 2 | 3) {
        return Err(unsupported("仅支持 QCOW2 第 2、3 版"));
    }
    let child = be64(&h, 8) != 0 || be32(&h, 16) != 0;
    if child && parent.is_none() {
        return Err(unsupported("QCOW2 依赖 backing file，需要显式选择父盘"));
    }
    ensure(child == parent.is_some(), "此 QCOW2 不需要父盘")?;
    if be32(&h, 32) != 0 {
        return Err(unsupported("加密 QCOW2 需要先由原虚拟机解锁并导出"));
    }
    let flags = if ver >= 3 { be64(&h, 72) } else { 0 };
    if flags & !16 != 0 {
        return Err(unsupported(
            "QCOW2 含未完成写入、外部数据、非默认压缩或未知必需特性",
        ));
    }
    let extended = flags & 16 != 0;
    let bits = be32(&h, 20);
    ensure(
        (9..=21).contains(&bits) && (!extended || bits >= 14),
        "QCOW2 簇位数无效",
    )?;
    let cluster = 1u64 << bits;
    let header_len = if ver == 3 {
        u64::from(be32(&h, 100))
    } else {
        72
    };
    ensure(
        header_len % 8 == 0 && header_len <= cluster && (ver == 2 || header_len >= 104),
        "QCOW2 文件头长度无效",
    )?;
    if let Some(p) = &parent {
        let name = be64(&h, 8);
        ensure(
            (1..=1023).contains(&be32(&h, 16)) && name >= header_len && p.sector_size() == 512,
            "QCOW2 父盘声明或逻辑扇区大小异常",
        )?;
        range(name, u64::from(be32(&h, 16)), cluster.min(src.len))?;
        check_backing_format(&src.get(header_len, name - header_len)?, p.format())?;
    }
    let size = be64(&h, 24);
    let count = u64::from(be32(&h, 36));
    let l1 = be64(&h, 40);
    let stride = if extended { 16 } else { 8 };
    let per = cluster / stride;
    ensure(
        count >= size.div_ceil(cluster * per) && l1 >= cluster && l1 % cluster == 0,
        "QCOW2 一级表无效",
    )?;
    range(l1, count * 8, src.len)?;
    let refs = be64(&h, 48);
    let bytes = u64::from(be32(&h, 56)) * cluster;
    ensure(
        refs >= cluster && refs % cluster == 0 && (cluster..=8 * MIB).contains(&bytes),
        "QCOW2 引用目录无效",
    )?;
    range(refs, bytes, src.len)?;
    let l1_end = round(l1 + count * 8, cluster)?;
    ensure(
        refs + bytes <= l1 || refs >= l1_end,
        "QCOW2 引用目录与一级表重叠",
    )?;
    let clear = move |at: u64, n: u64| {
        at >= cluster && (at + n <= l1 || at >= l1_end) && (at + n <= refs || at >= refs + bytes)
    };
    let mode = if extended { " · 扩展 L2" } else { "" };
    let note = if child {
        " · 父盘由用户指定，格式未记录父盘指纹"
    } else {
        ""
    };
    Disk::mapped_parent(
        src,
        Format::Qcow2,
        size,
        512,
        format!("QCOW2 v{ver} · {cluster} B/簇{mode}{note}"),
        parent,
        move |src, at| {
            let index = at / cluster;
            let rel = at % cluster;
            let top = src.be64(l1 + 8 * (index / per))?;
            ensure(top & !(COPIED | OFFSET) == 0, "QCOW2 一级表保留位异常")?;
            let l2 = top & OFFSET;
            if l2 == 0 {
                ensure(top == 0, "QCOW2 未分配的一级表项包含复制标记")?;
                return Ok(Span::absent(child, cluster * per - at % (cluster * per)));
            }
            ensure(
                l2 % cluster == 0 && clear(l2, cluster),
                "QCOW2 二级表未对齐或覆盖元数据",
            )?;
            range(l2, cluster, src.len)?;
            let entry = l2 + stride * (index % per);
            let second = src.be64(entry)?;
            if second & COMPRESSED != 0 {
                let shift = 62 - (bits - 8);
                let base = second & ((1u64 << shift) - 1);
                let sectors = ((second & (COMPRESSED - 1)) >> shift) + 1;
                ensure(base >= cluster && base < src.len, "QCOW2 压缩簇越界")?;
                if extended {
                    ensure(src.be64(entry + 8)? == 0, "QCOW2 压缩簇位图非零")?
                }
                let packed = (sectors * 512 - base % 512).min(src.len - base);
                ensure(
                    second & COPIED == 0
                        && base < 1u64 << 56
                        && clear(base, packed)
                        && (base + packed <= l2 || base >= l2 + cluster),
                    "QCOW2 压缩簇覆盖元数据或标记异常",
                )?;
                return Ok(Span::Compressed(
                    Packed {
                        at: base,
                        packed,
                        capacity: cluster,
                        zlib: false,
                        min_output: cluster,
                    },
                    rel,
                ));
            }
            let mask = if ver == 3 && !extended { 1 } else { 0 };
            ensure(
                second & !(COPIED | OFFSET | mask) == 0,
                "QCOW2 二级表保留位异常",
            )?;
            let host = second & OFFSET;
            ensure(
                (host != 0 || second & COPIED == 0)
                    && (host == 0 || (host % cluster == 0 && clear(host, cluster) && host != l2)),
                "QCOW2 数据簇标记或偏移无效，或覆盖元数据",
            )?;
            let mut extent = cluster - rel;
            if extended {
                let unit = cluster / 32;
                let maps = src.be64(entry + 8)?;
                let live = maps as u32;
                let zero = (maps >> 32) as u32;
                ensure(
                    live & zero == 0 && (host != 0 || live == 0),
                    "QCOW2 子簇位图异常",
                )?;
                let i = rel / unit;
                let state = |j: u64| (live & (1 << j) != 0, zero & (1 << j) != 0);
                let status = state(i);
                let mut end = i + 1;
                while end < 32 && state(end) == status {
                    end += 1
                }
                extent = end * unit - rel;
                if !status.0 {
                    return Ok(Span::absent(child && !status.1, extent));
                }
            } else if second & 1 != 0 {
                return Ok(Span::Zero(extent));
            } else if host == 0 {
                return Ok(Span::absent(child, extent));
            }
            ensure(host >= cluster && host % cluster == 0, "QCOW2 数据簇未对齐")?;
            Ok(Span::Data(host + rel, extent))
        },
    )
}

pub(crate) fn write(job: &mut Job<'_>) -> io::Result<()> {
    ensure(job.len <= 64 * TIB, "QCOW2 输出上限为 64 TiB")?;
    let bits = if job.len <= 2 * TIB { 16 } else { 18 };
    let cluster = 1u64 << bits;
    let l2_slots = cluster / 8;
    let guests = job.len.div_ceil(cluster);
    let groups = guests.div_ceil(l2_slots);
    let root_blocks = (groups * 8).div_ceil(cluster);
    let per_ref = cluster / 2;
    // Reserve a reference directory for the worst case. Actual reference
    // blocks follow the payload and describe all allocated clusters, including
    // the reference blocks themselves. L2 tables are emitted only as needed.
    let max_clusters = guests + groups + root_blocks + 1;
    let directory =
        (max_clusters + max_clusters.div_ceil(per_ref - 1) + 2).div_ceil(per_ref * l2_slots);
    let l1 = (1 + directory) * cluster;
    let mut next = l1 + root_blocks * cluster;
    job.out.set_len(next)?;
    let mut last_group = None;
    let mut l2 = 0u64;
    job.blocks(cluster, |f, index, data| {
        let group = index / l2_slots;
        if last_group != Some(group) {
            l2 = next;
            next += cluster;
            put_file(f, l1 + group * 8, &(COPIED | l2).to_be_bytes())?;
            last_group = Some(group);
        }
        put_file(f, next, data)?;
        put_file(
            f,
            l2 + (index % l2_slots) * 8,
            &(COPIED | next).to_be_bytes(),
        )?;
        next += cluster;
        Ok(())
    })?;
    // ceil((C + R) / per_ref) == R for R = ceil(C / (per_ref - 1)).
    let counts = (next / cluster).div_ceil(per_ref - 1);
    ensure(counts <= directory * l2_slots, "QCOW2 引用表空间不足")?;
    let mut refs = vec![0; cluster as usize];
    for pair in refs.chunks_exact_mut(2) {
        pair[1] = 1
    }
    let total = next / cluster + counts;
    for i in 0..counts {
        let used = per_ref.min(total - i * per_ref);
        refs[used as usize * 2..].fill(0);
        let start = next + i * cluster;
        put_file(job.out, start, &refs)?;
        put_file(job.out, cluster + i * 8, &start.to_be_bytes())?;
    }
    write_header(job, bits, groups, l1, directory)
}

fn write_header(
    job: &mut Job<'_>,
    bits: u32,
    groups: u64,
    l1: u64,
    directory: u64,
) -> io::Result<()> {
    let cluster = 1u64 << bits;
    let mut h = [0u8; 104];
    bytes(&mut h, 0, b"QFI\xfb");
    b32(&mut h, 4, 3);
    b32(&mut h, 20, bits);
    b64(&mut h, 24, job.len);
    b32(&mut h, 36, groups as u32);
    b64(&mut h, 40, l1);
    b64(&mut h, 48, cluster);
    b32(&mut h, 56, directory as u32);
    b32(&mut h, 96, 4); // 16-bit reference counts
    b32(&mut h, 100, 104);
    put_file(job.out, 0, &h)
}
