//! Preview bounded logical streams of classic Office files. Unsupported
//! layouts fall back to the passive storage listing in the preview module.
use super::*;
use crate::{carve::structured::stream, preview::Display};
fn w(v: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        v.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn d(v: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        v.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn utf16(v: &[u8]) -> Option<String> {
    if !v.len().is_multiple_of(2) {
        return None;
    }
    let words = v
        .as_chunks::<2>()
        .0
        .iter()
        .map(|a| u16::from_le_bytes([a[0], a[1]]))
        .collect::<Vec<_>>();
    Some(String::from_utf16_lossy(&words))
}
fn ordinary(v: &[u8]) -> String {
    v.iter().map(|b| char::from(*b)).collect()
}
fn sub(v: &[u8], at: usize, len: usize) -> Option<&[u8]> {
    v.get(at..at.checked_add(len)?)
}

fn word(doc: &[u8], table: &[u8]) -> Option<String> {
    if w(doc, 0)? != 0xa5ec || w(doc, 2)? < 0x00c1 || w(doc, 10)? & 0x8100 != 0 {
        return None;
    }
    let main = d(doc, 76)? as usize;
    if main == 0 || main > 128 << 20 {
        return None;
    }
    let block = sub(table, d(doc, 418)? as usize, d(doc, 422)? as usize)?;
    let mut cur = 0;
    while *block.get(cur)? == 1 {
        cur += 3 + w(block, cur + 1)? as usize
    }
    if *block.get(cur)? != 2 {
        return None;
    }
    let list = sub(block, cur + 5, d(block, cur + 1)? as usize)?;
    let n = list.len().checked_sub(4)?;
    if !n.is_multiple_of(12) || n > 12 * 65536 {
        return None;
    }
    let count = n / 12;
    if d(list, 0)? != 0 || d(list, count * 4)? < main as u32 {
        return None;
    }
    let mut raw = String::new();
    for i in 0..count {
        let cp = d(list, i * 4)? as usize;
        if cp >= main || cp >= 64 << 10 {
            break;
        }
        let end = (d(list, i * 4 + 4)? as usize).min(main).min(64 << 10);
        let chars = end.checked_sub(cp)?;
        let field = d(list, (count + 1) * 4 + i * 8 + 2)?;
        let pos = (field & 0x3fff_ffff) as usize;
        if field & 0x4000_0000 != 0 {
            if !pos.is_multiple_of(2) {
                return None;
            }
            raw.push_str(
                &encoding_rs::WINDOWS_1252
                    .decode_without_bom_handling(sub(doc, pos / 2, chars)?)
                    .0,
            );
        } else {
            raw.push_str(&utf16(sub(doc, pos, chars * 2)?)?)
        }
    }
    let mut code = 0usize;
    let mut text = String::new();
    for ch in raw.chars() {
        match ch {
            '\u{13}' => code += 1,
            '\u{14}' | '\u{15}' => code = code.saturating_sub(1),
            _ if code != 0 => (),
            '\r' | '\u{b}' | '\u{c}' => text.push('\n'),
            '\u{7}' | '\t' => text.push('\t'),
            _ if !ch.is_control() => text.push(ch),
            _ => (),
        }
    }
    if main > 64 << 10 {
        text.push_str("\n… 仅显示正文开头")
    }
    (!text.trim().is_empty()).then_some(text)
}
fn ppt(data: &[u8]) -> Option<String> {
    let mut stack = vec![(data, 0usize)];
    let mut count = 0;
    let mut body = String::new();
    while let Some((section, depth)) = stack.pop() {
        if section.is_empty() {
            continue;
        }
        count += 1;
        if count > 160000 || depth > 48 {
            return None;
        }
        if body.len() > 64000 {
            body.push_str("\n…");
            break;
        }
        if section.len() < 8 && section.iter().all(|&x| x == 0) {
            continue;
        }
        let flags = w(section, 0)?;
        let kind = w(section, 2)?;
        let n = d(section, 4)? as usize;
        let raw = sub(section, 8, n)?;
        if 8 + n < section.len() {
            stack.push((&section[8 + n..], depth))
        }
        if flags & 15 == 15 || kind == 0xf00d {
            stack.push((raw, depth + 1));
        } else if matches!(kind, 4000 | 4008) && n <= 65536 {
            let content = if kind == 4000 {
                utf16(raw)?
            } else {
                ordinary(raw)
            };
            let value = content.replace(['\r', '\u{b}'], "\n");
            let clean = value.trim();
            if !clean.is_empty() {
                body.extend(
                    clean
                        .chars()
                        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n')),
                );
                body.push_str("\n\n")
            }
        }
    }
    (!body.is_empty())
        .then(|| format!("PPT 文字片段  ·  可能含母版或旧版本，顺序以存储记录为准\n\n{body}"))
}

// A BIFF CONTINUE record has a new width flag only when the boundary
// falls inside a character array, not when it divides the other fields.
struct Chunks<'a> {
    parts: Vec<&'a [u8]>,
    which: usize,
    pos: usize,
}
impl Chunks<'_> {
    fn byte(&mut self) -> Option<u8> {
        while self.parts.get(self.which)?.len() == self.pos {
            self.pos = 0;
            self.which += 1
        }
        let ch = *self.parts.get(self.which)?.get(self.pos)?;
        self.pos += 1;
        Some(ch)
    }
    fn word(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes([self.byte()?, self.byte()?]))
    }
    fn count(&mut self) -> Option<u32> {
        Some(u32::from(self.word()?) | (u32::from(self.word()?) << 16))
    }
    fn string(&mut self) -> Option<String> {
        let n = self.word()? as usize;
        let flags = self.byte()?;
        if flags & 0xf2 != 0 || n > 32767 {
            return None;
        }
        let runs = if flags & 8 != 0 {
            self.word()? as usize
        } else {
            0
        };
        let extra = if flags & 4 != 0 {
            self.count()? as usize
        } else {
            0
        };
        if extra > 8 << 20 {
            return None;
        }
        let mut wide = flags & 1 != 0;
        let mut values = Vec::with_capacity(n);
        for _ in 0..n {
            if self.parts.get(self.which)?.len() == self.pos {
                let option = self.byte()?;
                if option > 1 {
                    return None;
                }
                wide = option == 1;
            }
            let remain = self.parts.get(self.which)?.len().checked_sub(self.pos)?;
            if remain < if wide { 2 } else { 1 } {
                return None;
            }
            values.push(if wide {
                self.word()?
            } else {
                self.byte()? as u16
            })
        }
        for _ in 0..runs * 4 + extra {
            self.byte()?;
        }
        Some(String::from_utf16_lossy(&values))
    }
}
fn record<'a>(data: &'a [u8], pos: &mut usize) -> Option<(u16, &'a [u8])> {
    let kind = w(data, *pos)?;
    let len = w(data, *pos + 2)? as usize;
    let body = sub(data, *pos + 4, len)?;
    *pos += 4 + len;
    Some((kind, body))
}
fn rk(bits: u32) -> f64 {
    let n = if bits & 2 == 0 {
        f64::from_bits(((bits & !3) as u64) << 32)
    } else {
        ((bits as i32) >> 2) as f64
    };
    if bits & 1 == 0 { n } else { n / 100. }
}
fn num(v: f64) -> Option<String> {
    v.is_finite().then(|| v.to_string())
}
fn sheet_name(body: &[u8]) -> Option<String> {
    let n = *body.get(6)? as usize;
    if !(1..=31).contains(&n) {
        return None;
    }
    if *body.get(7)? & 1 != 0 {
        utf16(sub(body, 8, n * 2)?)
    } else {
        Some(ordinary(sub(body, 8, n)?))
    }
}
fn xls(data: &[u8]) -> Option<Display> {
    let mut pos = 0;
    let (id, bof) = record(data, &mut pos)?;
    if id != 0x0809 || w(bof, 0)? != 0x0600 || w(bof, 2)? != 5 {
        return None;
    }
    let mut labels = vec![];
    let mut sheets = vec![];
    let mut book = Book::new("XLS");
    for _ in 0..131072 {
        let (k, b) = record(data, &mut pos)?;
        match k {
            0x002f => return None,
            0x000a => break,
            0x0085 if *b.get(5)? == 0 => {
                if sheets.len() >= MAX_SHEETS {
                    book.limited = true;
                    continue;
                }
                sheets.push((d(b, 0)? as usize, sheet_name(b)?, (*b.get(4)? & 3) != 0))
            }
            0x00fc => {
                if !labels.is_empty() {
                    return None;
                }
                let mut parts = vec![b];
                while w(data, pos) == Some(0x003c) {
                    if parts.len() >= 4096 {
                        return None;
                    }
                    parts.push(record(data, &mut pos)?.1)
                }
                let mut table = Chunks {
                    parts,
                    which: 0,
                    pos: 0,
                };
                let references = table.count()?;
                let distinct = table.count()?;
                if distinct > references || distinct > 100_000 {
                    return None;
                }
                for _ in 0..distinct {
                    labels.push(table.string()?)
                }
            }
            _ => (),
        }
    }
    let mut budget = 300_000usize;
    for (mut at, title, hidden) in sheets {
        if book.full() {
            break;
        }
        let (k, header) = record(data, &mut at)?;
        if k != 0x0809 || w(header, 2)? != 0x0010 {
            return None;
        }
        book.add(&title, hidden)?;
        loop {
            if book.full() {
                break;
            }
            budget = budget.checked_sub(1)?;
            let (id, b) = record(data, &mut at)?;
            if id == 0x000a {
                break;
            }
            if !matches!(
                id,
                0x00fd | 0x0203 | 0x027e | 0x0205 | 0x0006 | 0x00bd | 0x0204
            ) {
                continue;
            }
            let row = w(b, 0)? as u32 + 1;
            let col = w(b, 2)?.checked_add(1)?;
            match id {
                0x00fd => book.put(row, col, labels.get(d(b, 6)? as usize)?)?,
                0x0203 | 0x0006 => {
                    if id == 6 && w(b, 12)? == u16::MAX {
                        let v = match *b.get(6)? {
                            1 if *b.get(8)? != 0 => "TRUE",
                            1 => "FALSE",
                            2 => "#ERROR",
                            _ => "〔无缓存〕",
                        };
                        book.put(row, col, v)?;
                    } else {
                        let value = f64::from_le_bytes(sub(b, 6, 8)?.try_into().ok()?);
                        book.put(row, col, &num(value)?)?;
                    }
                }
                0x027e => book.put(row, col, &num(rk(d(b, 6)?))?)?,
                0x00bd => {
                    let last = w(b, b.len().checked_sub(2)?)?.checked_add(1)?;
                    if last < col || last > 256 || b.len() != 6 + 6 * (last - col + 1) as usize {
                        return None;
                    }
                    for c in col..=last {
                        book.put(row, c, &num(rk(d(b, 6 + (c - col) as usize * 6)?))?)?
                    }
                }
                0x0205 => book.put(
                    row,
                    col,
                    if *b.get(7)? != 0 {
                        "#ERROR"
                    } else if *b.get(6)? == 0 {
                        "FALSE"
                    } else {
                        "TRUE"
                    },
                )?,
                0x0204 => {
                    let mut v = Chunks {
                        parts: vec![b.get(6..)?],
                        which: 0,
                        pos: 0,
                    };
                    book.put(row, col, &v.string()?)?;
                }
                _ => (),
            }
        }
    }
    book.finish()
}
pub fn legacy(data: &[u8], kind: &str) -> Option<Display> {
    match kind {
        "xls" => xls(&stream(data, "Workbook").or_else(|| stream(data, "Book"))?),
        "doc" => {
            let doc = stream(data, "WordDocument")?;
            let flags = w(&doc, 10)?;
            if flags & 0x8100 != 0 {
                return None;
            }
            let name = if flags & 0x0200 != 0 {
                "1Table"
            } else {
                "0Table"
            };
            let table = stream(data, name)?;
            word(&doc, &table).map(Display::Text)
        }
        "ppt" => ppt(&stream(data, "PowerPoint Document")?).map(Display::Text),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sst_splits() {
        let mut s = Chunks {
            parts: vec![&[4, 0, 0, b'A', b'B'], &[1, 0x2d, 0x4e, 0x87, 0x65]],
            which: 0,
            pos: 0,
        };
        assert_eq!(s.string().unwrap(), "AB中文");
        let mut broken = Chunks {
            parts: vec![&[2, 0, 1, 4], &[1, 5, 7, 8]],
            which: 0,
            pos: 0,
        };
        assert!(broken.string().is_none());
        assert_eq!(rk(0xffff_fffe), -1.);
        assert_eq!(rk((12345 << 2) | 3), 123.45);
    }
    #[test]
    fn truncated() {
        for len in 0..630 {
            let bytes = vec![0xff; len];
            assert!(word(&bytes, &bytes).is_none());
            assert!(ppt(&bytes).is_none());
            assert!(xls(&bytes).is_none());
        }
    }
}
