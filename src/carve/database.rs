//! Database, email, CAD, vector and 3D structural file carvers.
use super::*;

fn u64le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn be16(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
}
fn be64(b: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(b[i..i + 8].try_into().unwrap())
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

/// Fast in-window precheck for sector-aligned dBASE (.dbf) headers.
pub(super) fn dbf_plausible(b: &[u8]) -> bool {
    if b.len() < 68 {
        return false;
    }
    let ver = b[0];
    if !matches!(
        ver,
        0x02 | 0x03 | 0x04 | 0x30 | 0x31 | 0x32 | 0x43 | 0x63 | 0x83 | 0x8b | 0xcb | 0xe5 | 0xf5
    ) {
        return false;
    }
    let (month, day) = (b[2], b[3]);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return false;
    }
    let header_len = u16le(b, 8) as usize;
    let rec_len = u16le(b, 10) as usize;
    (65..=16384).contains(&header_len) && (2..=65535).contains(&rec_len)
}

/// Fast in-window precheck for sector-aligned Binary STL headers.
pub(super) fn binary_stl_plausible(b: &[u8]) -> bool {
    if b.len() < 134 || b.starts_with(b"solid ") || b.starts_with(b"solid\r") || b.starts_with(b"solid\n") {
        return false;
    }
    let tris = u32le(b, 80);
    if !(1..=20_000_000).contains(&tris) {
        return false;
    }
    // Require the 80-byte header to contain printable ASCII or NUL padding and
    // not be all zeros (avoids false positives on zero-filled regions).
    let mut printable = 0usize;
    for &c in &b[..80] {
        if c == 0 {
            continue;
        }
        if (0x20..=0x7e).contains(&c) || matches!(c, b'\t' | b'\r' | b'\n') {
            printable += 1;
        } else {
            return false;
        }
    }
    if printable < 3 {
        return false;
    }
    // Validate first triangle floats are finite and reasonable.
    for k in 0..12 {
        let f = f32::from_le_bytes(b[84 + k * 4..88 + k * 4].try_into().unwrap());
        if !f.is_finite() || f.abs() > 1.0e12 {
            return false;
        }
    }
    true
}

pub(super) fn mdb_accdb<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    accdb: bool,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 4096 {
        return Ok(None);
    }
    let h = read_at(r, at, 32)?;
    let expected = if accdb {
        b"\x00\x01\x00\x00Standard ACE DB\x00"
    } else {
        b"\x00\x01\x00\x00Standard Jet DB\x00"
    };
    if &h[..20] != expected {
        return Ok(None);
    }
    let ver = u32le(&h, 20);
    let page: u64 = if !accdb && ver == 0 {
        2048
    } else if (!accdb && ver == 1) || (accdb && (2..=6).contains(&ver)) {
        4096
    } else {
        return Ok(None);
    };
    if max < page * 2 {
        return Ok(None);
    }
    let mut pages = 1u64;
    let mut last_valid = 1u64;
    let mut zero_run = 0u64;
    let mut seen_table_or_data = false;
    let max_pages = (max / page).min(65536);
    while pages < max_pages {
        if pages % 256 == 0 {
            m.check()?;
        }
        let ph = read_at(r, at + pages * page, 16)?;
        let sig = [ph[0], ph[1]];
        if matches!(sig, [0x01, 0x01] | [0x02, 0x01] | [0x03, 0x01] | [0x04, 0x01] | [0x05, 0x01]) {
            if matches!(sig, [0x01, 0x01] | [0x02, 0x01]) {
                seen_table_or_data = true;
            }
            zero_run = 0;
            last_valid = pages + 1;
        } else if ph.iter().all(|&b| b == 0) {
            zero_run += 1;
            if zero_run > 8 {
                break;
            }
        } else {
            break;
        }
        pages += 1;
    }
    if !seen_table_or_data || last_valid < 2 {
        return Ok(None);
    }
    let len = last_valid * page;
    if len > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        len,
        if accdb { "accdb" } else { "mdb" },
        "页结构边界",
        Integrity::Estimated,
        format!("{last_valid} 页 · {page} B/页"),
    )))
}

pub(super) fn dbf<R: Read + Seek>(r: &mut R, at: u64, max: u64, _m: &Meter) -> Result<Option<Hit>> {
    if max < 68 {
        return Ok(None);
    }
    let head = read_at(r, at, 32)?;
    if !matches!(
        head[0],
        0x02 | 0x03 | 0x04 | 0x30 | 0x31 | 0x32 | 0x43 | 0x63 | 0x83 | 0x8b | 0xcb | 0xe5 | 0xf5
    ) {
        return Ok(None);
    }
    if !(1..=12).contains(&head[2]) || !(1..=31).contains(&head[3]) {
        return Ok(None);
    }
    let records = u32le(&head, 4) as u64;
    let header_len = u16le(&head, 8) as usize;
    let rec_len = u16le(&head, 10) as u64;
    if !(65..=16384).contains(&header_len)
        || !(2..=65535).contains(&rec_len)
        || (header_len as u64) > max
    {
        return Ok(None);
    }
    let full = read_at(r, at, header_len)?;
    let mut sum_fields = 1u64;
    let mut p = 32usize;
    let mut field_count = 0usize;
    let mut terminated = false;
    while p < header_len {
        if full[p] == 0x0d {
            terminated = true;
            break;
        }
        if p + 32 > header_len {
            return Ok(None);
        }
        let desc = &full[p..p + 32];
        let name_end = desc[..11].iter().position(|&c| c == 0).unwrap_or(11);
        if name_end == 0
            || !desc[..name_end]
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b' '))
        {
            return Ok(None);
        }
        if !b"CDNLMFGIBYT@+0V".contains(&desc[11]) {
            return Ok(None);
        }
        let flen = desc[16] as u64;
        if flen == 0 {
            return Ok(None);
        }
        sum_fields += flen;
        field_count += 1;
        p += 32;
    }
    if !terminated || field_count == 0 || sum_fields != rec_len {
        return Ok(None);
    }
    let Some(data_len) = records.checked_mul(rec_len) else {
        return Ok(None);
    };
    let Some(mut total) = (header_len as u64).checked_add(data_len) else {
        return Ok(None);
    };
    if total > max {
        return Ok(None);
    }
    if total < max && read_at(r, at + total, 1)?[0] == 0x1a {
        total += 1;
    }
    Ok(Some(make_hit(
        at,
        total,
        "dbf",
        "字段表与记录长度校验",
        Integrity::Verified,
        format!("{field_count} 列 · {records} 条记录"),
    )))
}

pub(super) fn pst_ost<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 564 {
        return Ok(None);
    }
    let h = read_at(r, at, 564)?;
    if &h[0..4] != b"!BDN" || &h[8..10] != b"SM" {
        return Ok(None);
    }
    let ver = u16le(&h, 10);
    let (file_size, sentinel_ok, crypt, is_ost) = match ver {
        14 | 15 => {
            // ANSI PST/OST
            let sz = u32le(&h, 168) as u64;
            let sent = h[460] == 0x80;
            let cr = h[461];
            (sz, sent, cr, false)
        }
        23 | 36 => {
            // Unicode PST (23) / OST 2013+ 4K (36)
            let sz = u64le(&h, 184);
            let sent = h[512] == 0x80;
            let cr = h[513];
            (sz, sent, cr, ver == 36)
        }
        _ => return Ok(None),
    };
    if !sentinel_ok
        || !matches!(crypt, 0 | 1 | 2 | 16)
        || file_size < 564
        || file_size > max
    {
        return Ok(None);
    }
    // Verify Microsoft PST/OST 471-byte partial CRC-32 if present.
    let stored_crc = u32le(&h, 4);
    let crc_note = if stored_crc != 0 {
        let calc = pst_crc(&h[8..479]);
        if calc != stored_crc {
            return Ok(None);
        }
        "头 CRC 与文件长度校验"
    } else {
        "头哨兵与文件长度校验"
    };
    let ext = if is_ost { "ost" } else { "pst" };
    Ok(Some(make_hit(
        at,
        file_size,
        ext,
        crc_note,
        Integrity::Verified,
        format!("Outlook {} v{ver}", ext.to_ascii_uppercase()),
    )))
}

fn pst_crc(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        let mut v = (crc ^ b as u32) & 0xff;
        for _ in 0..8 {
            v = if v & 1 != 0 {
                (v >> 1) ^ 0xedb8_8320
            } else {
                v >> 1
            };
        }
        crc = (crc >> 8) ^ v;
    }
    crc
}

pub(super) fn parquet<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 16 || read_at(r, at, 4)? != b"PAR1" {
        return Ok(None);
    }
    let mut cursor = at + 8;
    let cut = at + max;
    let mut tries = 0usize;
    while cursor + 4 <= cut && tries < 64 {
        let Some(end) = until(r, cursor, cut, b"PAR1", m)? else {
            return Ok(None);
        };
        tries += 1;
        let rel_end = end - at;
        if rel_end >= 16 {
            let flen = u32le(&read_at(r, end - 8, 4)?, 0) as u64;
            if flen >= 4 && flen <= 16 << 20 && flen + 12 <= rel_end {
                let first = read_at(r, end - 8 - flen, 1)?[0];
                // Thrift Compact Protocol: field 1 (version: i32) = 0x15.
                if first == 0x15 {
                    return Ok(Some(make_hit(
                        at,
                        rel_end,
                        "parquet",
                        "PAR1 头尾与元数据长度校验",
                        Integrity::Verified,
                        format!("Footer {flen} B"),
                    )));
                }
            }
        }
        cursor = end;
    }
    Ok(None)
}

fn decode_varint64(b: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*pos)?;
        *pos += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(result);
        }
    }
    None
}

/// LevelDB / RocksDB SSTable reverse-anchored from its 8-byte Footer magic.
pub(super) fn ldb_from_footer<R: Read + Seek>(
    r: &mut R,
    magic_at: u64,
    span_start: u64,
    max_file: u64,
    rocks: bool,
) -> Result<Option<Hit>> {
    let footer_end = magic_at.saturating_add(8);
    let candidates: &[u64] = if rocks { &[53, 48] } else { &[48] };
    for &fsize in candidates {
        if footer_end < span_start + fsize {
            continue;
        }
        let footer_start = footer_end - fsize;
        let footer = read_at(r, footer_start, fsize as usize)?;
        let mut p = if fsize == 53 {
            if footer[0] > 4 {
                continue;
            }
            1usize
        } else {
            0usize
        };
        let Some(m_off) = decode_varint64(&footer, &mut p) else {
            continue;
        };
        let Some(m_sz) = decode_varint64(&footer, &mut p) else {
            continue;
        };
        let Some(i_off) = decode_varint64(&footer, &mut p) else {
            continue;
        };
        let Some(i_sz) = decode_varint64(&footer, &mut p) else {
            continue;
        };
        if m_sz > (32 << 20) || i_sz > (32 << 20) || i_sz == 0 {
            continue;
        }
        let Some(m_end) = m_off.checked_add(m_sz).and_then(|v| v.checked_add(5)) else {
            continue;
        };
        let Some(i_end) = i_off.checked_add(i_sz).and_then(|v| v.checked_add(5)) else {
            continue;
        };
        let body_len = m_end.max(i_end);
        let Some(total) = body_len.checked_add(fsize) else {
            continue;
        };
        if total < fsize + 5 || total > max_file || footer_end < span_start + total {
            continue;
        }
        let file_start = footer_end - total;
        // Verify index block compression byte is valid (0=none, 1=snappy, 2=zlib, 4=lz4, 7=zstd).
        let idx_trailer = read_at(r, file_start + i_off + i_sz, 5)?;
        if idx_trailer[0] > 7 {
            continue;
        }
        // Verify metaindex block trailer too.
        let meta_trailer = read_at(r, file_start + m_off + m_sz, 5)?;
        if meta_trailer[0] > 7 {
            continue;
        }
        return Ok(Some(make_hit(
            file_start,
            total,
            "ldb",
            "SSTable Footer 与索引句柄反推",
            Integrity::Verified,
            if rocks { "RocksDB SSTable" } else { "LevelDB SSTable" },
        )));
    }
    Ok(None)
}

pub(super) fn eml<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 48 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(8192) as usize)?;
    let sep = memchr::memmem::find(&head, b"\r\n\r\n")
        .map(|p| (p, 4))
        .or_else(|| memchr::memmem::find(&head, b"\n\n").map(|p| (p, 2)));
    let Some((hdr_end, sep_len)) = sep else {
        return Ok(None);
    };
    if hdr_end < 20 {
        return Ok(None);
    }
    let hdr_bytes = &head[..hdr_end];
    if hdr_bytes.iter().any(|&b| b == 0 || (b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t'))) {
        return Ok(None);
    }
    let Ok(hdr_str) = std::str::from_utf8(hdr_bytes) else {
        return Ok(None);
    };
    let mut score = 0u8;
    let mut boundary = None;
    for line in hdr_str.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(b) = extract_boundary(line) {
                boundary = Some(b);
            }
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Ok(None);
        };
        if k.is_empty()
            || !k
                .bytes()
                .all(|b| (0x21..=0x7e).contains(&b) && b != b':')
        {
            return Ok(None);
        }
        let kl = k.to_ascii_lowercase();
        if matches!(
            kl.as_str(),
            "from" | "to" | "subject" | "date" | "message-id" | "mime-version" | "return-path"
        ) {
            score |= match kl.as_str() {
                "from" => 1,
                "to" => 2,
                "subject" => 4,
                "date" => 8,
                "message-id" => 16,
                "mime-version" => 32,
                "return-path" => 64,
                _ => 0,
            };
        }
        if kl == "content-type" {
            if let Some(b) = extract_boundary(v) {
                boundary = Some(b);
            }
        }
    }
    if score.count_ones() < 3 {
        return Ok(None);
    }
    let body_start = (hdr_end + sep_len) as u64;
    let len = if let Some(bnd) = boundary {
        let marker = format!("--{bnd}--");
        let Some(end) = until(r, at + body_start, at + max, marker.as_bytes(), m)? else {
            return Ok(None);
        };
        let mut n = end - at;
        if n < max {
            for c in read_at(r, at + n, (max - n).min(2) as usize)? {
                if matches!(c, b'\r' | b'\n') {
                    n += 1;
                } else {
                    break;
                }
            }
        }
        n
    } else {
        scan_text_extent(r, at, body_start, max.min(4 << 20), m)?
    };
    if len <= body_start {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        len,
        "eml",
        if boundary_present(hdr_str) {
            "MIME 边界校验"
        } else {
            "RFC 5322 邮件头与正文"
        },
        Integrity::HeaderFooter,
        "电子邮件",
    )))
}

fn boundary_present(s: &str) -> bool {
    s.to_ascii_lowercase().contains("boundary=")
}

fn extract_boundary(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("boundary=")?;
    let rest = line[idx + 9..].trim();
    let val = if let Some(q) = rest.strip_prefix('"') {
        q.split('"').next()?
    } else {
        rest.split([';', ' ', '\t', '\r', '\n']).next()?
    };
    if !val.is_empty() && val.len() <= 80 {
        Some(val.to_owned())
    } else {
        None
    }
}

pub(super) fn mbox_plausible(b: &[u8]) -> bool {
    if b.len() < 36 || !b.starts_with(b"From ") {
        return false;
    }
    let Some(nl) = b[..b.len().min(200)].iter().position(|&c| c == b'\n') else {
        return false;
    };
    let line = &b[5..nl].strip_suffix(b"\r").unwrap_or(&b[5..nl]);
    let Ok(s) = std::str::from_utf8(line) else {
        return false;
    };
    let parts: Vec<&str> = s.split_ascii_whitespace().collect();
    if parts.len() < 6 {
        return false;
    }
    let sender = parts[0];
    if !sender.contains('@') && sender != "MAILER-DAEMON" {
        return false;
    }
    matches!(parts[1], "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun")
        && matches!(
            parts[2],
            "Jan" | "Feb" | "Mar" | "Apr" | "May" | "Jun" | "Jul" | "Aug" | "Sep" | "Oct" | "Nov" | "Dec"
        )
}

pub(super) fn mbox<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 64 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(4096) as usize)?;
    if !mbox_plausible(&head) {
        return Ok(None);
    }
    let nl = head.iter().position(|&c| c == b'\n').unwrap();
    let rest = &head[nl + 1..];
    let sep = memchr::memmem::find(rest, b"\r\n\r\n")
        .or_else(|| memchr::memmem::find(rest, b"\n\n"));
    let Some(hdr_end) = sep else {
        return Ok(None);
    };
    let Ok(hdr) = std::str::from_utf8(&rest[..hdr_end]) else {
        return Ok(None);
    };
    let mut hits = 0u8;
    for l in hdr.lines() {
        let lower = l.to_ascii_lowercase();
        if lower.starts_with("from:")
            || lower.starts_with("date:")
            || lower.starts_with("subject:")
            || lower.starts_with("to:")
        {
            hits += 1;
        }
    }
    if hits < 2 {
        return Ok(None);
    }
    let len = scan_text_extent(r, at, (nl + 1 + hdr_end) as u64, max.min(16 << 20), m)?;
    if len <= (nl + 1 + hdr_end) as u64 {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        len,
        "mbox",
        "mbox 信封与邮件头校验",
        Integrity::HeaderFooter,
        "Unix 邮件归档",
    )))
}

fn scan_text_extent<R: Read + Seek>(
    r: &mut R,
    at: u64,
    from: u64,
    cap: u64,
    m: &Meter,
) -> Result<u64> {
    let mut pos = from;
    let mut buf = vec![0u8; 32768];
    while pos < cap {
        m.check()?;
        let n = (cap - pos).min(buf.len() as u64) as usize;
        r.seek(SeekFrom::Start(at + pos))?;
        r.read_exact(&mut buf[..n])?;
        for (i, &c) in buf[..n].iter().enumerate() {
            if c == 0 || (c < 0x20 && !matches!(c, b'\r' | b'\n' | b'\t')) {
                return Ok(pos + i as u64);
            }
        }
        pos += n as u64;
    }
    Ok(pos)
}

pub(super) fn dwg<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 128 {
        return Ok(None);
    }
    let h = read_at(r, at, max.min(512) as usize)?;
    let ver = &h[..6];
    let r2000_family = matches!(ver, b"AC1012" | b"AC1014" | b"AC1015");
    let r2004_family = matches!(
        ver,
        b"AC1018" | b"AC1021" | b"AC1024" | b"AC1027" | b"AC1032"
    );
    if !r2000_family && !r2004_family {
        return Ok(None);
    }
    if r2000_family {
        // R13/R14/R2000: bytes 6..11 are NUL, offset 21 is section record count.
        if h[6..11] != [0; 5] {
            return Ok(None);
        }
        let count = u32le(&h, 21) as usize;
        if !(3..=10).contains(&count) {
            return Ok(None);
        }
        let sentinel_pos = 25 + count * 9 + 2;
        if sentinel_pos + 16 > h.len() {
            return Ok(None);
        }
        const R2000_SENTINEL: [u8; 16] = [
            0x95, 0xa0, 0x4e, 0x28, 0x99, 0x82, 0x1a, 0xe5, 0x5e, 0x41, 0xe0, 0x5f, 0x9d, 0x3a,
            0x4d, 0x00,
        ];
        if h[sentinel_pos..sentinel_pos + 16] != R2000_SENTINEL {
            return Ok(None);
        }
        let mut high = (sentinel_pos + 16) as u64;
        for i in 0..count {
            let p = 25 + i * 9;
            let seek = u32le(&h, p + 1) as u64;
            let sz = u32le(&h, p + 5) as u64;
            if sz > 0 {
                let end = seek.saturating_add(sz);
                if end > max {
                    return Ok(None);
                }
                high = high.max(end);
            }
        }
        // Check optional trailing preview sentinel.
        let preview_addr = u32le(&h, 13) as u64;
        if preview_addr >= 25 && preview_addr + 20 <= max {
            let pv = read_at(r, at + preview_addr, 20)?;
            const IMG_HEAD: [u8; 16] = [
                0x1f, 0x25, 0x6d, 0x07, 0xd4, 0x36, 0x28, 0x28, 0x9d, 0x57, 0xca, 0x3f, 0x9d,
                0x44, 0x10, 0x2b,
            ];
            if pv[..16] == IMG_HEAD {
                let img_sz = u32le(&pv, 16) as u64;
                if preview_addr + 20 + img_sz + 16 <= max {
                    high = high.max(preview_addr + 20 + img_sz + 16);
                }
            }
        }
        return Ok(Some(make_hit(
            at,
            high,
            "dwg",
            "DWG 节表与哨兵校验",
            Integrity::Verified,
            format!("AutoCAD {}", String::from_utf8_lossy(ver)),
        )));
    }
    // R2004+ (AC1018..AC1032): decrypt 108-byte file header at 0x80..0xEC with LCG 0x00004164.
    if h.len() < 0x100 || h[6..11] != [0; 5] {
        return Ok(None);
    }
    let mut dec = [0u8; 108];
    let mut seed: u32 = 1;
    for i in 0..108 {
        seed = seed.wrapping_mul(0x0003_43fd).wrapping_add(0x0026_9ec3);
        let mask = ((seed >> 16) & 0xff) as u8;
        dec[i] = h[0x80 + i] ^ mask;
    }
    if &dec[0..12] != b"AcFssFcAJMB\0" {
        return Ok(None);
    }
    let sec_page_map_addr = u64le(&dec, 0x34).saturating_add(0x100);
    let sec_map_id = u32le(&dec, 0x3c);
    if sec_page_map_addr < 0x100 || sec_page_map_addr + 20 > max || sec_map_id == 0 {
        return Ok(None);
    }
    // Read section page map header at sec_page_map_addr (type 0x41630e3b).
    let spm = read_at(r, at + sec_page_map_addr, 20)?;
    let mut high = sec_page_map_addr + 20;
    if u32le(&spm, 0) == 0x4163_0e3b {
        let comp_sz = u32le(&spm, 4) as u64;
        high = high.max(sec_page_map_addr + 20 + comp_sz);
    }
    let preview_addr = u32le(&h, 13) as u64;
    if preview_addr >= 0x100 && preview_addr + 20 <= max {
        let pv = read_at(r, at + preview_addr, 20)?;
        let pv_sz = u32le(&pv, 16) as u64;
        if preview_addr + 20 + pv_sz <= max {
            high = high.max(preview_addr + 20 + pv_sz);
        }
    }
    if high > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        high,
        "dwg",
        "DWG R2004+ 加密头解密校验",
        Integrity::Verified,
        format!("AutoCAD {}", String::from_utf8_lossy(ver)),
    )))
}

pub(super) fn dxf<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 32 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(512) as usize)?;
    let Ok(s) = std::str::from_utf8(&head) else {
        return Ok(None);
    };
    let mut lines = s.lines().map(str::trim);
    let (Some(l0), Some(l1), Some(l2), Some(l3)) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return Ok(None);
    };
    if l0 != "0"
        || l1 != "SECTION"
        || l2 != "2"
        || !matches!(l3, "HEADER" | "CLASSES" | "TABLES" | "BLOCKS" | "ENTITIES")
    {
        return Ok(None);
    }
    // Search for terminating `0\r\nEOF` or `0\nEOF` (possibly indented).
    let mut cursor = at + 16;
    let cut = at + max;
    while cursor + 3 <= cut {
        let Some(end) = until(r, cursor, cut, b"EOF", m)? else {
            return Ok(None);
        };
        let rel = end - at;
        if rel >= 6 {
            let back = rel.min(12) as usize;
            let ctx = read_at(r, end - back as u64, back)?;
            let tail_str = std::str::from_utf8(&ctx).unwrap_or("");
            let mut rev_lines = tail_str.lines().rev();
            if rev_lines.next().map(str::trim) == Some("EOF")
                && rev_lines.next().map(str::trim) == Some("0")
            {
                let mut len = rel;
                if len < max {
                    for c in read_at(r, at + len, (max - len).min(2) as usize)? {
                        if matches!(c, b'\r' | b'\n') {
                            len += 1;
                        } else {
                            break;
                        }
                    }
                }
                return Ok(Some(make_hit(
                    at,
                    len,
                    "dxf",
                    "DXF SECTION/EOF 结构校验",
                    Integrity::HeaderFooter,
                    "AutoCAD ASCII DXF",
                )));
            }
        }
        cursor = end;
    }
    Ok(None)
}

pub(super) fn svg<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 20 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(512) as usize)?;
    if !head.starts_with(b"<svg") {
        return Ok(None);
    }
    let Ok(s) = std::str::from_utf8(&head) else {
        return Ok(None);
    };
    if !(s.contains("xmlns") || s.contains("viewBox") || s.contains("width=") || s.contains("height=")) {
        return Ok(None);
    }
    let Some(end) = until(r, at + 4, at + max, b"</svg>", m)? else {
        return Ok(None);
    };
    let len = end - at;
    Ok(Some(make_hit(
        at,
        len,
        "svg",
        "SVG 根标签匹配",
        Integrity::HeaderFooter,
        "矢量图形 SVG",
    )))
}

pub(super) fn eps_ai<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 32 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(2048) as usize)?;
    if !head.starts_with(b"%!PS-Adobe-") {
        return Ok(None);
    }
    let first_line = head
        .split(|&c| c == b'\n' || c == b'\r')
        .next()
        .unwrap_or_default();
    let is_ai = memchr::memmem::find(&head, b"Adobe Illustrator").is_some();
    let is_eps = memchr::memmem::find(first_line, b"EPSF-").is_some();
    if !is_ai && !is_eps {
        return Ok(None);
    }
    let Some(end) = until(r, at + 11, at + max, b"%%EOF", m)? else {
        return Ok(None);
    };
    let mut len = end - at;
    if len < max {
        for c in read_at(r, at + len, (max - len).min(2) as usize)? {
            if matches!(c, b'\r' | b'\n') {
                len += 1;
            } else {
                break;
            }
        }
    }
    let ext = if is_ai { "ai" } else { "eps" };
    Ok(Some(make_hit(
        at,
        len,
        ext,
        "PostScript 头尾校验",
        Integrity::HeaderFooter,
        if is_ai {
            "Adobe Illustrator"
        } else {
            "Encapsulated PostScript"
        },
    )))
}

pub(super) fn psb<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 42 {
        return Ok(None);
    }
    let h = read_at(r, at, 26)?;
    if &h[..6] != b"8BPS\x00\x02" || h[6..12] != [0; 6] {
        return Ok(None);
    }
    let channels = be16(&h, 12) as u64;
    let rows = be32(&h, 14) as u64;
    let cols = be32(&h, 18) as u64;
    let bits = be16(&h, 22) as u64;
    if !(1..=56).contains(&channels)
        || !(1..=300_000).contains(&rows)
        || !(1..=300_000).contains(&cols)
        || !matches!(bits, 1 | 8 | 16 | 32)
    {
        return Ok(None);
    }
    let mut p = 26u64;
    // Color Mode Data (4B len) + Image Resources (4B len)
    for _ in 0..2 {
        if p + 4 > max {
            return Ok(None);
        }
        p = p.saturating_add(4 + be32(&read_at(r, at + p, 4)?, 0) as u64);
    }
    // Layer and Mask Info in PSB uses 8-byte length.
    if p + 8 > max {
        return Ok(None);
    }
    p = p.saturating_add(8 + be64(&read_at(r, at + p, 8)?, 0));
    if p + 2 > max {
        return Ok(None);
    }
    let comp = be16(&read_at(r, at + p, 2)?, 0);
    p += 2;
    if comp == 0 {
        let Some(raw_sz) = rows
            .checked_mul(channels)
            .and_then(|v| v.checked_mul((cols * bits).div_ceil(8)))
        else {
            return Ok(None);
        };
        p = p.saturating_add(raw_sz);
    } else if comp == 1 {
        // PSB PackBits uses 4-byte scanline lengths.
        let Some(cnt_bytes) = rows.checked_mul(channels).and_then(|v| v.checked_mul(4)) else {
            return Ok(None);
        };
        if cnt_bytes > (16 << 20) || p + cnt_bytes > max {
            return Ok(None);
        }
        let v = read_at(r, at + p, cnt_bytes as usize)?;
        let payload: u64 = v.as_chunks::<4>().0.iter().map(|s| be32(s, 0) as u64).sum();
        p = p.saturating_add(cnt_bytes).saturating_add(payload);
    } else {
        return Ok(None);
    }
    if p > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        p,
        "psb",
        "PSB 64 位段长与图像数据校验",
        Integrity::Verified,
        format!("{cols}x{rows} · {channels} 通道"),
    )))
}

pub(super) fn stl_ascii<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 48 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(512) as usize)?;
    if !head.starts_with(b"solid ") && !head.starts_with(b"solid\r") && !head.starts_with(b"solid\n") {
        return Ok(None);
    }
    let Ok(s) = std::str::from_utf8(&head) else {
        return Ok(None);
    };
    if !s.contains("facet normal") || !s.contains("outer loop") {
        return Ok(None);
    }
    let Some(end) = until(r, at + 16, at + max, b"endsolid", m)? else {
        return Ok(None);
    };
    // Extend to end of the `endsolid <name>` line.
    let mut len = end - at;
    let tail = read_at(r, at + len, (max - len).min(128) as usize)?;
    if let Some(nl) = tail.iter().position(|&c| c == b'\n') {
        len += nl as u64 + 1;
    } else {
        len += tail.len() as u64;
    }
    Ok(Some(make_hit(
        at,
        len,
        "stl",
        "ASCII STL 结构校验",
        Integrity::HeaderFooter,
        "3D 模型 (ASCII STL)",
    )))
}

pub(super) fn stl_binary<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 134 {
        return Ok(None);
    }
    let h = read_at(r, at, 134)?;
    if !binary_stl_plausible(&h) {
        return Ok(None);
    }
    let tris = u32le(&h, 80) as u64;
    let Some(total) = tris.checked_mul(50).and_then(|v| v.checked_add(84)) else {
        return Ok(None);
    };
    if total > max {
        return Ok(None);
    }
    // Sample last triangle as well to verify finite geometry.
    if tris > 1 {
        let last = read_at(r, at + total - 50, 50)?;
        for k in 0..12 {
            let f = f32::from_le_bytes(last[k * 4..k * 4 + 4].try_into().unwrap());
            if !f.is_finite() || f.abs() > 1.0e12 {
                return Ok(None);
            }
        }
    }
    Ok(Some(make_hit(
        at,
        total,
        "stl",
        "Binary STL 三角面片校验",
        Integrity::Verified,
        format!("{tris} 个三角面"),
    )))
}

pub(super) fn blend<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 36 {
        return Ok(None);
    }
    let h = read_at(r, at, 12)?;
    if &h[..7] != b"BLENDER"
        || !matches!(h[7], b'_' | b'-')
        || !matches!(h[8], b'v' | b'V')
        || !h[9..12].iter().all(|c| c.is_ascii_digit())
    {
        return Ok(None);
    }
    let ptr_sz = if h[7] == b'_' { 4usize } else { 8usize };
    let le = h[8] == b'v';
    let head_sz = (16 + ptr_sz) as u64;
    let mut pos = 12u64;
    let mut blocks = 0u64;
    let mut saw_dna = false;
    while pos + head_sz <= max && blocks < 500_000 {
        if blocks % 512 == 0 {
            m.check()?;
        }
        let bh = read_at(r, at + pos, head_sz as usize)?;
        let code = &bh[..4];
        if !code
            .iter()
            .all(|&c| c == 0 || c.is_ascii_alphanumeric() || c == b'_')
        {
            return Ok(None);
        }
        let sz = if le { u32le(&bh, 4) } else { be32(&bh, 4) } as u64;
        pos = pos.saturating_add(head_sz).saturating_add(sz);
        if pos > max {
            return Ok(None);
        }
        blocks += 1;
        if code == b"DNA1" {
            saw_dna = true;
        }
        if code == b"ENDB" {
            if !saw_dna && blocks < 2 {
                return Ok(None);
            }
            return Ok(Some(make_hit(
                at,
                pos,
                "blend",
                "Blender BHead 链至 ENDB",
                Integrity::Verified,
                format!("Blender {} · {blocks} 块", String::from_utf8_lossy(&h[9..12])),
            )));
        }
    }
    Ok(None)
}

pub(super) fn step<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 48 {
        return Ok(None);
    }
    let head = read_at(r, at, max.min(512) as usize)?;
    if !head.starts_with(b"ISO-10303-21;") {
        return Ok(None);
    }
    let Ok(s) = std::str::from_utf8(&head) else {
        return Ok(None);
    };
    if !s.contains("HEADER;") {
        return Ok(None);
    }
    let Some(end) = until(r, at + 13, at + max, b"END-ISO-10303-21;", m)? else {
        return Ok(None);
    };
    let mut len = end - at;
    if len < max {
        for c in read_at(r, at + len, (max - len).min(2) as usize)? {
            if matches!(c, b'\r' | b'\n') {
                len += 1;
            } else {
                break;
            }
        }
    }
    Ok(Some(make_hit(
        at,
        len,
        "step",
        "ISO 10303-21 STEP 结构校验",
        Integrity::HeaderFooter,
        "CAD STEP 3D 模型",
    )))
}
