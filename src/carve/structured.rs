//! Structural file carving. A malformed candidate is a miss, while actual I/O
//! errors and cancellation are propagated. Never execute, unzip or render macros.
use super::*;
use std::{collections::HashSet, io::Cursor};
const MAX_READ: u64 = 16 << 20;
struct Window<'a, R> {
    inner: &'a mut R,
    origin: u64,
    len: u64,
    left: u64,
    calls: u32,
    error: Option<anyhow::Error>,
    meter: &'a Meter,
}
impl<R: Read + Seek> Window<'_, R> {
    fn bytes(&mut self, offset: u64, n: usize) -> Option<Vec<u8>> {
        self.left = self.left.checked_sub(n as u64)?;
        self.calls = self.calls.checked_sub(1)?;
        if n > 2 << 20 || offset.checked_add(n as u64)? > self.len || self.error.is_some() {
            return None;
        }
        let start = self.origin.checked_add(offset)?;
        match self
            .meter
            .check()
            .and_then(|_| read_at(self.inner, start, n))
        {
            Ok(d) => Some(d),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }
}
struct Parsed {
    kind: &'static str,
    len: u64,
    summary: String,
}
fn found(kind: &'static str, len: u64) -> Option<Parsed> {
    Some(Parsed {
        kind,
        len,
        summary: String::new(),
    })
}
fn probe<R: Read + Seek>(
    r: &mut R,
    kind: &str,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Parsed>> {
    let mut b = Window {
        inner: r,
        origin: at,
        len: max,
        left: MAX_READ,
        calls: 32768,
        error: None,
        meter: m,
    };
    let result = match kind {
        "ole" => compound(&mut b, None),
        "tif" => tiff(&mut b, "tif"),
        "orf" => tiff(&mut b, "orf"),
        "rw2" => tiff(&mut b, "rw2"),
        "raf" => raf(&mut b),
        "mkv" => ebml(&mut b),
        "tar" => tar(&mut b),
        "rar5" => rar(&mut b),
        _ => None,
    };
    if let Some(e) = b.error {
        return Err(e);
    }
    m.check()?;
    Ok(result.filter(|v| v.len > 0 && v.len <= max))
}
pub(super) fn hit<R: Read + Seek>(
    r: &mut R,
    kind: &str,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    let (label, integrity) = match kind {
        "tif" | "orf" | "rw2" => ("图像目录与 RAW 标签估算", Integrity::Estimated),
        "raf" => ("Fuji RAF 偏移表校验", Integrity::Verified),
        "ole" => ("按分配链估算", Integrity::Verified),
        "tar" => ("目录校验与双空块", Integrity::Verified),
        "rar5" => ("块头校验", Integrity::Verified),
        "mkv" => ("有限长区段", Integrity::Verified),
        _ => ("结构匹配", Integrity::HeaderFooter),
    };
    Ok(probe(r, kind, at, max, m)?.map(|p| Hit {
        start: at,
        len: p.len,
        ext: p.kind.to_owned(),
        confidence: label.to_owned(),
        integrity,
        detail: if matches!(
            p.kind,
            "cr2" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raf" | "pef"
        ) {
            format!("相机 RAW ({})", p.kind.to_ascii_uppercase())
        } else {
            String::new()
        },
    }))
}
pub(crate) fn ole_summary(data: &[u8]) -> Option<(&'static str, String)> {
    let v = probe(
        &mut Cursor::new(data),
        "ole",
        0,
        data.len() as u64,
        &Meter::default(),
    )
    .ok()??;
    Some((
        v.kind,
        format!(
            "复合文档  ·  {}\n以下仅列出可验证的存储流，未执行宏。\n\n{}",
            v.kind.to_ascii_uppercase(),
            v.summary
        ),
    ))
}
macro_rules! require {
    ($condition:expr) => {
        if !($condition) {
            return None;
        }
    };
}

fn vint(data: &[u8], p: &mut usize, marker: bool) -> Option<u64> {
    let byte = *data.get(*p)?;
    let n = byte.leading_zeros() as usize + 1;
    require!(n <= if marker { 4 } else { 8 });
    let mut v = if marker {
        byte
    } else {
        byte & ((0x80_u8 >> (n - 1)) - 1)
    } as u64;
    let end = p.checked_add(n)?;
    for b in data.get(*p + 1..end)? {
        v = v * 256 + *b as u64
    }
    *p = end;
    require!(marker || v != (1u64 << (7 * n)) - 1);
    Some(v)
}
fn element<R: Read + Seek>(r: &mut Window<'_, R>, at: u64, limit: u64) -> Option<(u64, u64, u64)> {
    let t = r.bytes(at, limit.checked_sub(at)?.min(12) as usize)?;
    let mut p = 0;
    let id = vint(&t, &mut p, true)?;
    let n = vint(&t, &mut p, false)?;
    let begin = at.checked_add(p as u64)?;
    let end = begin.checked_add(n)?;
    require!(end <= limit);
    Some((id, begin, end))
}
fn ebml<R: Read + Seek>(r: &mut Window<'_, R>) -> Option<Parsed> {
    let (header, mut p, end) = element(r, 0, r.len)?;
    require!(header == 0x1a45dfa3 && end <= 65536);
    let mut ext = None;
    while p < end {
        let (id, start, next) = element(r, p, end)?;
        if id == 0x4282 {
            require!(ext.is_none() && next - start <= 8);
            ext = Some(match r.bytes(start, (next - start) as usize)?.as_slice() {
                b"webm" => "webm",
                b"matroska" => "mkv",
                _ => return None,
            });
        }
        p = next;
    }
    let (id, mut at, last) = element(r, p, r.len)?;
    require!(id == 0x18538067 && last > at);
    let mut flags = 0;
    while at < last {
        let (id, start, next) = element(r, at, last)?;
        if next > start {
            flags |= match id {
                0x1549a966 => 1,
                0x1654ae6b => 2,
                0x1f43b675 => 4,
                _ => 0,
            };
        }
        at = next;
    }
    require!(flags == 7);
    found(ext?, last)
}
fn octal(data: &[u8]) -> Option<u64> {
    let n = std::str::from_utf8(data).ok()?.trim_matches([' ', '\0']);
    require!(!n.is_empty() && n.bytes().all(|b| matches!(b, b'0'..=b'7')));
    u64::from_str_radix(n, 8).ok()
}
fn tar<R: Read + Seek>(r: &mut Window<'_, R>) -> Option<Parsed> {
    let mut pos = 0;
    loop {
        let h = r.bytes(pos, 512)?;
        if h.iter().all(|&v| v == 0) {
            require!(pos > 0 && r.bytes(pos + 512, 512)?.iter().all(|&b| b == 0));
            return found("tar", pos + 1024);
        }
        require!(
            &h[257..262] == b"ustar"
                && matches!(h[262], 0 | 32)
                && h[0] != 0
                && !matches!(h[156], b'S' | b'M' | b'V')
        );
        let sum = h
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    *c as u64
                }
            })
            .sum::<u64>();
        require!(sum == octal(&h[148..156])?);
        let n = octal(&h[124..136])?;
        pos = pos.checked_add(512 + n.div_ceil(512) * 512)?;
        require!(pos <= r.len);
    }
}
fn varint(h: &[u8], offset: &mut usize, max: usize) -> Option<u64> {
    let mut value = 0;
    for i in 0..max {
        let c = *h.get(*offset)?;
        *offset += 1;
        require!(i < 9 || c <= 1);
        value |= ((c & 127) as u64) << (i * 7);
        if c & 128 == 0 {
            return Some(value);
        }
    }
    None
}
fn rar<R: Read + Seek>(r: &mut Window<'_, R>) -> Option<Parsed> {
    require!(r.bytes(0, 8)? == b"Rar!\x1a\x07\x01\x00");
    let mut pos = 8;
    let mut main = false;
    let mut file = false;
    loop {
        let prefix = r.bytes(pos, 7)?;
        let mut p = 4;
        let n = varint(&prefix, &mut p, 3)? as usize;
        require!((2..=0x1f_fff8).contains(&n));
        let head = r.bytes(pos, n + p)?;
        require!(crc32fast::hash(&head[4..]) == u32le(&head, 0));
        let typ = varint(&head, &mut p, 10)?;
        let flags = varint(&head, &mut p, 10)?;
        require!(flags & 0x18 == 0);
        let extra = if flags & 1 != 0 {
            varint(&head, &mut p, 10)?
        } else {
            0
        };
        let size = if flags & 2 != 0 {
            varint(&head, &mut p, 10)?
        } else {
            0
        };
        require!(extra <= (head.len() - p) as u64);
        pos = pos.checked_add(head.len() as u64)?.checked_add(size)?;
        require!(pos <= r.len);
        match typ {
            1 if !main => {
                require!(varint(&head, &mut p, 10)? & 1 == 0);
                main = true;
            }
            2 if main => file = true,
            3 if main => (),
            5 if main && file => {
                require!(varint(&head, &mut p, 10)? & 1 == 0);
                return found("rar", pos);
            }
            _ => return None,
        }
    }
}

// Microsoft MS-CFB v3/v4. Directory entries refer to FAT or mini-FAT
// chains. Count every link, reject overlaps, and keep the highest used sector.
const END: u32 = 0xffff_fffe;
const FREE: u32 = 0xffff_ffff;
fn chain(
    fat: &[u32],
    seen: &mut [u8],
    first: u32,
    expected: Option<u64>,
    bound: usize,
) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    let mut cur = first;
    while cur != END {
        let i = cur as usize;
        require!(out.len() < bound && *seen.get(i)? == 0);
        seen[i] = 1;
        out.push(cur);
        cur = *fat.get(i)?;
    }
    require!(expected.is_none_or(|n| n == out.len() as u64));
    Some(out)
}
fn words(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
    data.as_chunks::<4>().0.iter().map(|v| u32le(v, 0))
}
struct Capture<'a> {
    key: &'a str,
    data: Option<Vec<u8>>,
}
/// Extract exactly one named top-level stream from a fully validated
/// compound file. The file and its references remain entirely in memory.
pub(crate) fn stream(data: &[u8], key: &str) -> Option<Vec<u8>> {
    let mut capture = Capture { key, data: None };
    let m = Meter::default();
    let mut c = Cursor::new(data);
    let mut window = Window {
        inner: &mut c,
        origin: 0,
        len: data.len() as u64,
        left: 24 << 20,
        calls: 65536,
        error: None,
        meter: &m,
    };
    let p = compound(&mut window, Some(&mut capture))?;
    require!(p.len <= window.len);
    capture.data
}
fn compound<R: Read + Seek>(
    r: &mut Window<'_, R>,
    mut request: Option<&mut Capture<'_>>,
) -> Option<Parsed> {
    let header = r.bytes(0, 512)?;
    require!(
        header[..8] == [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]
            && header[8..24].iter().all(|c| *c == 0)
            && u16le(&header, 28) == 0xfffe
    );
    let v = u16le(&header, 26);
    let shift = u16le(&header, 30);
    require!(
        matches!((v, shift), (3, 9) | (4, 12))
            && u16le(&header, 32) == 6
            && u32le(&header, 56) == 4096
    );
    let ss = 1usize << shift;
    let count = r.len.checked_div(ss as u64)?.checked_sub(1)?;
    let fat_count = u32le(&header, 44) as usize;
    let dif_count = u32le(&header, 72) as usize;
    require!(
        fat_count > 0 && fat_count * ss <= 8 << 20 && fat_count as u64 <= count && dif_count <= 256
    );
    let mut sectors = Vec::new();
    let mut dif = Vec::new();
    for ptr in words(&header[76..]) {
        if ptr != FREE {
            sectors.push(ptr)
        }
    }
    let mut cursor = u32le(&header, 68);
    for _ in 0..dif_count {
        require!((cursor as u64) < count && !dif.contains(&cursor));
        dif.push(cursor);
        let d = r.bytes((cursor as u64 + 1) * ss as u64, ss)?;
        sectors.extend(words(&d[..ss - 4]).filter(|x| *x != FREE));
        cursor = u32le(&d, ss - 4);
    }
    require!(cursor == END && sectors.len() == fat_count);
    let mut fat = Vec::with_capacity(fat_count * ss / 4);
    let mut seen = vec![0; fat_count * ss / 4];
    for &ptr in &sectors {
        require!((ptr as u64) < count && *seen.get(ptr as usize)? == 0);
        seen[ptr as usize] = 1;
        fat.extend(words(&r.bytes((ptr as u64 + 1) * ss as u64, ss)?));
    }
    for &ptr in &sectors {
        require!(*fat.get(ptr as usize)? == 0xffff_fffd)
    }
    for ptr in dif {
        require!(*fat.get(ptr as usize)? == 0xffff_fffc && seen[ptr as usize] == 0);
        seen[ptr as usize] = 1;
    }
    let dirs = chain(
        &fat,
        &mut seen,
        u32le(&header, 48),
        (v == 4).then_some(u32le(&header, 40) as u64),
        4 * 1024 * 1024 / ss,
    )?;
    let mut directory = Vec::new();
    for ptr in dirs {
        directory.extend(r.bytes((ptr as u64 + 1) * ss as u64, ss)?)
    }
    let mini_n = u32le(&header, 64) as u64;
    let mini_blocks = chain(
        &fat,
        &mut seen,
        u32le(&header, 60),
        Some(mini_n),
        2 * 1024 * 1024 / ss,
    )?;
    let mut mini = Vec::new();
    for ptr in mini_blocks {
        mini.extend(words(&r.bytes((ptr as u64 + 1) * ss as u64, ss)?))
    }
    let mut taken = vec![0; mini.len()];
    let mut root = Vec::new();
    let mut limit = 0;
    let mut summary = String::new();
    let mut nodes = vec![(0u32, 0u16)];
    let mut visited = HashSet::new();
    let mut kinds = HashSet::new();
    let mut num = 0;
    while let Some((id, depth)) = nodes.pop() {
        require!(visited.insert(id) && depth < 64);
        let off = id as usize * 128;
        let row = directory.get(off..off + 128)?;
        let chars = u16le(row, 64) as usize;
        require!(
            (4..=64).contains(&chars) && chars.is_multiple_of(2) && u16le(row, chars - 2) == 0
        );
        let name = String::from_utf16(
            &row[..chars - 2]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|z| u16le(z, 0))
                .collect::<Vec<_>>(),
        )
        .ok()?;
        require!(!name.contains('\0'));
        let ty = row[66];
        require!(if id == 0 {
            ty == 5 && name == "Root Entry"
        } else {
            matches!(ty, 1 | 2)
        });
        for i in [68, 72, 76] {
            let next = u32le(row, i);
            if next != FREE {
                require!((id != 0 || i == 76) && (i != 76 || ty != 2));
                nodes.push((next, depth + u16::from(i == 76)));
            }
        }
        if ty == 1 {
            continue;
        }
        let size = if v == 3 {
            u32le(row, 120) as u64
        } else {
            u64::from_le_bytes(row[120..128].try_into().ok()?)
        };
        require!(size <= r.len);
        let first = u32le(row, 116);
        let pick = depth == 1 && request.as_ref().is_some_and(|v| v.key == name);
        if request.is_some()
            && depth == 1
            && matches!(
                name.as_str(),
                "EncryptionInfo" | "EncryptedPackage" | "EncryptedSummary"
            )
        {
            return None;
        }
        if pick {
            require!(size <= 8 << 20)
        }
        let mut bytes_out = Vec::new();
        if id == 0 || size >= 4096 {
            let runs = chain(
                &fat,
                &mut seen,
                first,
                Some(size.div_ceil(ss as u64)),
                fat.len(),
            )?;
            if id == 0 {
                limit = size.div_ceil(64);
                root = runs;
                continue;
            }
            if pick {
                for id in runs {
                    bytes_out.extend(r.bytes((id as u64 + 1) * ss as u64, ss)?)
                }
            }
        } else {
            let runs = chain(&mini, &mut taken, first, Some(size.div_ceil(64)), 64)?;
            for id in runs {
                require!((id as u64) < limit);
                if pick {
                    let at = id as usize * 64;
                    let block = *root.get(at / ss)?;
                    bytes_out
                        .extend(r.bytes((block as u64 + 1) * ss as u64 + (at % ss) as u64, 64)?)
                }
            }
        }
        if pick {
            let cap = request.as_mut()?;
            require!(cap.data.is_none() && bytes_out.len() as u64 >= size);
            bytes_out.truncate(size as usize);
            cap.data = Some(bytes_out);
        }
        if depth == 1 {
            match name.as_str() {
                "WordDocument" => {
                    kinds.insert("doc");
                }
                "Workbook" | "Book" => {
                    kinds.insert("xls");
                }
                "PowerPoint Document" => {
                    kinds.insert("ppt");
                }
                "VisioDocument" => {
                    kinds.insert("vsd");
                }
                _ => (),
            }
        }
        num += 1;
        if num <= 250 {
            let text = name.chars().filter(|c| !c.is_control()).collect::<String>();
            summary.push_str(&format!(
                "{}{}    {}\n",
                "  ".repeat(depth.saturating_sub(1) as usize),
                text,
                bytes(size)
            ));
        }
    }
    require!(num > 0);
    let last = fat.iter().rposition(|i| *i != FREE)?;
    let len = (last as u64 + 2) * ss as u64;
    require!(len <= r.len && fat.iter().zip(&seen).all(|(x, v)| *x == FREE || *v != 0));
    let kind = if kinds.len() == 1 {
        *kinds.iter().next()?
    } else {
        "ole"
    };
    if num > 250 {
        summary.push_str("仅列出前 250 项\n")
    }
    Some(Parsed { kind, len, summary })
}

fn raf<R: Read + Seek>(r: &mut Window<'_, R>) -> Option<Parsed> {
    let h = r.bytes(0, 112)?;
    require!(&h[..16] == b"FUJIFILMCCD-RAW ");
    let mut high = 112u64;
    let mut valid_section = false;
    for pair in [(84usize, 88usize), (92, 96), (100, 104)] {
        let off = be32(&h, pair.0) as u64;
        let len = be32(&h, pair.1) as u64;
        if len > 0 {
            let end = off.checked_add(len)?;
            require!(off >= 84 && end <= r.len);
            high = high.max(end);
            valid_section = true;
        }
    }
    require!(valid_section);
    found("raf", high)
}

fn tiff<R: Read + Seek>(r: &mut Window<'_, R>, forced_kind: &'static str) -> Option<Parsed> {
    let b = r.bytes(0, 16)?;
    let (le, is_cr2, is_orf, is_rw2) = match &b[..4] {
        b"II\x2a\0" if forced_kind == "tif" => (true, &b[8..12] == b"CR\x02\0", false, false),
        b"MM\0\x2a" if forced_kind == "tif" => (false, false, false, false),
        b"IIRO" | b"IIRS" if forced_kind == "orf" => (true, false, true, false),
        b"II\x55\0" if forced_kind == "rw2" => (true, false, false, true),
        _ => return None,
    };
    let word = |d: &[u8], p: usize| {
        if le {
            u16le(d, p)
        } else {
            u16::from_be_bytes([d[p], d[p + 1]])
        }
    };
    let long = |d: &[u8], p: usize| if le { u32le(d, p) } else { be32(d, p) };
    let mut dirs = vec![long(&b, 4)];
    if is_cr2 {
        let raw_ifd = long(&b, 12);
        if raw_ifd >= 16 {
            dirs.push(raw_ifd);
        }
    }
    let mut seen = HashSet::new();
    let mut high = if is_cr2 { 16u64 } else { 8u64 };
    let mut image = false;
    let mut is_dng = false;
    let mut raw_hints = false;
    let mut make = String::new();
    while let Some(off) = dirs.pop() {
        require!(off >= 8 && off % 2 == 0 && seen.len() < 256 && seen.insert(off));
        let p = off as u64;
        let n = word(&r.bytes(p, 2)?, 0) as usize;
        require!((1..=4096).contains(&n));
        let d = r.bytes(p + 2, n * 12 + 4)?;
        high = high.max(p + 2 + d.len() as u64);
        let next = long(&d, n * 12);
        if next != 0 {
            dirs.push(next)
        }
        let mut width = 0u32;
        let mut height = 0u32;
        let mut offsets = Vec::new();
        let mut sizes = Vec::new();
        let mut tiles = None;
        let mut jpeg_off = 0u64;
        let mut jpeg_len = 0u64;
        for entry in d[..n * 12].as_chunks::<12>().0 {
            let tag = word(entry, 0);
            let typ = word(entry, 2);
            let count = long(entry, 4) as u64;
            let unit = match typ {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 | 13 => 4,
                5 | 10 | 12 => 8,
                _ => return None,
            };
            let total = count.checked_mul(unit)?;
            let at = long(entry, 8) as u64;
            if total > 4 {
                require!(at >= 8 && at.checked_add(total)? <= r.len);
                high = high.max(at + total);
            }
            if tag == 50706 {
                is_dng = true;
                raw_hints = true;
                continue;
            }
            if tag == 271 && typ == 2 && count > 0 && count <= 128 && make.is_empty() {
                let raw_make = if total <= 4 {
                    entry[8..8 + total as usize].to_vec()
                } else {
                    r.bytes(at, total as usize)?
                };
                make = String::from_utf8_lossy(
                    raw_make.split(|&c| c == 0).next().unwrap_or_default(),
                )
                .to_ascii_uppercase();
                continue;
            }
            if matches!(tag, 33421 | 33422 | 50714 | 50721 | 50931) {
                raw_hints = true;
                continue;
            }
            if is_rw2 && tag == 0x002e && total > 4 {
                // Panasonic JpgFromRaw embedded preview.
                image = true;
                continue;
            }
            if tag == 259 && count == 1 && matches!(typ, 3 | 4) {
                let comp = if typ == 3 {
                    word(entry, 8) as u32
                } else {
                    long(entry, 8)
                };
                if matches!(comp, 32767 | 34713 | 65535) {
                    raw_hints = true;
                }
                continue;
            }
            if tag == 262 && count == 1 && matches!(typ, 3 | 4) {
                let photo = if typ == 3 {
                    word(entry, 8) as u32
                } else {
                    long(entry, 8)
                };
                if matches!(photo, 32803 | 34892) {
                    raw_hints = true;
                }
                continue;
            }
            if tag == 513 && count == 1 && matches!(typ, 3 | 4) {
                jpeg_off = if typ == 3 {
                    word(entry, 8) as u64
                } else {
                    long(entry, 8) as u64
                };
                continue;
            }
            if tag == 514 && count == 1 && matches!(typ, 3 | 4) {
                jpeg_len = if typ == 3 {
                    word(entry, 8) as u64
                } else {
                    long(entry, 8) as u64
                };
                continue;
            }
            if !matches!(
                tag,
                256 | 257 | 273 | 279 | 324 | 325 | 330 | 34665 | 34853 | 40965 | 0x0118
            ) {
                continue;
            }
            if tag == 0x0118 && !is_rw2 {
                continue;
            }
            require!(matches!(typ, 3 | 4 | 13) && count > 0 && count <= 65536);
            let vals = if total <= 4 {
                entry[8..8 + total as usize].to_vec()
            } else {
                r.bytes(at, total as usize)?
            };
            let values: Vec<u32> = vals
                .chunks_exact(unit as usize)
                .map(|x| {
                    if unit == 2 {
                        word(x, 0) as u32
                    } else {
                        long(x, 0)
                    }
                })
                .collect();
            match tag {
                256 => {
                    require!(count == 1 && width == 0);
                    width = values[0]
                }
                257 => {
                    require!(count == 1 && height == 0);
                    height = values[0]
                }
                273 | 324 => {
                    require!(offsets.is_empty() && tiles.is_none_or(|v| v == (tag == 324)));
                    tiles = Some(tag == 324);
                    offsets = values;
                }
                279 | 325 => {
                    require!(sizes.is_empty() && tiles.is_none_or(|v| v == (tag == 325)));
                    tiles = Some(tag == 325);
                    sizes = values;
                }
                0x0118 => {
                    // Panasonic RW2 RawDataOffset.
                    if let Some(&raw_off) = values.first() {
                        if (raw_off as u64) >= 8 && (raw_off as u64) < r.len {
                            high = high.max(raw_off as u64 + 64);
                            image = true;
                        }
                    }
                }
                _ => {
                    if tag == 330 {
                        raw_hints = true;
                    }
                    require!(dirs.len() + values.len() <= 256);
                    dirs.extend(values.into_iter().filter(|&n| n != 0));
                }
            }
        }
        if jpeg_off >= 8 && jpeg_len > 0 {
            let end = jpeg_off.checked_add(jpeg_len)?;
            require!(end <= r.len);
            high = high.max(end);
            image = true;
        }
        if width != 0 || height != 0 || !offsets.is_empty() || !sizes.is_empty() {
            require!(
                width > 0 && height > 0 && offsets.len() == sizes.len() && !offsets.is_empty()
            );
            for (a, b) in offsets.into_iter().zip(sizes) {
                let end = a as u64 + b as u64;
                require!(a >= 8 && b > 0 && end <= r.len);
                high = high.max(end);
            }
            image = true;
        }
    }
    require!(image);
    let detected = if is_orf {
        "orf"
    } else if is_rw2 {
        "rw2"
    } else if is_cr2 {
        "cr2"
    } else if is_dng {
        "dng"
    } else if raw_hints && make.contains("NIKON") {
        "nef"
    } else if raw_hints && make.contains("SONY") {
        "arw"
    } else if raw_hints && (make.contains("PENTAX") || make.contains("RICOH")) {
        "pef"
    } else {
        "tif"
    };
    found(detected, high)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_and_incomplete_headers_never_recover() {
        let m = Meter::default();
        for (kind, start) in [
            ("tif", b"II\x2a\x00\x08\x00\x00\x00".as_slice()),
            ("tif", b"MM\0\x2a\0\0\0\x08"),
            ("ole", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
            ("mkv", b"\x1a\x45\xdf\xa3"),
            ("rar5", b"Rar!\x1a\x07\x01\0"),
            ("tar", b"abc"),
        ] {
            for fill in [0, 1, 15, 128, 255] {
                let mut data = start.to_owned();
                data.resize(4096, fill);
                if kind == "tar" {
                    data[257..262].copy_from_slice(b"ustar")
                }
                for n in [0, 1, 4, 7, 12, 63, 511, 512, 1024, 4096] {
                    let mut c = Cursor::new(&data[..n]);
                    assert!(hit(&mut c, kind, 0, n as u64, &m).unwrap().is_none());
                }
            }
        }
    }
    #[test]
    fn known_archive_blocks_and_crc() {
        // Small stored file with an end block. This checks block delimitation,
        // not decompression. No external archive writer is needed.
        let mut v = b"Rar!\x1a\x07\x01\x00".to_vec();
        fn add(v: &mut Vec<u8>, body: &[u8]) {
            let mut h = vec![body.len() as u8];
            h.extend_from_slice(body);
            v.extend_from_slice(&crc32fast::hash(&h).to_le_bytes());
            v.extend(h)
        }
        add(&mut v, &[1, 0, 0]);
        add(&mut v, &[2, 2, 3, 0, 3, 0, 0, 0, 1, b'x']);
        v.extend(b"abc");
        add(&mut v, &[5, 0, 0]);
        let n = v.len() as u64;
        v.extend([0; 18]);
        let read = |v: &[u8]| {
            hit(
                &mut Cursor::new(v),
                "rar5",
                0,
                v.len() as u64,
                &Meter::default(),
            )
            .unwrap()
        };
        assert_eq!(read(&v).unwrap().len, n);
        assert!(read(&v[..n as usize - 1]).is_none());
        v[8] ^= 1;
        assert!(read(&v).is_none());
    }
    #[test]
    #[ignore = "tests/format-recovery.py --create FOLDER, then set STRATA_TEST_FORMATS"]
    fn reference_files() -> Result<()> {
        let folder = std::path::PathBuf::from(
            std::env::var_os("STRATA_TEST_FORMATS").context("missing file fixtures")?,
        );
        let expected: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join("expected.json"))?)?;
        let data = std::fs::read(folder.join("mix.img"))?;
        let size = data.len() as u64;
        let m = Meter::default();
        let mut c = Cursor::new(&data);
        let mut s = Session::new(
            &mut c,
            Span {
                start: 0,
                len: size,
            },
            size,
            Plan::default(),
        )?;
        s.run(&mut c, size, &m)?;
        assert!(s.complete());
        println!("{:?}", s.hits);
        for (ext, spec) in expected.as_object().unwrap() {
            let at = spec["offset"].as_u64().unwrap();
            let len = spec["length"].as_u64().unwrap();
            let matches = s.hits.iter().filter(|h| h.ext == *ext).collect::<Vec<_>>();
            assert_eq!(matches.len(), 1, "{ext}");
            assert_eq!((matches[0].start, matches[0].len), (at, len), "{ext}");
            let kind = match ext.as_str() {
                "xls" => "ole",
                "webm" => "mkv",
                other => other,
            };
            assert!(hit(&mut c, kind, at, len - 1, &m)?.is_none(), "{ext}");
        }
        assert_eq!(s.hits.len(), 5);
        let ole = std::fs::read(folder.join("test.xls"))?;
        assert!(ole_summary(&ole).unwrap().1.contains("Workbook"));
        Ok(())
    }
}
