//! Contiguous boxed JPEG 2000 Part 1 and JPEG XL files. A marker alone
//! is not an extent. Never treat "until EOF" as "until end of partition".
use super::{Meter, Read, Result, Seek, be32, read_at};

#[derive(Debug, Copy, Clone)]
struct Field {
    kind: [u8; 4],
    body: u64,
    end: u64,
}
impl Field {
    fn len(self) -> u64 {
        self.end - self.body
    }
}

fn field<R: Read + Seek>(r: &mut R, p: u64, end: u64) -> Result<Option<Field>> {
    if end.saturating_sub(p) < 8 {
        return Ok(None);
    }
    let header = read_at(r, p, 8)?;
    let short = be32(&header, 0);
    let (len, head) = match short {
        1 if end - p >= 16 => (
            u64::from_be_bytes(read_at(r, p + 8, 8)?.try_into().unwrap()),
            16,
        ),
        0..=7 => return Ok(None),
        n => (n as u64, 8),
    };
    if len < head || len > end - p {
        return Ok(None);
    }
    Ok(Some(Field {
        kind: header[4..8].try_into().unwrap(),
        body: p + head,
        end: p + len,
    }))
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct Geometry {
    w: u32,
    h: u32,
    channels: u16,
}

fn geometry<R: Read + Seek>(r: &mut R, parent: Field, m: &Meter) -> Result<Option<Geometry>> {
    let mut p = parent.body;
    let mut dims = None;
    let mut colour = false;
    for i in 0..256 {
        m.check()?;
        if p == parent.end && colour {
            return Ok(dims);
        }
        let Some(child) = field(r, p, parent.end)? else {
            return Ok(None);
        };
        if i == 0 {
            if &child.kind != b"ihdr" || child.len() != 14 {
                return Ok(None);
            }
            let data = read_at(r, child.body, 14)?;
            let g = Geometry {
                h: be32(&data, 0),
                w: be32(&data, 4),
                channels: u16::from_be_bytes([data[8], data[9]]),
            };
            if g.w == 0 || g.h == 0 || !(1..=16384).contains(&g.channels) || data[11] != 7 {
                return Ok(None);
            }
            dims = Some(g);
        } else if &child.kind == b"ihdr" {
            return Ok(None);
        } else if &child.kind == b"colr" && child.len() >= 3 {
            colour = true
        }
        p = child.end;
    }
    Ok(None)
}

fn codestream<R: Read + Seek>(r: &mut R, c: Field, g: Geometry) -> Result<bool> {
    // SOC, SIZ, Lsiz=38 + 3*Csiz, canvas and EOC. No pixel decoding.
    let seg = 38 + 3 * u64::from(g.channels);
    if c.len() < seg + 6 {
        return Ok(false);
    }
    let s = read_at(r, c.body, 42)?;
    Ok(s.starts_with(b"\xff\x4f\xff\x51")
        && u16::from_be_bytes([s[4], s[5]]) as u64 == seg
        && u16::from_be_bytes([s[40], s[41]]) == g.channels
        && be32(&s, 8).checked_sub(be32(&s, 16)) == Some(g.w)
        && be32(&s, 12).checked_sub(be32(&s, 20)) == Some(g.h)
        && be32(&s, 24) != 0
        && be32(&s, 28) != 0
        && read_at(r, c.end - 2, 2)? == b"\xff\xd9")
}

pub(super) fn extent<R: Read + Seek>(
    r: &mut R,
    start: u64,
    max: u64,
    jp2: bool,
    m: &Meter,
) -> Result<Option<u64>> {
    let Some(end) = start.checked_add(max) else {
        return Ok(None);
    };
    let brand = if jp2 { b"jp2 " } else { b"jxl " };
    let magic = if jp2 {
        b"\0\0\0\x0cjP  \r\n\x87\n"
    } else {
        b"\0\0\0\x0cJXL \r\n\x87\n"
    };
    if max < 32 || read_at(r, start, 12)? != magic {
        return Ok(None);
    }
    let Some(ft) = field(r, start + 12, end)? else {
        return Ok(None);
    };
    if &ft.kind != b"ftyp" || !(12..=4096).contains(&ft.len()) || !ft.len().is_multiple_of(4) {
        return Ok(None);
    }
    let tags = read_at(r, ft.body, ft.len() as usize)?;
    if &tags[..4] != brand || !tags[8..].as_chunks::<4>().0.contains(brand) {
        return Ok(None);
    }
    let mut p = ft.end;
    let mut complete = false;
    let mut header = None;
    let mut index = 0u32;
    let mut xl_bytes = 0u64;
    for _ in 0..4096 {
        m.check()?;
        let Some(item) = field(r, p, end)? else { break };
        let len = item.len();
        match &item.kind {
            b"jp2h" if jp2 && header.is_none() => {
                header = geometry(r, item, m)?;
                if header.is_none() {
                    return Ok(None);
                }
            }
            b"jp2c" if jp2 && !complete => {
                let Some(g) = header else { return Ok(None) };
                if !codestream(r, item, g)? {
                    return Ok(None);
                }
                complete = true;
            }
            b"jxlc" if !jp2 && !complete && index == 0 => {
                if len < 4 || read_at(r, item.body, 2)? != b"\xff\x0a" {
                    return Ok(None);
                }
                complete = true;
            }
            b"jxlp" if !jp2 && !complete => {
                if len < 5 {
                    return Ok(None);
                }
                let sequence = be32(&read_at(r, item.body, 4)?, 0);
                if sequence & 0x7fff_ffff != index {
                    return Ok(None);
                }
                if index == 0 && (len < 6 || read_at(r, item.body + 4, 2)? != b"\xff\x0a") {
                    return Ok(None);
                }
                index += 1;
                xl_bytes += len - 4;
                complete = sequence & 0x8000_0000 != 0;
                if complete && xl_bytes < 4 {
                    return Ok(None);
                }
            }
            b"xml " | b"uuid" => {}
            b"jp2i" | b"uinf" if jp2 => {}
            b"jbrd" | b"jxll" | b"JUMD" | b"jumb" | b"Exif" | b"brob" | b"jxli" if !jp2 => {}
            _ => break,
        }
        p = item.end;
    }
    Ok(complete.then_some(p - start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        [
            &((payload.len() + 8) as u32).to_be_bytes()[..],
            tag,
            payload,
        ]
        .concat()
    }
    fn parse(data: &[u8], jp: bool) -> Option<u64> {
        let mut bytes = vec![0x22; 19];
        bytes.extend(data);
        extent(
            &mut Cursor::new(bytes),
            19,
            data.len() as u64,
            jp,
            &Meter::default(),
        )
        .unwrap()
    }
    #[test]
    fn xl_order_limits_and_adjacency() {
        let head = [
            chunk(b"JXL ", b"\r\n\x87\n"),
            chunk(b"ftyp", b"jxl \0\0\0\0jxl "),
        ]
        .concat();
        let first = chunk(b"jxlp", b"\0\0\0\0\xff\x0a\x20\x21");
        let last = chunk(b"jxlp", b"\x80\0\0\x01\x31\x32");
        let meta = chunk(b"xml ", b"<X/>");
        let good = [head.clone(), first.clone(), meta.clone(), last.clone()].concat();
        assert_eq!(
            parse(&[good.clone(), good.clone()].concat(), false),
            Some(good.len() as u64)
        );
        for i in 0..good.len() {
            assert_eq!(parse(&good[..i], false), None);
        }
        let single = [head.clone(), chunk(b"jxlc", b"\xff\x0a\x01\x02"), meta].concat();
        assert_eq!(parse(&single, false), Some(single.len() as u64));
        for bad in [
            last,
            [first.clone(), first].concat(),
            chunk(b"jxlc", b"invalid"),
            b"\x00\x00\x00\x01jxlc\xff\xff\xff\xff\xff\xff\xff\xff".to_vec(),
            b"\0\0\0\0jxlc\xff\x0a\x11\x12".to_vec(),
        ] {
            assert_eq!(parse(&[head.clone(), bad].concat(), false), None)
        }
    }
    #[test]
    fn jp2_checks_header_against_stream() {
        let mut cod = vec![0u8; 80];
        cod[..6].copy_from_slice(b"\xff\x4f\xff\x51\0\x29");
        cod[11] = 120;
        cod[15] = 80;
        cod[27] = 120;
        cod[31] = 80;
        cod[41] = 1;
        cod[78..].copy_from_slice(b"\xff\xd9");
        let ihdr = chunk(b"ihdr", b"\0\0\0\x50\0\0\0\x78\0\x01\x07\x07\0\0");
        let hdr = chunk(
            b"jp2h",
            &[ihdr, chunk(b"colr", b"\x01\0\0\0\0\0\x11")].concat(),
        );
        let mut data = [
            chunk(b"jP  ", b"\r\n\x87\n"),
            chunk(b"ftyp", b"jp2 \0\0\0\0jp2 "),
            hdr,
            chunk(b"jp2c", &cod),
        ]
        .concat();
        let n = data.len();
        assert_eq!(parse(&data, true), Some(n as u64));
        for i in 0..n {
            assert_eq!(parse(&data[..i], true), None);
        }
        for k in [n - 1, n - 80, n - 80 + 11, n - 80 + 41] {
            data[k] ^= 1;
            assert_eq!(parse(&data, true), None);
            data[k] ^= 1;
        }
    }
}
