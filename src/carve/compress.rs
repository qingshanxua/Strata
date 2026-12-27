//! Compressed stream, archive and disk/image structural carvers.
use super::*;

fn u64le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

fn make_hit(
    start: u64,
    len: u64,
    ext: &str,
    confidence: &str,
    integrity: Integrity,
    detail: impl Into<String>,
) -> Hit {
    Hit {
        start,
        len,
        ext: ext.to_owned(),
        confidence: confidence.to_owned(),
        integrity,
        detail: detail.into(),
    }
}

/// XZ stream format: 6-byte magic + 2-byte stream flags + CRC32 + blocks +
/// index + 12-byte footer (CRC32 + backward_size + matching flags + "YZ").
pub(super) fn xz<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 32 {
        return Ok(None);
    }
    let h = read_at(r, at, 12)?;
    if &h[..6] != b"\xfd7zXZ\x00" || h[6] != 0 || h[7] > 0x0f {
        return Ok(None);
    }
    if crc32fast::hash(&h[6..8]) != u32le(&h, 8) {
        return Ok(None);
    }
    let flags = [h[6], h[7]];
    let mut cursor = at + 12;
    let cut = at + max;
    let mut tries = 0usize;
    while cursor + 2 <= cut && tries < 256 {
        let Some(end) = until(r, cursor, cut, b"YZ", m)? else {
            return Ok(None);
        };
        tries += 1;
        let rel = end - at;
        if rel >= 24 && rel % 4 == 0 {
            let foot = read_at(r, end - 12, 12)?;
            if foot[8..10] == flags && crc32fast::hash(&foot[4..10]) == u32le(&foot, 0) {
                let back = (u32le(&foot, 4) as u64 + 1) * 4;
                if back >= 8 && back + 24 <= rel {
                    let idx_pos = end - 12 - back;
                    // Index begins with indicator byte 0x00 and ends with CRC32.
                    let idx = read_at(r, idx_pos, back.min(1 << 20) as usize)?;
                    if back <= (1 << 20)
                        && idx[0] == 0
                        && crc32fast::hash(&idx[..idx.len() - 4])
                            == u32le(&idx, idx.len() - 4)
                    {
                        return Ok(Some(make_hit(
                            at,
                            rel,
                            "xz",
                            "XZ 头/索引/尾 CRC32 全校验",
                            Integrity::Verified,
                            "XZ 压缩流",
                        )));
                    }
                }
            }
        }
        cursor = end;
    }
    Ok(None)
}

/// Fast precheck for bzip2: `BZh[1-9]` followed by π block magic `31 41 59 26 53 59`
/// or empty-stream √π magic `17 72 45 38 50 90`.
pub(super) fn bz2_plausible(b: &[u8]) -> bool {
    b.len() >= 10
        && &b[..3] == b"BZh"
        && (b'1'..=b'9').contains(&b[3])
        && (&b[4..10] == b"\x31\x41\x59\x26\x53\x59" || &b[4..10] == b"\x17\x72\x45\x38\x50\x90")
}

/// Bzip2 streams terminate with the 48-bit √π marker `0x177245385090` at ANY
/// bit alignment (0..7) followed by a 32-bit combined CRC and 0..7 padding bits.
pub(super) fn bz2<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 14 {
        return Ok(None);
    }
    let h = read_at(r, at, 10)?;
    if !bz2_plausible(&h) {
        return Ok(None);
    }
    // Precompute the 48-bit end-of-stream pattern shifted by 0..7 bits (first 5 full bytes).
    const EOS: u64 = 0x1772_4538_5090;
    let mut buf = vec![0u8; (max.min(256 << 10)) as usize];
    let mut pos = 4u64;
    let mut prev_tail = [0u8; 16];
    let mut prev_len = 0usize;
    while pos < max {
        m.check()?;
        let n = (max - pos).min(buf.len() as u64) as usize;
        r.seek(SeekFrom::Start(at + pos))?;
        r.read_exact(&mut buf[..n])?;
        let mut combined = Vec::with_capacity(prev_len + n);
        combined.extend_from_slice(&prev_tail[..prev_len]);
        combined.extend_from_slice(&buf[..n]);
        let base_rel = pos - prev_len as u64;
        if combined.len() >= 11 {
            for i in 0..=combined.len() - 11 {
                let w = u64::from_be_bytes(combined[i..i + 8].try_into().unwrap());
                for shift in 0..8u32 {
                    // Check if 48-bit EOS starts at bit `shift` inside byte `i`.
                    let candidate = (w >> (16 - shift)) & 0x0000_ffff_ffff_ffff;
                    if candidate == EOS {
                        // EOS (48 bits) + CRC (32 bits) = 80 bits starting at bit `shift`.
                        let total_bits = shift as u64 + 80;
                        let end_rel = base_rel + i as u64 + total_bits.div_ceil(8);
                        if end_rel <= max && end_rel >= 14 {
                            return Ok(Some(make_hit(
                                at,
                                end_rel,
                                "bz2",
                                "bzip2 块头与位对齐尾标",
                                Integrity::HeaderFooter,
                                format!("bzip2 级别 {}", (h[3] - b'0')),
                            )));
                        }
                    }
                }
            }
        }
        prev_len = combined.len().min(10);
        prev_tail[..prev_len].copy_from_slice(&combined[combined.len() - prev_len..]);
        pos += n as u64;
    }
    Ok(None)
}

/// Zstandard (RFC 8878): walk frame header and every block header up to Last_Block
/// plus optional 4-byte xxHash64 content checksum, supporting concatenated frames.
pub(super) fn zst<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 9 {
        return Ok(None);
    }
    let mut pos = 0u64;
    let mut frames = 0u32;
    while pos + 4 <= max && frames < 4096 {
        m.check()?;
        let magic = u32le(&read_at(r, at + pos, 4)?, 0);
        if magic == 0xfd2f_b528 {
            // Standard Zstandard frame.
            let mut p = pos + 4;
            if p + 2 > max {
                break;
            }
            let fhd = read_at(r, at + p, 1)?[0];
            p += 1;
            let fcs_flag = fhd >> 6;
            let single = (fhd >> 5) & 1 != 0;
            let unused = (fhd >> 4) & 1;
            let reserved = (fhd >> 3) & 1;
            let checksum = (fhd >> 2) & 1 != 0;
            let dict_flag = fhd & 3;
            if reserved != 0 || unused != 0 {
                return Ok(None);
            }
            if !single {
                p += 1; // Window_Descriptor
            }
            p += match dict_flag {
                0 => 0,
                1 => 1,
                2 => 2,
                _ => 4,
            };
            p += match (fcs_flag, single) {
                (0, false) => 0,
                (0, true) => 1,
                (1, _) => 2,
                (2, _) => 4,
                _ => 8,
            };
            if p > max {
                return Ok(None);
            }
            let mut last = false;
            let mut blocks = 0u32;
            while !last && blocks < 1_000_000 {
                if blocks % 512 == 0 {
                    m.check()?;
                }
                if p + 3 > max {
                    return Ok(None);
                }
                let bh = read_at(r, at + p, 3)?;
                let v = (bh[0] as u32) | ((bh[1] as u32) << 8) | ((bh[2] as u32) << 16);
                last = (v & 1) != 0;
                let btype = (v >> 1) & 3;
                let bsize = (v >> 3) as u64;
                if btype == 3 || bsize > (128 << 10) {
                    return Ok(None);
                }
                let payload = match btype {
                    0 | 2 => bsize,
                    1 => 1, // RLE block has 1-byte payload
                    _ => return Ok(None),
                };
                p = p.saturating_add(3).saturating_add(payload);
                if p > max {
                    return Ok(None);
                }
                blocks += 1;
            }
            if !last {
                return Ok(None);
            }
            if checksum {
                p = p.saturating_add(4);
                if p > max {
                    return Ok(None);
                }
            }
            pos = p;
            frames += 1;
        } else if (0x184d_2a50..=0x184d_2a5f).contains(&magic) && frames > 0 {
            if pos + 8 > max {
                break;
            }
            let sz = u32le(&read_at(r, at + pos + 4, 4)?, 0) as u64;
            if pos + 8 + sz > max {
                break;
            }
            pos += 8 + sz;
            frames += 1;
        } else {
            break;
        }
    }
    if frames == 0 {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        pos,
        "zst",
        "Zstd 帧头与块链精确校验",
        Integrity::Verified,
        format!("{frames} 帧 Zstandard"),
    )))
}

fn xxhash32_short(data: &[u8]) -> u32 {
    const P1: u32 = 2_654_435_761;
    const P2: u32 = 2_246_822_519;
    const P3: u32 = 3_266_489_917;
    const P4: u32 = 668_265_263;
    const P5: u32 = 374_761_393;
    let mut h = P5.wrapping_add(data.len() as u32);
    let mut i = 0;
    while i + 4 <= data.len() {
        let k = u32le(data, i);
        h = h.wrapping_add(k.wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
        i += 4;
    }
    while i < data.len() {
        h = h
            .wrapping_add((data[i] as u32).wrapping_mul(P5))
            .rotate_left(11)
            .wrapping_mul(P1);
        i += 1;
    }
    h ^= h >> 15;
    h = h.wrapping_mul(P2);
    h ^= h >> 13;
    h = h.wrapping_mul(P3);
    h ^ (h >> 16)
}

/// LZ4 Frame Format: magic `04 22 4D 18`, descriptor + xxHash32 HC byte,
/// data blocks ending with 0x00000000 EndMark + optional content checksum.
pub(super) fn lz4<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 11 {
        return Ok(None);
    }
    let h = read_at(r, at, max.min(19) as usize)?;
    if &h[..4] != b"\x04\x22\x4d\x18" {
        return Ok(None);
    }
    let flg = h[4];
    let bd = h[5];
    if (flg >> 6) != 1 || (flg & 2) != 0 || (bd & 0x8f) != 0 {
        return Ok(None);
    }
    let block_max_id = (bd >> 4) & 7;
    if !(4..=7).contains(&block_max_id) {
        return Ok(None);
    }
    let b_checksum = (flg & 0x10) != 0;
    let c_size = (flg & 0x08) != 0;
    let c_checksum = (flg & 0x04) != 0;
    let dict_id = (flg & 0x01) != 0;
    let desc_len = 2 + if c_size { 8 } else { 0 } + if dict_id { 4 } else { 0 };
    if 4 + desc_len + 1 > h.len() {
        return Ok(None);
    }
    let expected_hc = ((xxhash32_short(&h[4..4 + desc_len]) >> 8) & 0xff) as u8;
    if h[4 + desc_len] != expected_hc {
        return Ok(None);
    }
    let mut pos = (4 + desc_len + 1) as u64;
    let mut blocks = 0u64;
    let block_cap = match block_max_id {
        4 => 64 << 10,
        5 => 256 << 10,
        6 => 1 << 20,
        _ => 4 << 20,
    };
    while pos + 4 <= max && blocks < 1_000_000 {
        if blocks % 512 == 0 {
            m.check()?;
        }
        let raw_sz = u32le(&read_at(r, at + pos, 4)?, 0);
        pos += 4;
        if raw_sz == 0 {
            if c_checksum {
                pos += 4;
                if pos > max {
                    return Ok(None);
                }
            }
            return Ok(Some(make_hit(
                at,
                pos,
                "lz4",
                "LZ4 头校验与块链完整",
                Integrity::Verified,
                format!("{blocks} 块 LZ4"),
            )));
        }
        let sz = (raw_sz & 0x7fff_ffff) as u64;
        if sz > block_cap {
            return Ok(None);
        }
        pos = pos.saturating_add(sz).saturating_add(if b_checksum { 4 } else { 0 });
        if pos > max {
            return Ok(None);
        }
        blocks += 1;
    }
    Ok(None)
}

pub(super) fn cab<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 36 {
        return Ok(None);
    }
    let h = read_at(r, at, 36)?;
    if &h[..8] != b"MSCF\0\0\0\0" || u32le(&h, 12) != 0 || u32le(&h, 20) != 0 {
        return Ok(None);
    }
    let total = u32le(&h, 8) as u64;
    let coff_files = u32le(&h, 16) as u64;
    let ver_minor = h[24];
    let ver_major = h[25];
    let c_folders = u16le(&h, 26);
    let c_files = u16le(&h, 28);
    if ver_major != 1
        || ver_minor != 3
        || c_folders == 0
        || c_files == 0
        || coff_files < 36
        || coff_files >= total
        || total > max
    {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        total,
        "cab",
        "CAB 头部与文件表校验",
        Integrity::Verified,
        format!("{c_files} 个文件 · {c_folders} 组"),
    )))
}

/// ISO 9660 volume anchored from PVD `\x01CD001\x01\x00` at offset 32768.
pub(super) fn iso<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 34816 {
        return Ok(None);
    }
    let pvd = read_at(r, at + 32768, 2048)?;
    if &pvd[..8] != b"\x01CD001\x01\x00" {
        return Ok(None);
    }
    let blocks_le = u32le(&pvd, 80);
    let blocks_be = be32(&pvd, 84);
    let bs_le = u16le(&pvd, 128);
    let bs_be = u16::from_be_bytes([pvd[130], pvd[131]]);
    if blocks_le == 0 || blocks_le != blocks_be || bs_le != bs_be || bs_le != 2048 {
        return Ok(None);
    }
    let Some(total) = (blocks_le as u64).checked_mul(bs_le as u64) else {
        return Ok(None);
    };
    if total < 34816 || total > max {
        return Ok(None);
    }
    let label = String::from_utf8_lossy(&pvd[40..72]).trim().to_owned();
    Ok(Some(make_hit(
        at,
        total,
        "iso",
        "ISO 9660 主卷描述符双端序校验",
        Integrity::Verified,
        if label.is_empty() {
            format!("{blocks_le} 块光盘镜像")
        } else {
            format!("卷标 {label} · {blocks_le} 块")
        },
    )))
}

pub(super) fn wim<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 208 {
        return Ok(None);
    }
    let h = read_at(r, at, 208)?;
    if &h[..8] != b"MSWIM\0\0\0" || u32le(&h, 8) != 208 {
        return Ok(None);
    }
    let ver = u32le(&h, 12);
    if !matches!(ver, 0x0001_0d00 | 0x0000_0e00 | 0x0001_0c00) {
        return Ok(None);
    }
    let mut high = 208u64;
    // Resource header descriptors (24 bytes each): offset_table (48), xml_data (72),
    // boot_metadata (96), integrity (152).
    for off in [48usize, 72, 96, 152] {
        let size = u64le(&h, off) & 0x00ff_ffff_ffff_ffff;
        let offset = u64le(&h, off + 8);
        if size > 0 {
            let Some(end) = offset.checked_add(size) else {
                return Ok(None);
            };
            if offset < 208 || end > max {
                return Ok(None);
            }
            high = high.max(end);
        }
    }
    if high <= 208 {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        high,
        "wim",
        "WIM 头与资源表边界校验",
        Integrity::Verified,
        format!("Windows 映像 · {} 镜像", u32le(&h, 44)),
    )))
}

pub(super) fn rpm<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 112 {
        return Ok(None);
    }
    let lead = read_at(r, at, 96)?;
    if &lead[..4] != b"\xed\xab\xee\xdb" || !(3..=4).contains(&lead[4]) {
        return Ok(None);
    }
    let mut pos = 96u64;
    // Signature header + main header (both begin with 8E AD E8 01).
    for idx in 0..2 {
        if pos + 16 > max {
            return Ok(None);
        }
        let hh = read_at(r, at + pos, 16)?;
        if &hh[..4] != b"\x8e\xad\xe8\x01" || hh[4..8] != [0; 4] {
            return Ok(None);
        }
        let entries = be32(&hh, 8) as u64;
        let data_sz = be32(&hh, 12) as u64;
        if entries == 0 || entries > 65536 || data_sz > (32 << 20) {
            return Ok(None);
        }
        let section_len = 16 + entries * 16 + data_sz;
        pos = pos.saturating_add(section_len);
        if idx == 0 {
            pos = pos.next_multiple_of(8);
        }
        if pos > max {
            return Ok(None);
        }
    }
    if pos + 6 > max {
        return Ok(None);
    }
    // Payload is typically gzip, xz, zstd, or bzip2.
    let magic = read_at(r, at + pos, 6)?;
    let rem = max - pos;
    let payload_len = if magic.starts_with(b"\xfd7zXZ\x00") {
        xz(r, at + pos, rem, m)?.map(|h| h.len)
    } else if magic.starts_with(b"\x28\xb5\x2f\xfd") {
        zst(r, at + pos, rem, m)?.map(|h| h.len)
    } else if magic.starts_with(b"BZh") {
        bz2(r, at + pos, rem, m)?.map(|h| h.len)
    } else if magic.starts_with(b"\x1f\x8b\x08") {
        // Parse gzip payload with flate2.
        r.seek(SeekFrom::Start(at + pos))?;
        let mut limited = r.take(rem);
        let mut dec = flate2::bufread::GzDecoder::new(std::io::BufReader::new(&mut limited));
        let mut buf = [0u8; 32768];
        let mut out = 0u64;
        let mut ok = true;
        loop {
            m.check()?;
            match dec.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => {
                    out += k as u64;
                    if out > (256 << 20) {
                        ok = false;
                        break;
                    }
                }
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let buffered = dec.into_inner().buffer().len() as u64;
        ok.then_some(rem - limited.limit() - buffered)
    } else {
        None
    };
    let Some(plen) = payload_len else {
        return Ok(None);
    };
    let total = pos + plen;
    if total > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        total,
        "rpm",
        "RPM 头与内嵌压缩载荷完整",
        Integrity::Verified,
        "RPM 软件包",
    )))
}

/// Unix `ar` and Debian `.deb` archives (`!<arch>\n`).
pub(super) fn ar_deb<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 68 || read_at(r, at, 8)? != b"!<arch>\n" {
        return Ok(None);
    }
    let mut pos = 8u64;
    let mut members = 0u32;
    let mut is_deb = false;
    while pos + 60 <= max && members < 100_000 {
        if members % 256 == 0 {
            m.check()?;
        }
        let mh = read_at(r, at + pos, 60)?;
        if &mh[58..60] != b"`\n" {
            break;
        }
        let Ok(sz_str) = std::str::from_utf8(&mh[48..58]) else {
            break;
        };
        let Ok(sz) = sz_str.trim().parse::<u64>() else {
            break;
        };
        let next = pos.saturating_add(60).saturating_add(sz).saturating_add(sz & 1);
        if next > max {
            return Ok(None);
        }
        if members == 0 && mh[..13].starts_with(b"debian-binary") {
            is_deb = true;
        }
        pos = next;
        members += 1;
    }
    if members == 0 {
        return Ok(None);
    }
    let ext = if is_deb { "deb" } else { "ar" };
    Ok(Some(make_hit(
        at,
        pos,
        ext,
        "ar 成员头与字节边界校验",
        Integrity::Verified,
        format!("{members} 个归档成员"),
    )))
}

/// CPIO New ASCII / CRC format (`070701` / `070702`), ending with `TRAILER!!!`.
pub(super) fn cpio<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 124 {
        return Ok(None);
    }
    let mut pos = 0u64;
    let mut count = 0u32;
    while pos + 110 <= max && count < 200_000 {
        if count % 256 == 0 {
            m.check()?;
        }
        let h = read_at(r, at + pos, 110)?;
        if !matches!(&h[..6], b"070701" | b"070702") {
            return Ok(None);
        }
        let parse_hex = |off: usize| -> Option<u64> {
            let s = std::str::from_utf8(&h[off..off + 8]).ok()?;
            u64::from_str_radix(s, 16).ok()
        };
        let Some(filesize) = parse_hex(54) else {
            return Ok(None);
        };
        let Some(namesize) = parse_hex(94) else {
            return Ok(None);
        };
        if namesize == 0 || namesize > 4096 || pos + 110 + namesize > max {
            return Ok(None);
        }
        let name = read_at(r, at + pos + 110, namesize as usize)?;
        let header_end = (pos + 110 + namesize).next_multiple_of(4);
        let entry_end = header_end.saturating_add(filesize).next_multiple_of(4);
        if entry_end > max {
            return Ok(None);
        }
        pos = entry_end;
        count += 1;
        if name.starts_with(b"TRAILER!!!\0") {
            return Ok(Some(make_hit(
                at,
                pos,
                "cpio",
                "CPIO 头校验与 TRAILER!!!",
                Integrity::Verified,
                format!("{} 个归档项", count.saturating_sub(1)),
            )));
        }
    }
    Ok(None)
}
