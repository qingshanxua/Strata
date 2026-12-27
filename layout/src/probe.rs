//! File-system probes based on on-disk structures. Results are candidates, not ownership proofs.
use crate::{Disk, MAX_PARTITIONS, Partition, types::mbr_kind, util::*};
use std::collections::BTreeMap;
use std::io::{Read, Result, Seek};

const SUPER: usize = 65_536;
const WINDOW: u64 = 2 * 1024 * 1024;

fn be16(b: &[u8], off: usize) -> u16 {
    u16::from_be_bytes(b[off..off + 2].try_into().unwrap())
}
fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
}
fn be64(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(b[off..off + 8].try_into().unwrap())
}

pub(crate) fn is_vbr(b: &[u8]) -> bool {
    if b.len() < 512 {
        return false;
    }
    if &b[3..11] == b"ReFS\0\0\0\0" && (&b[16..20] == b"FSRS" || u16le(b, 510) == 0xaa55) {
        return true;
    }
    if u16le(b, 510) != 0xaa55 {
        return false;
    }
    if matches!(&b[3..11], b"NTFS    " | b"EXFAT   " | b"-FVE-FS-") {
        return true;
    }
    matches!(b[0], 0xe9 | 0xeb) && fat(b).is_some()
}

pub(crate) fn fat(b: &[u8]) -> Option<(&'static str, u64, u32)> {
    if b.len() < 512 || u16le(b, 510) != 0xaa55 || !matches!(b[0], 0xe9 | 0xeb) {
        return None;
    }
    let bps = u64::from(u16le(b, 11));
    let spc = u64::from(b[13]);
    let res = u64::from(u16le(b, 14));
    let nf = u64::from(b[16]);
    let entries = u64::from(u16le(b, 17));
    if !matches!(bps, 512 | 1024 | 2048 | 4096)
        || !spc.is_power_of_two()
        || res == 0
        || !matches!(nf, 1 | 2)
        || b[21] < 0xf0
    {
        return None;
    }
    let len = match u16le(b, 19) {
        0 => u64::from(u32le(b, 32)),
        x => u64::from(x),
    };
    let fat_sectors = match u16le(b, 22) {
        0 => u64::from(u32le(b, 36)),
        x => u64::from(x),
    };
    let data = len.checked_sub(res + nf * fat_sectors + (entries * 32).div_ceil(bps))?;
    let clusters = data / spc;
    let (name, bits) = match clusters {
        1..=4084 => ("FAT12", 12),
        4085..=65524 => ("FAT16", 16),
        65525..=0x0ffffff5 => ("FAT32", 32),
        _ => return None,
    };
    if (clusters + 2) * bits > fat_sectors * bps * 8 {
        return None;
    }
    if bits == 32 {
        if u16le(b, 22) != 0
            || entries != 0
            || !(2..=clusters + 1).contains(&u64::from(u32le(b, 44)))
        {
            return None;
        }
    } else if u16le(b, 22) == 0 || entries == 0 {
        return None;
    }
    Some((name, len * bps, (bps * spc) as u32))
}

fn info(fs: &str, bytes: u64, cluster: u32, label: String) -> Partition {
    Partition {
        kind: mbr_kind(fs).to_owned(),
        fs: fs.to_owned(),
        label,
        fs_bytes: (bytes > 0).then_some(bytes),
        cluster_size: (cluster > 0).then_some(cluster),
        ..Default::default()
    }
}
fn refs_vbr(b: &[u8]) -> Option<Partition> {
    if b.len() < 512 || &b[3..11] != b"ReFS\0\0\0\0" {
        return None;
    }
    let has_fsrs = &b[16..20] == b"FSRS";
    let has_sig = u16le(b, 510) == 0xaa55;
    if !has_fsrs && !has_sig {
        return None;
    }
    if has_fsrs {
        let sectors = u64le(b, 24);
        let bps = u32le(b, 32);
        let spc = u32le(b, 36);
        let major = b[40];
        if matches!(bps, 512 | 1024 | 2048 | 4096)
            && spc.is_power_of_two()
            && spc <= 128
            && sectors >= 64
            && (1..=4).contains(&major)
        {
            let cluster = bps.checked_mul(spc)?;
            let bytes = sectors.checked_mul(u64::from(bps))?;
            if cluster <= 65536 {
                return Some(info("ReFS", bytes, cluster, String::new()));
            }
        }
    }
    has_sig.then(|| info("ReFS", 0, 0, String::new()))
}

fn ext_superblock(sb: &[u8], allow_backup: bool) -> Option<(Partition, u64)> {
    if sb.len() < 1024 || u16le(sb, 56) != 0xef53 {
        return None;
    }
    let bg = u16le(sb, 90);
    if !allow_backup && bg != 0 {
        return None;
    }
    let inodes = u32le(sb, 0);
    let log_bs = u32le(sb, 24);
    let bpg = u32le(sb, 32);
    let ipg = u32le(sb, 40);
    let first_data = u32le(sb, 20);
    if inodes == 0 || log_bs > 6 || bpg == 0 || ipg == 0 {
        return None;
    }
    let bs = 1024u32 << log_bs;
    if (bs == 1024 && first_data != 1) || (bs > 1024 && first_data != 0) {
        return None;
    }
    let compat = u32le(sb, 92);
    let incompat = u32le(sb, 96);
    let ro_compat = u32le(sb, 100);
    let mut blocks = u64::from(u32le(sb, 4));
    if incompat & 0x80 != 0 {
        blocks |= u64::from(u32le(sb, 336)) << 32;
    }
    if blocks < 16 {
        return None;
    }
    if ro_compat & 0x0400 != 0 {
        let expected = ferrosys::ext::ondisk::superblock_checksum(&sb[..1024]);
        if u32le(sb, 1020) != expected {
            return None;
        }
    }
    let fs = if incompat & (0x40 | 0x80 | 0x200) != 0 || ro_compat & 0x400 != 0 {
        "ext4"
    } else if compat & 4 != 0 {
        "ext3"
    } else {
        "ext2"
    };
    let offset_bytes = if bg == 0 {
        0
    } else {
        let block_num = u64::from(first_data).checked_add(u64::from(bg) * u64::from(bpg))?;
        block_num.checked_mul(u64::from(bs))?
    };
    let part = info(
        fs,
        blocks.checked_mul(u64::from(bs))?,
        bs,
        label8(&sb[120..136]),
    );
    Some((part, offset_bytes))
}

fn hfs_header(sb: &[u8]) -> Option<Partition> {
    if sb.len() < 1024 {
        return None;
    }
    let ver = be16(sb, 2);
    let fs = match (&sb[..2], ver) {
        (b"H+", 4) => "HFS+",
        (b"HX", 5) => "HFSX",
        _ => return None,
    };
    let bs = be32(sb, 40);
    let total_blocks = be32(sb, 44);
    if !bs.is_power_of_two() || !(512..=65536).contains(&bs) || total_blocks < 8 {
        return None;
    }
    Some(info(
        fs,
        u64::from(bs).checked_mul(u64::from(total_blocks))?,
        bs,
        String::new(),
    ))
}

fn primary(b: &[u8]) -> Option<Partition> {
    if b.len() < 512 {
        return None;
    }
    if let Some(p) = refs_vbr(b) {
        return Some(p);
    }
    if u16le(b, 510) == 0xaa55 {
        match &b[3..11] {
            b"NTFS    " => {
                let bps = u64::from(u16le(b, 11));
                let spc = match b[13] {
                    x if x.is_power_of_two() => u64::from(x),
                    244..=255 => 1u64 << (256 - u32::from(b[13])),
                    _ => return None,
                };
                let sectors = u64le(b, 40);
                if !matches!(bps, 512 | 1024 | 2048 | 4096)
                    || sectors < 16
                    || u64le(b, 48) >= sectors / spc
                    || u64le(b, 56) >= sectors / spc
                    || b[64] == 0
                {
                    return None;
                }
                let bytes = sectors.checked_add(1)?.checked_mul(bps)?;
                return Some(info("NTFS", bytes, (bps * spc) as u32, String::new()));
            }
            b"EXFAT   " => {
                if !(9..=12).contains(&b[108]) || b[109] > 25 - b[108] || !matches!(b[110], 1 | 2) {
                    return None;
                }
                let len = u64le(b, 72);
                let fat = u64::from(u32le(b, 80));
                let span = u64::from(u32le(b, 84));
                let heap = u64::from(u32le(b, 88));
                let count = u64::from(u32le(b, 92));
                let root = u64::from(u32le(b, 96));
                let spc = 1u64 << b[109];
                let bps = 1u64 << b[108];
                if fat < 24
                    || span * bps < (count + 2) * 4
                    || fat + span * u64::from(b[110]) > heap
                    || heap + count * spc > len
                    || !(2..=count + 1).contains(&root)
                {
                    return None;
                }
                return Some(info(
                    "exFAT",
                    len.checked_mul(bps)?,
                    (spc * bps) as u32,
                    String::new(),
                ));
            }
            b"-FVE-FS-" => return Some(info("BitLocker", 0, 0, String::new())),
            _ => {}
        }
        if let Some((fs, len, cluster)) = fat(b) {
            let off = if fs == "FAT32" { 71 } else { 43 };
            let mut label = label8(&b[off..off + 11]);
            if label == "NO NAME" || b[off - 5] != 0x29 {
                label.clear()
            }
            return Some(info(fs, len, cluster, label));
        }
    }
    if b.starts_with(b"XFSB") {
        let bs = be32(b, 4);
        let blocks = be64(b, 8);
        if bs.is_power_of_two() && (512..=65536).contains(&bs) && blocks > 10 {
            return Some(info(
                "XFS",
                blocks.checked_mul(bs as u64)?,
                bs,
                label8(&b[108..120]),
            ));
        }
    }
    if &b[32..36] == b"NXSB" {
        let bs = u32le(b, 36);
        let count = u64le(b, 40);
        if bs.is_power_of_two() && (4096..=65536).contains(&bs) && count > 8 {
            let mut p = info("APFS", count.checked_mul(bs as u64)?, bs, String::new());
            p.kind = crate::APFS.to_owned();
            return Some(p);
        }
    }
    if b.starts_with(b"LUKS\xba\xbe") {
        return Some(info("LUKS", 0, 0, String::new()));
    }
    if b.len() >= 2048 {
        let sb = &b[1024..2048];
        if let Some((part, _)) = ext_superblock(sb, false) {
            return Some(part);
        }
        if let Some(part) = hfs_header(sb) {
            return Some(part);
        }
        if u32le(sb, 0) == 0xf2f52010 && matches!(u32le(sb, 16), 12..=16) {
            let bs = 1u32 << u32le(sb, 16);
            return Some(info(
                "F2FS",
                u64le(sb, 36).checked_mul(u64::from(bs))?,
                bs,
                utf16(&sb[124..1024]),
            ));
        }
        if b[512..2048]
            .as_chunks::<512>()
            .0
            .iter()
            .any(|h| h.starts_with(b"LABELONE") && &h[24..32] == b"LVM2 001")
        {
            return Some(info("LVM2", 0, 0, String::new()));
        }
    }
    None
}

fn btrfs_at(sb: &[u8], expected_bytenr: u64) -> Option<Partition> {
    if sb.len() < 1024 || &sb[64..72] != b"_BHRfS_M" || u64le(sb, 48) != expected_bytenr {
        return None;
    }
    let bs = u32le(sb, 144);
    if !(4096..=65536).contains(&bs) || !bs.is_power_of_two() {
        return None;
    }
    let bytes = if u64le(sb, 136) == 1 {
        u64le(sb, 112)
    } else {
        0
    };
    Some(info("Btrfs", bytes, bs, label8(&sb[299..555])))
}

fn btrfs(sb: &[u8]) -> Option<Partition> {
    btrfs_at(sb, SUPER as u64)
}

fn ntfs_label(
    r: &mut (impl Read + Seek),
    ss: u32,
    b: &[u8],
    len: u64,
    cluster: u32,
) -> Option<String> {
    let size = match b[64] as i8 {
        -16..=-9 => 1u64 << (-(b[64] as i8) as u8),
        1..=127 => u64::from(b[64]) * u64::from(cluster),
        _ => return None,
    };
    if !(512..=65536).contains(&size) {
        return None;
    }
    let s = u64::from(ss);
    let off = u64le(b, 48)
        .checked_mul(u64::from(cluster))?
        .checked_add(3 * size)?;
    let start = off / s * s;
    let within = (off - start) as usize;
    let span = align(size + within as u64, s);
    if start.checked_add(span)? > len {
        return None;
    }
    let mut data = get(r, start, span as usize).ok()?;
    let rec = &mut data[within..within + size as usize];
    if !rec.starts_with(b"FILE") {
        return None;
    }
    let table = u16le(rec, 4) as usize;
    let entries = u16le(rec, 6) as usize;
    if entries > 1 && table + entries * 2 <= rec.len() && rec.len() % (entries - 1) == 0 {
        let step = rec.len() / (entries - 1);
        if step < 512 {
            return None;
        }
        for i in 1..entries {
            if u16le(rec, i * step - 2) != u16le(rec, table) {
                return None;
            }
            let value = u16le(rec, table + 2 * i);
            w16(rec, i * step - 2, value)
        }
    }
    let mut off = u16le(rec, 20) as usize;
    while off + 24 <= rec.len() {
        let typ = u32le(rec, off);
        let len = u32le(rec, off + 4) as usize;
        if typ == u32::MAX || len < 24 || off + len > rec.len() {
            break;
        }
        if typ == 0x60 && rec[off + 8] == 0 {
            let begin = u16le(rec, off + 20) as usize;
            let n = u32le(rec, off + 16) as usize;
            if begin + n <= len {
                return Some(utf16(&rec[off + begin..off + begin + n]));
            }
            break;
        }
        off += len;
    }
    None
}

fn root_label(r: &mut (impl Read + Seek), ss: u32, b: &[u8], len: u64, fs: &str) -> Option<String> {
    let s = u64::from(ss);
    let (offset, span) = if fs == "exFAT" {
        let heap = u64::from(u32le(b, 88));
        let cluster = u64::from(u32le(b, 96));
        let spc = 1u64 << b[109];
        (
            (heap + (cluster - 2) * spc) * (1u64 << b[108]),
            spc * (1u64 << b[108]),
        )
    } else {
        let bps = u64::from(u16le(b, 11));
        let mut lba = u64::from(u16le(b, 14));
        if fs == "FAT32" {
            lba += u64::from(b[16]) * u64::from(u32le(b, 36))
                + (u64::from(u32le(b, 44)) - 2) * u64::from(b[13]);
            (lba * bps, bps * u64::from(b[13]))
        } else {
            lba += u64::from(b[16]) * u64::from(u16le(b, 22));
            (lba * bps, u64::from(u16le(b, 17)) * 32)
        }
    };
    let span = span.min(65536);
    if !offset.is_multiple_of(s) || offset.checked_add(align(span, s))? > len {
        return None;
    }
    let data = get(r, offset, align(span, s) as usize).ok()?;
    for e in data[..span as usize].as_chunks::<32>().0 {
        if e[0] == 0 {
            break;
        }
        if fs == "exFAT" {
            if e[0] == 0x83 && e[1] <= 11 {
                return Some(utf16(&e[2..2 + e[1] as usize * 2]));
            }
        } else if e[0] != 0xe5 && e[11] & 0x3f == 8 {
            return Some(label8(&e[..11]));
        }
    }
    None
}

fn hfs_label(r: &mut (impl Read + Seek), b: &[u8], len: u64) -> Option<String> {
    if b.len() < 1536 {
        return None;
    }
    let vh = &b[1024..1536];
    let bs = u64::from(be32(vh, 40));
    let cat_size = be64(vh, 272);
    let cat_start = u64::from(be32(vh, 288));
    let cat_blocks = u64::from(be32(vh, 292));
    if !bs.is_power_of_two() || cat_size < 4096 || cat_blocks == 0 {
        return None;
    }
    let cat_off = cat_start.checked_mul(bs)?;
    let cat_span = cat_blocks.checked_mul(bs)?;
    if cat_off.checked_add(cat_span)? > len || cat_span < 512 {
        return None;
    }
    let hdr = get(r, cat_off, 512.min(cat_span as usize)).ok()?;
    if hdr.len() < 56 || hdr[8] != 1 {
        return None;
    }
    let first_leaf = u64::from(be32(&hdr, 24));
    let node_size = u64::from(be16(&hdr, 32));
    if first_leaf == 0
        || !node_size.is_power_of_two()
        || !(512..=32768).contains(&node_size)
    {
        return None;
    }
    let leaf_off = cat_off.checked_add(first_leaf.checked_mul(node_size)?)?;
    if leaf_off.checked_add(node_size)? > cat_off.checked_add(cat_span)? {
        return None;
    }
    let leaf = get(r, leaf_off, node_size as usize).ok()?;
    if leaf[8] != 0xFF {
        return None;
    }
    let count = usize::from(be16(&leaf, 10)).min(256);
    let ns = node_size as usize;
    for i in 0..count {
        let off_pos = ns.checked_sub(2 * (i + 1))?;
        let rec_off = usize::from(be16(&leaf, off_pos));
        if rec_off < 14 || rec_off + 8 > ns {
            continue;
        }
        let key_len = usize::from(be16(&leaf, rec_off));
        let parent_id = be32(&leaf, rec_off + 2);
        let name_units = usize::from(be16(&leaf, rec_off + 6));
        if parent_id != 1 || key_len < 6 + name_units * 2 {
            continue;
        }
        let val_off = rec_off + 2 + key_len;
        if val_off + 12 > ns {
            continue;
        }
        if be16(&leaf, val_off) == 1 && be32(&leaf, val_off + 8) == 2 {
            let name_bytes = &leaf[rec_off + 8..rec_off + 8 + name_units * 2];
            let units: Vec<u16> = name_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            return Some(String::from_utf16_lossy(&units));
        }
    }
    None
}

fn inspect(r: &mut (impl Read + Seek), bytes: u64, ss: u32) -> Result<Option<Partition>> {
    if bytes < u64::from(ss) {
        return Ok(None);
    }
    let n = bytes.min(2048.max(ss) as u64) as usize;
    let b = get(r, 0, n)?;
    let mut parsed = primary(&b);
    if parsed.is_none() && bytes >= SUPER as u64 + 4096 {
        parsed = btrfs(&get(r, SUPER as u64, 4096)?)
    }
    let Some(mut p) = parsed else { return Ok(None) };
    let len = p.fs_bytes.unwrap_or(bytes).min(bytes);
    let label = match p.fs.as_str() {
        "NTFS" => ntfs_label(r, ss, &b, len, p.cluster_size.unwrap_or(0)),
        "FAT12" | "FAT16" | "FAT32" | "exFAT" => root_label(r, ss, &b, len, &p.fs),
        "HFS+" | "HFSX" => hfs_label(r, &b, len),
        _ => None,
    };
    if let Some(name) = label {
        p.label = name
    }
    p.sectors = len.div_ceil(u64::from(ss));
    Ok(Some(p))
}

/// Probe an independent volume starting at the specified LBA.
pub fn probe_volume(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
    start: u64,
) -> Result<Option<Partition>> {
    let n = geometry(size, sector_size)?;
    ensure(start < n, "文件系统起点超出镜像")?;
    let s = u64::from(sector_size);
    let len = (n - start) * s;
    let mut region = Region::new(r, start * s, len);
    let mut p = inspect(&mut region, len, sector_size)?;
    if let Some(vol) = &mut p {
        vol.start = start
    }
    Ok(p)
}
pub(crate) fn populate(d: &mut Disk, r: &mut (impl Read + Seek)) {
    let ss = d.sector_size;
    let s = u64::from(ss);
    let n = d.sectors();
    for p in &mut d.partitions {
        if p.start >= n || p.sectors == 0 {
            continue;
        }
        let bytes = p.sectors.min(n - p.start) * s;
        let mut window = Region::new(r, p.start * s, bytes);
        match inspect(&mut window, bytes, ss) {
            Ok(Some(v)) => {
                p.fs = v.fs;
                p.label = v.label;
                p.fs_bytes = v.fs_bytes;
                p.cluster_size = v.cluster_size
            }
            Ok(None) => {}
            Err(e) => d
                .issues
                .push(format!("分区 {} 的卷标识读取失败，{e}", p.number)),
        }
    }
}

fn origin(lba: u64, b: &[u8], p: &Partition, ss: u32) -> u64 {
    // Validate a redundant boot sector against its advertised original offset. Never
    // invent a start before the beginning of the disk.
    let (offset, distance) = match p.fs.as_str() {
        "exFAT" if 1u32 << b[108] == ss => (u64le(b, 64), 12),
        "FAT32" if u32::from(u16le(b, 11)) == ss => {
            (u64::from(u32le(b, 28)), u64::from(u16le(b, 50)))
        }
        "NTFS" if u32::from(u16le(b, 11)) == ss => (u64::from(u32le(b, 28)), u64le(b, 40)),
        _ => return lba,
    };
    if distance != 0 && offset.checked_add(distance) == Some(lba) {
        offset
    } else {
        lba
    }
}

/// Search volume structures, including deleted partitions. Sector count 0 extends to EOF.
/// `step=1` examines each logical sector. Faster strides are relative to `start`.
/// Candidates can overlap. Add only reviewed candidates through `Disk::recover`.
pub fn scan(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
    start: u64,
    sectors: u64,
    step: u64,
    mut cb: impl FnMut(u64, u64) -> bool,
) -> Result<Vec<Partition>> {
    let n = geometry(size, sector_size)?;
    ensure(start < n && step > 0, "搜索范围或扫描步长无效")?;
    let s = u64::from(sector_size);
    let count = if sectors == 0 { n - start } else { sectors };
    ensure(count <= n - start, "搜索范围超出镜像")?;
    let end = start + count;
    let mut found = BTreeMap::new();
    let mut pos = start;
    let span = if step > 128 { step } else { WINDOW / s };
    let overlap = (SUPER as u64 + 4096) / s;
    let mut ticks = 0u32;
    while pos < end {
        if step <= 128 || ticks.is_multiple_of(16) {
            progress(&mut cb, pos - start, count)?
        }
        ticks = ticks.wrapping_add(1);
        let stop = pos.saturating_add(span).min(end);
        let read_sectors = if step > 128 {
            overlap.min(n - pos)
        } else {
            (stop - pos + overlap).min(n - pos)
        };
        let data = get(r, pos * s, (read_sectors * s) as usize)?;
        let mut lba = pos;
        while lba < stop {
            let b = &data[((lba - pos) * s) as usize..];
            let mut hit: Option<(Partition, u64)> = primary(b)
                .or_else(|| b.get(SUPER..).and_then(btrfs))
                .map(|p| {
                    let base = origin(lba, b, &p, sector_size);
                    (p, base)
                });
            // 备份结构反推起点：ext 备份超级块、Btrfs 64 MiB 备份超级块、HFS+ 卷尾备用卷头。
            if hit.is_none()
                && let Some((p, back_bytes)) = ext_superblock(b, true)
                && back_bytes > 0
                && back_bytes.is_multiple_of(s)
                && let Some(base) = lba.checked_sub(back_bytes / s)
            {
                hit = Some((p, base));
            }
            if hit.is_none()
                && let Some(p) = btrfs_at(b, 0x400_0000)
                && let Some(base) = lba.checked_sub(0x400_0000 / s)
            {
                hit = Some((p, base));
            }
            if hit.is_none()
                && let Some(p) = hfs_header(b)
                && let Some(bytes) = p.fs_bytes
                && bytes > 1024
                && (bytes - 1024).is_multiple_of(s)
                && let Some(base) = lba.checked_sub((bytes - 1024) / s)
            {
                hit = Some((p, base));
            }
            if let Some((mut p, base)) = hit
                && let Some(bytes) = p.fs_bytes
            {
                let len = bytes.div_ceil(s);
                if base >= start && base < end && len > 0 && len <= n - base {
                    let key = (base, len);
                    if let std::collections::btree_map::Entry::Vacant(e) = found.entry(key) {
                        if let Ok(Some(v)) = probe_volume(r, size, sector_size, base)
                            && v.fs == p.fs
                        {
                            p.label = v.label
                        }
                        p.start = base;
                        p.sectors = len;
                        e.insert(p);
                        ensure(
                            found.len() <= MAX_PARTITIONS as usize,
                            "候选分区超过上限，请缩小搜索区域",
                        )?;
                    }
                }
            }
            lba = lba.saturating_add(step);
        }
        pos = lba;
    }
    progress(&mut cb, count, count)?;
    let mut out: Vec<_> = found.into_values().collect();
    for (i, p) in out.iter_mut().enumerate() {
        p.number = i as u32 + 1
    }
    Ok(out)
}

/// 候选恢复分区的可信度等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// 候选分区的结构化证据、评分与冲突关系。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateInfo {
    pub partition: Partition,
    pub confidence: Confidence,
    pub score: u32,
    pub evidence: Vec<String>,
    pub overlaps_with: Vec<u32>,
    pub matches_existing: bool,
    pub recommended: bool,
}

/// 互相存在扇区重叠的候选分区冲突组。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictGroup {
    pub members: Vec<u32>,
    pub reason: String,
}

/// 丢失分区扫描后的冲突分析与无重叠智能推荐结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanAnalysis {
    pub candidates: Vec<CandidateInfo>,
    pub conflicts: Vec<ConflictGroup>,
    pub recommended_numbers: Vec<u32>,
}

fn overlaps(a: &Partition, b: &Partition) -> bool {
    a.sectors > 0 && b.sectors > 0 && a.start <= b.end() && b.start <= a.end()
}

/// 对扫描得到的候选分区执行多维证据评估、重叠冲突分组与最优无重叠子集推荐（加权区间调度 DP）。
pub fn analyze_candidates(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
    candidates: &[Partition],
    existing: Option<&Disk>,
) -> ScanAnalysis {
    let mib_sectors = (1u64 << 20) / u64::from(sector_size.max(512));
    let mut infos: Vec<CandidateInfo> = Vec::with_capacity(candidates.len());

    for (idx, p) in candidates.iter().enumerate() {
        let number = if p.number == 0 {
            idx as u32 + 1
        } else {
            p.number
        };
        let mut part = p.clone();
        part.number = number;
        let mut score = 20u32;
        let mut evidence = Vec::new();

        // 1. 验证卷首主引导/超级块是否存在且类型一致
        if let Ok(Some(fresh)) = probe_volume(r, size, sector_size, part.start)
            && fresh.fs == part.fs
        {
            score += 30;
            evidence.push("卷首主引导区或超级块校验有效".into());
            if !fresh.label.is_empty() {
                score += 10;
                evidence.push(format!("识别到有效卷标「{}」", fresh.label));
                if part.label.is_empty() {
                    part.label = fresh.label;
                }
            }
        } else {
            evidence.push("仅由备份引导区或备份超级块反推定位".into());
        }

        // 2. 对支持主备引导区的文件系统核查双副本一致性
        if matches!(part.fs.as_str(), "NTFS" | "FAT32" | "exFAT")
            && let Ok(cat) =
                crate::boot::catalogue_boot(r, size, sector_size, part.start, part.sectors)
            && cat.fs == part.fs
        {
            if cat.used_lba == part.start && cat.warnings.is_empty() {
                score += 25;
                evidence.push("主备引导区均有效且一致".into());
            } else if cat.used_lba != part.start {
                score += 12;
                evidence.push(format!("备用引导区 LBA {} 校验有效", cat.used_lba));
            }
        }

        // 3. 几何对齐加分
        if mib_sectors > 0 && part.start.is_multiple_of(mib_sectors) {
            score += 10;
            evidence.push("起始扇区满足 1 MiB 标准对齐".into());
        } else if part.aligned_4k(sector_size) {
            score += 5;
            evidence.push("起始扇区满足 4 KiB 对齐".into());
        }

        // 4. 与现有分区表比对
        let matches_existing = existing.is_some_and(|d| {
            d.partitions
                .iter()
                .any(|ep| ep.start == part.start && ep.sectors == part.sectors)
        });
        if matches_existing {
            score += 15;
            evidence.push("与当前分区表条目位置和大小一致".into());
        }

        let confidence = if score >= 75 {
            Confidence::High
        } else if score >= 45 {
            Confidence::Medium
        } else {
            Confidence::Low
        };

        infos.push(CandidateInfo {
            partition: part,
            confidence,
            score,
            evidence,
            overlaps_with: Vec::new(),
            matches_existing,
            recommended: false,
        });
    }

    // 计算两两重叠关系
    let len = infos.len();
    for i in 0..len {
        for j in (i + 1)..len {
            if overlaps(&infos[i].partition, &infos[j].partition) {
                let ni = infos[i].partition.number;
                let nj = infos[j].partition.number;
                infos[i].overlaps_with.push(nj);
                infos[j].overlaps_with.push(ni);
            }
        }
    }

    // 连通分量构造重叠冲突组
    let mut visited = vec![false; len];
    let mut conflicts = Vec::new();
    for i in 0..len {
        if visited[i] || infos[i].overlaps_with.is_empty() {
            continue;
        }
        let mut stack = vec![i];
        let mut group = Vec::new();
        visited[i] = true;
        while let Some(u) = stack.pop() {
            group.push(infos[u].partition.number);
            for (v, item) in infos.iter().enumerate() {
                if !visited[v] && infos[u].overlaps_with.contains(&item.partition.number) {
                    visited[v] = true;
                    stack.push(v);
                }
            }
        }
        group.sort_unstable();
        conflicts.push(ConflictGroup {
            reason: format!("候选分区 {:?} 的扇区范围存在重叠，不能同时恢复", group),
            members: group,
        });
    }

    // 加权区间调度 DP：按结束 LBA 升序排列，选出总评分最高的无重叠推荐方案
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_by_key(|&i| (infos[i].partition.end(), infos[i].partition.start));
    let mut dp = vec![0u64; len + 1];
    let mut prev = vec![0usize; len];
    let mut take = vec![false; len];
    for k in 0..len {
        let cur = &infos[order[k]];
        // 二分查找最后一个 end < cur.start 的区间
        let mut lo = 0usize;
        let mut hi = k;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if infos[order[mid]].partition.end() < cur.partition.start {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        prev[k] = lo;
        // 权重兼顾证据评分与轻微偏好更大合理卷（防止高分碎片压过完整卷）
        let weight = u64::from(cur.score) * 1024 + (cur.partition.sectors.min(1 << 30) >> 20);
        let with_k = dp[lo] + weight;
        if with_k > dp[k] {
            dp[k + 1] = with_k;
            take[k] = true;
        } else {
            dp[k + 1] = dp[k];
        }
    }
    let mut recommended_numbers = Vec::new();
    let mut k = len;
    while k > 0 {
        if take[k - 1] {
            let idx = order[k - 1];
            infos[idx].recommended = true;
            recommended_numbers.push(infos[idx].partition.number);
            k = prev[k - 1];
        } else {
            k -= 1;
        }
    }
    recommended_numbers.sort_unstable();

    ScanAnalysis {
        candidates: infos,
        conflicts,
        recommended_numbers,
    }
}

/// 扫描丢失分区并直接返回冲突检测与智能推荐方案。
pub fn scan_analyzed(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
    start: u64,
    sectors: u64,
    step: u64,
    existing: Option<&Disk>,
    cb: impl FnMut(u64, u64) -> bool,
) -> Result<ScanAnalysis> {
    let found = scan(r, size, sector_size, start, sectors, step, cb)?;
    Ok(analyze_candidates(r, size, sector_size, &found, existing))
}
