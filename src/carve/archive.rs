//! Recover single-volume ZIP files without opening, inflating or executing
//! their contents. An arbitrary EOCD signature may belong to a stored child.
use super::*;

fn wide(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
struct Index {
    start: u64,
    size: u64,
    entries: u64,
}
fn index<R: Read + Seek>(r: &mut R, base: u64, at: u64, e: &[u8]) -> Result<Option<Index>> {
    let a = u16le(e, 8);
    let count = u16le(e, 10);
    let size = u32le(e, 12);
    let start = u32le(e, 16);
    if u32le(e, 4) != 0 || a != count || count == 0 {
        return Ok(None);
    }
    if u64::from(start) + u64::from(size) == at {
        return Ok(Some(Index {
            start: start.into(),
            size: size.into(),
            entries: count.into(),
        }));
    }
    if at < 76 {
        return Ok(None);
    }
    let locator = read_at(r, base + at - 20, 20)?;
    if !locator.starts_with(b"PK\x06\x07") || u32le(&locator, 4) != 0 || u32le(&locator, 16) != 1 {
        return Ok(None);
    }
    let end = wide(&locator, 8);
    if end > at - 76 {
        return Ok(None);
    }
    let header = read_at(r, base + end, 56)?;
    if !header.starts_with(b"PK\x06\x06")
        || wide(&header, 4) != at - end - 32
        || wide(&header, 16) != 0
    {
        return Ok(None);
    }
    let tab = Index {
        entries: wide(&header, 32),
        size: wide(&header, 40),
        start: wide(&header, 48),
    };
    if wide(&header, 24) != tab.entries
        || tab.start.checked_add(tab.size) != Some(end)
        || (count != u16::MAX && tab.entries != u64::from(count))
        || (size != u32::MAX && tab.size != u64::from(size))
        || (start != u32::MAX && tab.start != u64::from(start))
    {
        return Ok(None);
    }
    Ok(Some(tab))
}
fn file_range(data: &[u8], mut extra: &[u8]) -> Option<(u64, u64)> {
    let pos = u32le(data, 42);
    let size = u32le(data, 20);
    if size != u32::MAX && pos != u32::MAX {
        return Some((pos.into(), size.into()));
    }
    while extra.len() >= 4 {
        let kind = u16le(extra, 0);
        let len = u16le(extra, 2) as usize;
        let fields = extra.get(4..4 + len)?;
        extra = &extra[4 + len..];
        if kind != 1 {
            continue;
        }
        let mut values = fields.as_chunks::<8>().0.iter().map(|v| wide(v, 0));
        if u32le(data, 24) == u32::MAX {
            values.next()?;
        }
        let size = if size == u32::MAX {
            values.next()?
        } else {
            size.into()
        };
        let pos = if pos == u32::MAX {
            values.next()?
        } else {
            pos.into()
        };
        return Some((pos, size));
    }
    None
}
fn classify(tab: &Index, dir: &[u8], local: &[u8], first: &[u8]) -> Option<&'static str> {
    let mut at = 0usize;
    let mut root = false;
    let mut names = 0u32;
    let mut offsets = Vec::with_capacity(tab.entries as usize);
    for _ in 0..tab.entries {
        let item = dir.get(at..at + 46)?;
        if !item.starts_with(b"PK\x01\x02") || u16le(item, 34) != 0 {
            return None;
        }
        let n = u16le(item, 28) as usize;
        if n == 0 {
            return None;
        }
        let end = at + 46 + n;
        let extra_end = end + u16le(item, 30) as usize;
        let name = dir.get(at + 46..end)?;
        if name.contains(&0) {
            return None;
        }
        let (pos, size) = file_range(item, dir.get(end..extra_end)?)?;
        if pos.checked_add(30 + n as u64)?.checked_add(size)? > tab.start {
            return None;
        }
        if pos == 0 {
            if root || name != first || local[6..10] != item[8..12] {
                return None;
            }
            if size.checked_add(u64::from(u16le(local, 28)) + 30 + n as u64)? > tab.start {
                return None;
            }
            if u16le(local, 6) & 8 == 0
                && u32le(local, 18) != u32::MAX
                && u64::from(u32le(local, 18)) != size
            {
                return None;
            }
            root = true;
        }
        offsets.push(pos);
        names |= match name {
            b"AndroidManifest.xml" => 1,
            b"META-INF/MANIFEST.MF" => 2,
            b"word/document.xml" => 4,
            b"xl/workbook.xml" => 8,
            b"ppt/presentation.xml" => 16,
            b"META-INF/container.xml" => 32,
            b"mimetype" => 64,
            b"word/vbaProject.bin" => 128,
            b"xl/vbaProject.bin" => 256,
            b"ppt/vbaProject.bin" => 512,
            b"xl/workbook.bin" => 1024,
            b"visio/document.xml" => 2048,
            b"content.xml" => 4096,
            b"META-INF/manifest.xml" => 8192,
            b"3D/3dmodel.model" => 16384,
            _ => 0,
        };
        at = extra_end + u16le(item, 32) as usize;
    }
    if !root {
        return None;
    }
    offsets.sort_unstable();
    if offsets.windows(2).any(|s| s[0] == s[1]) {
        return None;
    }
    let tail = dir.get(at..)?;
    if !tail.is_empty()
        && !(tail.len() >= 6
            && tail.starts_with(b"PK\x05\x05")
            && tail.len() == 6 + u16le(tail, 4) as usize)
    {
        return None;
    }
    Some(if names & 1 != 0 {
        "apk"
    } else if names & 96 == 96 {
        "epub"
    } else if names & 16384 != 0 {
        "3mf"
    } else {
        match names & (28 | 1024 | 2048 | 4096) {
            4 if names & 128 != 0 => "docm",
            8 if names & 256 != 0 => "xlsm",
            16 if names & 512 != 0 => "pptm",
            1024 => "xlsb",
            2048 => "vsdx",
            4096 if names & 8256 == 8256 && first == b"mimetype" => "odf",
            4 => "docx",
            8 => "xlsx",
            16 => "pptx",
            0 if names & 2 != 0 => "jar",
            _ => "zip",
        }
    })
}
pub(super) fn hit<R: Read + Seek>(
    r: &mut R,
    base: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 100 {
        return Ok(None);
    }
    let local = read_at(r, base, 30)?;
    if !local.starts_with(b"PK\x03\x04") || !(10..=100).contains(&u16le(&local, 4)) {
        return Ok(None);
    }
    let name_len = u16le(&local, 26) as usize;
    let start = 30 + name_len as u64 + u16le(&local, 28) as u64;
    if name_len == 0 || start + 68 > max {
        return Ok(None);
    }
    let mut cursor = start;
    if u16le(&local, 6) & 8 == 0 && u32le(&local, 18) != u32::MAX {
        cursor += u32le(&local, 18) as u64;
    }
    if cursor + 68 > max {
        return Ok(None);
    }
    let first = read_at(r, base + 30, name_len)?;
    if first.contains(&0) {
        return Ok(None);
    }
    let mut attempts = 0;
    let mut directory_budget = 48u64 << 20;
    let mut block = vec![0; (max - cursor).min(256 << 10) as usize];
    let ends = memchr::memmem::Finder::new(b"PK\x05\x06");
    while cursor + 22 <= max {
        m.check()?;
        let len = (max - cursor).min(block.len() as u64) as usize;
        r.seek(SeekFrom::Start(base + cursor))?;
        r.read_exact(&mut block[..len])?;
        for i in ends.find_iter(&block[..len - 18]) {
            attempts += 1;
            if attempts > 4096 {
                return Ok(None);
            }
            let e = &block[i..i + 22];
            let pos = cursor + i as u64;
            let tail = pos + 22 + u16le(e, 20) as u64;
            if tail > max {
                continue;
            }
            let Some(tab) = index(r, base, pos, e)? else {
                continue;
            };
            if tab.start < start
                || tab.size > 16 << 20
                || tab.size > directory_budget
                || !(1..=100000).contains(&tab.entries)
                || tab.size < tab.entries * 47
            {
                continue;
            }
            m.check()?;
            directory_budget -= tab.size;
            let dir = read_at(r, base + tab.start, tab.size as usize)?;
            if let Some(mut ext) = classify(&tab, &dir, &local, &first) {
                if ext == "odf" {
                    let size = u32le(&local, 18) as u64;
                    ext = "zip";
                    if u16le(&local, 8) == 0
                        && (1..=128).contains(&size)
                        && start + size <= tab.start
                    {
                        let mime = read_at(r, base + start, size as usize)?;
                        if crc32fast::hash(&mime) == u32le(&local, 14) {
                            ext = match mime.as_slice() {
                                b"application/vnd.oasis.opendocument.text" => "odt",
                                b"application/vnd.oasis.opendocument.spreadsheet" => "ods",
                                b"application/vnd.oasis.opendocument.presentation" => "odp",
                                b"application/vnd.oasis.opendocument.graphics" => "odg",
                                _ => "zip",
                            };
                        }
                    }
                }
                return Ok(Some(Hit {
                    start: base,
                    len: tail,
                    ext: ext.into(),
                    confidence: "目录匹配".into(),
                    integrity: Integrity::Verified,
                    detail: format!("{} 项 ZIP 目录", tab.entries),
                }));
            }
        }
        cursor += (len - 21) as u64;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    fn make(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(Cursor::new(vec![]));
        for &(name, content) in files {
            z.start_file(
                name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
            z.write_all(content).unwrap();
        }
        z.set_comment("local-test");
        z.finish().unwrap().into_inner()
    }
    fn check(data: &[u8], ext: &str) {
        let offset = 109u64;
        let mut img = vec![0x5b; offset as usize];
        img.extend_from_slice(data);
        img.extend_from_slice(&[0x31; 54]);
        let mut c = Cursor::new(&img);
        let hit = hit(&mut c, offset, data.len() as u64 + 54, &Meter::default())
            .unwrap()
            .unwrap();
        assert_eq!(hit.len, data.len() as u64);
        assert_eq!(hit.ext, ext);
    }
    #[test]
    fn nested_archives() {
        let inner = make(&[("xl/workbook.xml", b"book")]);
        let mut packed = vec![32u8; (256 << 10) - 160];
        packed.extend_from_slice(&inner);
        let outer = make(&[
            ("ppt/presentation.xml", b"main"),
            ("ppt/embeddings/data.xlsx", &packed),
        ]);
        check(&inner, "xlsx");
        check(&outer, "pptx");
        let mut c = Cursor::new(&outer);
        let mut ses = Session::new(
            &mut c,
            Span {
                start: 0,
                len: outer.len() as u64,
            },
            outer.len() as u64,
            Plan {
                only: vec!["xlsx".into(), "pptx".into()],
                ..Default::default()
            },
        )
        .unwrap();
        ses.run(&mut c, outer.len() as u64, &Meter::default())
            .unwrap();
        assert_eq!(ses.hits.len(), 1);
        assert_eq!(ses.hits[0].len, outer.len() as u64);
    }
    #[test]
    fn correct_application() {
        let test = |names: &[&str], ext: &str| {
            check(
                &make(
                    &names
                        .iter()
                        .map(|&n| (n, b"x".as_slice()))
                        .collect::<Vec<_>>(),
                ),
                ext,
            )
        };
        test(
            &["META-INF/MANIFEST.MF", "AndroidManifest.xml", "classes.dex"],
            "apk",
        );
        test(&["META-INF/MANIFEST.MF"], "jar");
        test(&["word/about", "folder/xl/workbook.xml"], "zip");
        test(&["mimetype", "META-INF/container.xml"], "epub");
        test(&["word/document.xml"], "docx");
    }
    #[test]
    fn record_limits() {
        let mut x = make(&[("doc", b"123"), ("file", b"456")]);
        let test = |b: &[u8]| {
            hit(&mut Cursor::new(b), 0, b.len() as u64, &Meter::default())
                .unwrap()
                .is_none()
        };
        assert!(test(&x[..x.len() - 1]));
        let pos = memchr::memmem::rfind(&x, b"PK\x05\x06").unwrap();
        x[pos + 8] = 9;
        assert!(test(&x));
        x[pos + 8] = 2;
        let off = u32le(&x, pos + 16) as usize;
        x[off + 46] = b'z';
        assert!(test(&x));
        x[off + 46] = b'd';
        x[off + 28] = 0xff;
        assert!(test(&x));
    }
    #[test]
    fn zip64_footer() {
        let mut x = make(&[("data", b"foo")]);
        let n = memchr::memmem::rfind(&x, b"PK\x05\x06").unwrap();
        let mut e = x.split_off(n);
        let size = u32le(&e, 12) as u64;
        let start = u32le(&e, 16) as u64;
        e[8..20].fill(255);
        x.extend_from_slice(b"PK\x06\x06");
        x.extend_from_slice(&44u64.to_le_bytes());
        x.extend_from_slice(&0x002d002du32.to_le_bytes());
        for v in [0u64, 1, 1, size, start] {
            x.extend_from_slice(&v.to_le_bytes())
        }
        x.extend_from_slice(b"PK\x06\x07\0\0\0\0");
        x.extend_from_slice(&(n as u64).to_le_bytes());
        x.extend_from_slice(&1u32.to_le_bytes());
        x.extend_from_slice(&e);
        check(&x, "zip")
    }
}
