//! Bound consecutive MPEG Layer III and AAC ADTS frames. Frame length is
//! determined from each header individually, including mixed bit rates.
use super::*;
use std::io::BufReader;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Frame {
    len: usize,
    rate: u32,
    channels: u8,
    codec: &'static str,
}

fn frame(b: &[u8]) -> Option<Frame> {
    if b.len() < 7 || b[0] != 0xff || b[1] & 0xe0 != 0xe0 {
        return None;
    }
    let version = (b[1] >> 3) & 3;
    let layer = (b[1] >> 1) & 3;
    if layer == 1 && version != 1 {
        let idx = (b[2] >> 4) as usize;
        if idx == 0 || idx == 15 || b[3] & 3 == 2 {
            return None;
        }
        let rate = *[44100_u32, 48000, 32000].get(((b[2] >> 2) & 3) as usize)?
            >> (if version == 3 {
                0
            } else if version == 2 {
                1
            } else {
                2
            });
        let kbps = if version == 3 {
            [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
            ][idx]
        } else {
            [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160][idx]
        };
        let len =
            (if version == 3 { 144000 } else { 72000 }) * kbps / rate + u32::from((b[2] >> 1) & 1);
        Some(Frame {
            len: len as usize,
            rate,
            channels: if b[3] >> 6 == 3 { 1 } else { 2 },
            codec: "mp3",
        })
    } else if b[1] & 0xf6 == 0xf0 {
        let rate = *[
            96000u32, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
            7350,
        ]
        .get(((b[2] >> 2) & 15) as usize)?;
        let channels = ((b[2] & 1) << 2) | (b[3] >> 6);
        let len = ((b[3] as usize & 3) << 11) | ((b[4] as usize) << 3) | (b[5] as usize >> 5);
        if channels == 0 || len <= if b[1] & 1 != 0 { 7 } else { 9 } {
            return None;
        }
        Some(Frame {
            len,
            rate,
            channels,
            codec: "aac",
        })
    } else {
        None
    }
}
fn alike(a: Frame, b: Frame) -> bool {
    (a.rate, a.codec, a.channels) == (b.rate, b.codec, b.channels)
}

/// Look ahead within the current scan window before seeking the source on
/// the many short FF-prefixed byte patterns in a typical disk image.
pub(super) fn plausible(b: &[u8]) -> bool {
    let Some(first) = frame(b) else { return false };
    b.get(first.len..)
        .and_then(frame)
        .is_some_and(|second| alike(first, second))
}
fn tag_len(h: &[u8]) -> Option<u64> {
    if h.len() < 10
        || !h.starts_with(b"ID3")
        || !(2..=4).contains(&h[3])
        || h[4] == 255
        || h[5] & 15 != 0
        || h[6..10].iter().any(|x| *x > 127)
    {
        return None;
    }
    let len = h[6..10]
        .iter()
        .fold(0u64, |acc, &x| (acc << 7) | u64::from(x));
    (len <= 64 << 20).then_some(10 + len + if h[3] == 4 && h[5] & 16 != 0 { 10 } else { 0 })
}

pub(super) fn hit<R: Read + Seek>(
    r: &mut R,
    kind: &str,
    at: u64,
    max: u64,
    m: &Meter,
) -> Result<Option<Hit>> {
    if max < 21 {
        return Ok(None);
    }
    let mut offset = 0;
    if kind == "id3" {
        let Some(n) = tag_len(&read_at(r, at, 10)?) else {
            return Ok(None);
        };
        offset = n;
    }
    if offset + 14 > max {
        return Ok(None);
    }
    r.seek(SeekFrom::Start(at + offset))?;
    let mut buf = BufReader::with_capacity(64 << 10, r.take(max - offset));
    let mut h = [0u8; 7];
    let mut sample = None;
    let mut count = 0usize;
    while offset + 7 <= max && count < 2_000_000 {
        if count.is_multiple_of(512) {
            m.check()?;
        }
        buf.read_exact(&mut h)?;
        let Some(current) = frame(&h) else {
            if &h[..3] == b"TAG"
                && sample.is_some_and(|s: Frame| s.codec == "mp3")
                && offset + 128 <= max
            {
                offset += 128;
            }
            break;
        };
        if sample.is_some_and(|s| !alike(s, current)) || offset + current.len as u64 > max {
            break;
        }
        if sample.is_none() {
            sample = Some(current);
        }
        offset += current.len as u64;
        count += 1;
        // Consume exactly the payload. Do not read past the chosen span.
        let mut skip = current.len - 7;
        while skip > 0 {
            use std::io::BufRead;
            let n = buf.fill_buf()?.len().min(skip);
            if n == 0 {
                return Ok(None);
            }
            buf.consume(n);
            skip -= n;
        }
    }
    let Some(first) = sample else { return Ok(None) };
    if !(5..2_000_000).contains(&count) || (kind != "id3" && kind != first.codec) {
        return Ok(None);
    }
    Ok(Some(Hit {
        start: at,
        len: offset,
        ext: first.codec.into(),
        confidence: format!("{count} 个连续音频帧 · {} Hz", first.rate),
        integrity: Integrity::HeaderFooter,
        detail: format!("{} Hz · {} 声道", first.rate, first.channels),
    }))
}

pub(super) fn aiff<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 38 {
        return Ok(None);
    }
    let h = read_at(r, at, 12)?;
    let len = 8 + u64::from(be32(&h, 4));
    if !matches!(&h[8..], b"AIFF" | b"AIFC") || len > max || len < 38 {
        return Ok(None);
    }
    let mut p = 12;
    let mut common = false;
    let mut sound = false;
    for _ in 0..32768 {
        m.check()?;
        if p + 8 > len {
            break;
        }
        let h = read_at(r, at + p, 8)?;
        let n = u64::from(be32(&h, 4));
        if n + 8 > len - p {
            return Ok(None);
        }
        if &h[..4] == b"COMM" && n >= 18 {
            let c = read_at(r, at + p + 8, 8)?;
            common = u16::from_be_bytes([c[0], c[1]]) > 0
                && be32(&c, 2) > 0
                && (1..=64).contains(&u16::from_be_bytes([c[6], c[7]]));
        }
        if &h[..4] == b"SSND" && n > 8 {
            sound = true;
        }
        p += 8 + n + (n & 1);
    }
    Ok((common && sound && p == len).then(|| Hit {
        start: at,
        len,
        ext: "aiff".into(),
        confidence: "音频块与采样参数".into(),
        integrity: Integrity::Verified,
        detail: "AIFF 音频容器".into(),
    }))
}
