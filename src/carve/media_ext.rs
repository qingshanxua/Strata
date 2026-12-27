//! Extended multimedia, transport stream, ebook and font structural carvers.
use super::*;

fn u64le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn be16(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes([b[i], b[i + 1]])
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

/// Fast SFNT header invariant precheck (`ttf` / `otf`) to avoid false positives on `\0\x01\0\0`.
pub(super) fn sfnt_plausible(b: &[u8]) -> bool {
    if b.len() < 12 {
        return false;
    }
    if !matches!(&b[..4], b"\x00\x01\x00\x00" | b"OTTO") {
        return false;
    }
    let num_tables = be16(b, 4);
    if !(4..=64).contains(&num_tables) {
        return false;
    }
    let max_pow2 = 1u16 << (15 - num_tables.leading_zeros());
    let expected_search = max_pow2 * 16;
    let expected_sel = max_pow2.trailing_zeros() as u16;
    let expected_shift = num_tables * 16 - expected_search;
    be16(b, 6) == expected_search && be16(b, 8) == expected_sel && be16(b, 10) == expected_shift
}

pub(super) fn sfnt<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 76 {
        return Ok(None);
    }
    let h = read_at(r, at, 12)?;
    if !sfnt_plausible(&h) {
        return Ok(None);
    }
    let is_otf = &h[..4] == b"OTTO";
    let num_tables = be16(&h, 4) as usize;
    let dir_end = 12 + num_tables * 16;
    if dir_end as u64 > max {
        return Ok(None);
    }
    let dir = read_at(r, at + 12, num_tables * 16)?;
    let mut high = dir_end as u64;
    let mut has_head = false;
    let mut has_cmap = false;
    let mut has_outline = false;
    for entry in dir.as_chunks::<16>().0 {
        let tag = &entry[..4];
        if !tag.iter().all(|&c| (0x20..=0x7e).contains(&c)) {
            return Ok(None);
        }
        let off = be32(entry, 8) as u64;
        let len = be32(entry, 12) as u64;
        if off < dir_end as u64 || len == 0 || off.saturating_add(len) > max {
            return Ok(None);
        }
        let aligned = off.saturating_add(len).next_multiple_of(4).min(max);
        high = high.max(aligned);
        match tag {
            b"head" => has_head = true,
            b"cmap" => has_cmap = true,
            b"glyf" if !is_otf => has_outline = true,
            b"CFF " | b"CFF2" if is_otf => has_outline = true,
            _ => {}
        }
    }
    if !has_head || !has_cmap || !has_outline {
        return Ok(None);
    }
    let ext = if is_otf { "otf" } else { "ttf" };
    Ok(Some(make_hit(
        at,
        high,
        ext,
        "SFNT 表目录与偏移校验",
        Integrity::Verified,
        format!("{num_tables} 张字体表"),
    )))
}

pub(super) fn woff2<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 48 {
        return Ok(None);
    }
    let h = read_at(r, at, 48)?;
    if &h[..4] != b"wOF2" {
        return Ok(None);
    }
    let flavor = &h[4..8];
    if !matches!(flavor, b"\x00\x01\x00\x00" | b"OTTO" | b"true" | b"ttcf") {
        return Ok(None);
    }
    let len = be32(&h, 8) as u64;
    let num_tables = be16(&h, 12);
    let reserved = be16(&h, 14);
    let sfnt_sz = be32(&h, 16) as u64;
    if reserved != 0 || num_tables == 0 || len < 48 || len > max || sfnt_sz < 48 {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        len,
        "woff2",
        "WOFF2 头与长度字段校验",
        Integrity::Verified,
        format!("{num_tables} 张表 · WOFF2"),
    )))
}

/// Fast precheck for MPEG-TS (188-byte sync) or M2TS (192-byte sync).
pub(super) fn ts_plausible(b: &[u8], stride: usize, sync_off: usize) -> bool {
    b.len() >= stride * 5 + sync_off
        && (0..5).all(|i| b[i * stride + sync_off] == 0x47 && (b[i * stride + sync_off + 1] & 0x80) == 0)
}

pub(super) fn transport_stream<R: Read + Seek>(
    r: &mut R,
    at: u64,
    max: u64,
    m2ts: bool,
    m: &Meter,
) -> Result<Option<Hit>> {
    let stride = if m2ts { 192usize } else { 188usize };
    let sync_off = if m2ts { 4usize } else { 0usize };
    if max < (stride * 12) as u64 {
        return Ok(None);
    }
    let mut packets = 0u64;
    let mut pos = 0u64;
    let chunk_pkts = 1024usize;
    let mut buf = vec![0u8; stride * chunk_pkts];
    while pos + stride as u64 <= max && packets < 2_000_000 {
        m.check()?;
        let avail = ((max - pos) as usize / stride).min(chunk_pkts);
        let bytes = avail * stride;
        r.seek(SeekFrom::Start(at + pos))?;
        r.read_exact(&mut buf[..bytes])?;
        let mut broke = false;
        for i in 0..avail {
            let pkt = &buf[i * stride..(i + 1) * stride];
            if pkt[sync_off] != 0x47
                || (pkt[sync_off + 1] & 0x80) != 0
                || ((pkt[sync_off + 3] >> 4) & 3) == 0
            {
                broke = true;
                break;
            }
            packets += 1;
            pos += stride as u64;
        }
        if broke {
            break;
        }
    }
    if packets < 12 {
        return Ok(None);
    }
    let ext = if m2ts { "m2ts" } else { "ts" };
    Ok(Some(make_hit(
        at,
        pos,
        ext,
        "连续传输流同步包校验",
        Integrity::HeaderFooter,
        format!("{packets} 个 {stride}B 同步包"),
    )))
}

const ASF_HEADER_GUID: [u8; 16] = [
    0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce,
    0x6c,
];
const ASF_FILE_PROPS_GUID: [u8; 16] = [
    0xa1, 0xdc, 0xab, 0x8c, 0x47, 0xa9, 0xcf, 0x11, 0x8e, 0xe4, 0x00, 0xc0, 0x0c, 0x20, 0x53,
    0x65,
];
const ASF_STREAM_PROPS_GUID: [u8; 16] = [
    0x91, 0x07, 0xdc, 0xb7, 0xb7, 0xa9, 0xcf, 0x11, 0x8e, 0xe6, 0x00, 0xc0, 0x0c, 0x20, 0x53,
    0x65,
];
const ASF_VIDEO_MEDIA_GUID: [u8; 16] = [
    0xc0, 0xef, 0x19, 0xbc, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44,
    0x2b,
];
const ASF_AUDIO_MEDIA_GUID: [u8; 16] = [
    0x40, 0x9e, 0x69, 0xf8, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44,
    0x2b,
];

pub(super) fn asf<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 50 {
        return Ok(None);
    }
    let h = read_at(r, at, 30)?;
    if h[..16] != ASF_HEADER_GUID || h[28] != 0x01 || h[29] != 0x02 {
        return Ok(None);
    }
    let hdr_sz = u64le(&h, 16);
    let obj_count = u32le(&h, 24);
    if hdr_sz < 30 || hdr_sz > (4 << 20) || hdr_sz > max || obj_count == 0 || obj_count > 1024 {
        return Ok(None);
    }
    let hdr = read_at(r, at, hdr_sz as usize)?;
    let mut p = 30usize;
    let mut file_size = None;
    let mut has_video = false;
    let mut has_audio = false;
    for _ in 0..obj_count {
        if p + 24 > hdr.len() {
            return Ok(None);
        }
        let guid = &hdr[p..p + 16];
        let osz = u64le(&hdr, p + 16) as usize;
        if osz < 24 || p + osz > hdr.len() {
            return Ok(None);
        }
        if guid == ASF_FILE_PROPS_GUID && osz >= 56 {
            file_size = Some(u64le(&hdr, p + 40));
        } else if guid == ASF_STREAM_PROPS_GUID && osz >= 40 {
            let stype = &hdr[p + 24..p + 40];
            if stype == ASF_VIDEO_MEDIA_GUID {
                has_video = true;
            } else if stype == ASF_AUDIO_MEDIA_GUID {
                has_audio = true;
            }
        }
        p += osz;
    }
    let Some(total) = file_size else {
        return Ok(None);
    };
    if total < hdr_sz || total > max {
        return Ok(None);
    }
    let ext = if has_video {
        "wmv"
    } else if has_audio {
        "wma"
    } else {
        "asf"
    };
    Ok(Some(make_hit(
        at,
        total,
        ext,
        "ASF 对象头与文件长度校验",
        Integrity::Verified,
        format!("Windows Media ({})", ext.to_ascii_uppercase()),
    )))
}

pub(super) fn midi<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 22 {
        return Ok(None);
    }
    let h = read_at(r, at, 14)?;
    if &h[..8] != b"MThd\x00\x00\x00\x06" {
        return Ok(None);
    }
    let fmt = be16(&h, 8);
    let tracks = be16(&h, 10);
    let division = be16(&h, 12);
    if fmt > 2 || tracks == 0 || tracks > 256 || division == 0 {
        return Ok(None);
    }
    let mut pos = 14u64;
    for _ in 0..tracks {
        m.check()?;
        if pos + 8 > max {
            return Ok(None);
        }
        let th = read_at(r, at + pos, 8)?;
        if &th[..4] != b"MTrk" {
            return Ok(None);
        }
        let len = be32(&th, 4) as u64;
        pos = pos.saturating_add(8).saturating_add(len);
        if pos > max {
            return Ok(None);
        }
    }
    Ok(Some(make_hit(
        at,
        pos,
        "mid",
        "MIDI 音轨链精确校验",
        Integrity::Verified,
        format!("格式 {fmt} · {tracks} 音轨"),
    )))
}

pub(super) fn ape<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 76 {
        return Ok(None);
    }
    let h = read_at(r, at, 76)?;
    if &h[..4] != b"MAC " {
        return Ok(None);
    }
    let ver = u16le(&h, 4);
    if !(3980..=4500).contains(&ver) {
        return Ok(None);
    }
    let desc_bytes = u32le(&h, 8) as u64;
    let hdr_bytes = u32le(&h, 12) as u64;
    let seek_bytes = u32le(&h, 16) as u64;
    let wav_hdr = u32le(&h, 20) as u64;
    let audio_bytes = u32le(&h, 24) as u64;
    let audio_hi = u32le(&h, 28) as u64;
    let wav_tail = u32le(&h, 32) as u64;
    if desc_bytes < 52 || desc_bytes > 4096 || hdr_bytes < 24 || hdr_bytes > 4096 {
        return Ok(None);
    }
    let audio = audio_bytes | (audio_hi << 32);
    if audio == 0 {
        return Ok(None);
    }
    let Some(total) = desc_bytes
        .checked_add(hdr_bytes)
        .and_then(|v| v.checked_add(seek_bytes))
        .and_then(|v| v.checked_add(wav_hdr))
        .and_then(|v| v.checked_add(audio))
        .and_then(|v| v.checked_add(wav_tail))
    else {
        return Ok(None);
    };
    if total > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        total,
        "ape",
        "Monkey's Audio 描述符精确长度",
        Integrity::Verified,
        format!("APE v{}.{:02}", ver / 1000, (ver % 1000) / 10),
    )))
}

pub(super) fn wv<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 32 {
        return Ok(None);
    }
    let mut pos = 0u64;
    let mut blocks = 0u32;
    let mut total_samples = 0u32;
    let mut seen_samples = 0u64;
    while pos + 32 <= max && blocks < 1_000_000 {
        if blocks % 256 == 0 {
            m.check()?;
        }
        let h = read_at(r, at + pos, 32)?;
        if &h[..4] != b"wvpk" {
            break;
        }
        let bsize = u32le(&h, 4) as u64;
        let ver = u16le(&h, 8);
        if bsize < 24 || !(0x0402..=0x0410).contains(&ver) {
            if blocks == 0 {
                return Ok(None);
            }
            break;
        }
        let next = pos.saturating_add(8).saturating_add(bsize);
        if next > max {
            if blocks == 0 {
                return Ok(None);
            }
            break;
        }
        let tot = u32le(&h, 12);
        let idx = u32le(&h, 16);
        let nsamp = u32le(&h, 20);
        if blocks == 0 {
            if idx != 0 {
                return Ok(None);
            }
            total_samples = tot;
        }
        pos = next;
        blocks += 1;
        seen_samples = seen_samples.max(idx as u64 + nsamp as u64);
        if total_samples != u32::MAX && seen_samples >= total_samples as u64 {
            break;
        }
    }
    if blocks == 0 {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        pos,
        "wv",
        "WavPack 帧链校验",
        Integrity::Verified,
        format!("{blocks} 个 WavPack 块"),
    )))
}

/// PalmDB MOBI / AZW3 anchored from `BOOKMOBI` at offset 60.
pub(super) fn mobi<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 100 {
        return Ok(None);
    }
    let h = read_at(r, at, 86)?;
    if &h[60..68] != b"BOOKMOBI" {
        return Ok(None);
    }
    let num_recs = be16(&h, 76) as usize;
    if !(2..=65535).contains(&num_recs) {
        return Ok(None);
    }
    let tab_end = 78 + num_recs * 8;
    if tab_end as u64 > max {
        return Ok(None);
    }
    let tab = read_at(r, at + 78, num_recs * 8)?;
    let mut prev = tab_end as u64;
    let mut offsets = Vec::with_capacity(num_recs);
    for row in tab.as_chunks::<8>().0 {
        let off = be32(row, 0) as u64;
        if off < prev || off >= max {
            return Ok(None);
        }
        offsets.push(off);
        prev = off;
    }
    // Record 0 must contain a MOBI header at offset +16.
    let rec0 = offsets[0];
    if rec0 + 40 > max {
        return Ok(None);
    }
    let mhdr = read_at(r, at + rec0, 40)?;
    if &mhdr[16..20] != b"MOBI" {
        return Ok(None);
    }
    let mobi_ver = be32(&mhdr, 36);
    let is_azw3 = mobi_ver >= 8;
    // Estimate final record length (bound by max; check trailing FLIS/FCIS/EOF or average record size).
    let last_off = *offsets.last().unwrap();
    let tail_est = if offsets.len() >= 2 {
        let avg = ((last_off - rec0) / (offsets.len() as u64 - 1)).clamp(16, 65536);
        (last_off + avg).min(max)
    } else {
        (last_off + 4096).min(max)
    };
    let ext = if is_azw3 { "azw3" } else { "mobi" };
    Ok(Some(make_hit(
        at,
        tail_est,
        ext,
        "PalmDB 记录表与 MOBI 头校验",
        Integrity::Estimated,
        format!("{num_recs} 条记录 · MOBI v{mobi_ver}"),
    )))
}

pub(super) fn djvu<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 16 {
        return Ok(None);
    }
    let h = read_at(r, at, 16)?;
    if &h[..8] != b"AT&TFORM" {
        return Ok(None);
    }
    if !matches!(&h[12..16], b"DJVU" | b"DJVM" | b"PM44" | b"BM44" | b"THUM") {
        return Ok(None);
    }
    let len = 12 + be32(&h, 8) as u64;
    if len < 16 || len > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        len,
        "djvu",
        "DjVu IFF 容器长度校验",
        Integrity::Verified,
        format!("DjVu ({})", String::from_utf8_lossy(&h[12..16])),
    )))
}

pub(super) fn chm<R: Read + Seek>(r: &mut R, at: u64, max: u64) -> Result<Option<Hit>> {
    if max < 96 {
        return Ok(None);
    }
    let h = read_at(r, at, 96)?;
    if &h[..4] != b"ITSF" {
        return Ok(None);
    }
    let ver = u32le(&h, 4);
    let hdr_len = u32le(&h, 8) as u64;
    if !matches!(ver, 2 | 3) || hdr_len < 84 || hdr_len > 256 || hdr_len > max {
        return Ok(None);
    }
    // Header section table at offset 40: (sec0_off, sec0_len, sec1_off, sec1_len) each u64le.
    let s0_off = u64le(&h, 40);
    let s0_len = u64le(&h, 48);
    let s1_off = u64le(&h, 56);
    let s1_len = u64le(&h, 64);
    if s0_off < hdr_len || s1_off < hdr_len || s0_len < 24 || s1_len < 84 {
        return Ok(None);
    }
    let mut high = s0_off.saturating_add(s0_len).max(s1_off.saturating_add(s1_len));
    // Section 0 contains total file length at +8 (u64le).
    if s0_off + 24 <= max {
        let s0 = read_at(r, at + s0_off, 24)?;
        let declared = u64le(&s0, 8);
        if declared >= high && declared <= max {
            high = declared;
        }
    }
    // Validate ITSP directory signature at section 1 start.
    if s1_off + 4 <= max && read_at(r, at + s1_off, 4)? != b"ITSP" {
        return Ok(None);
    }
    if high > max {
        return Ok(None);
    }
    Ok(Some(make_hit(
        at,
        high,
        "chm",
        "ITSF/ITSP 帮助文档头校验",
        Integrity::Verified,
        format!("CHM v{ver}"),
    )))
}
