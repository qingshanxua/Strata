//! Walk native FLAC bitstreams without decoding sample values (RFC 9639).
//! Validate the header and frame CRCs and require the STREAMINFO sample count.
//! A sync marker by itself is not sufficient to establish the last byte.
use super::*;
const FRAME_LIMIT: usize = 4 << 20;
struct Bits<'a> {
    buf: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.buf.len() * 8).then_some(())
    }
    fn take(&mut self, n: usize) -> Option<usize> {
        if n > 32 {
            return None;
        }
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | ((self.buf.get(self.pos / 8)? >> (7 - self.pos % 8)) & 1) as usize;
            self.pos += 1;
        }
        Some(v)
    }
    fn unary(&mut self) -> Option<usize> {
        let start = self.pos;
        loop {
            let b = *self.buf.get(self.pos / 8)? << (self.pos % 8);
            if b != 0 {
                self.pos += b.leading_zeros() as usize + 1;
                return Some(self.pos - start - 1);
            }
            self.pos += 8 - self.pos % 8;
        }
    }
    fn residual(&mut self, size: usize, order: usize) -> Option<()> {
        let width = match self.take(2)? {
            0 => 4,
            1 => 5,
            _ => return None,
        };
        let parts = 1 << self.take(4)?;
        if !size.is_multiple_of(parts) || size / parts <= order {
            return None;
        }
        for p in 0..parts {
            let k = self.take(width)?;
            let n = size / parts - if p == 0 { order } else { 0 };
            if k == (1 << width) - 1 {
                let raw = self.take(5)?;
                self.skip(n * raw)?;
            } else {
                for _ in 0..n {
                    self.unary()?;
                    self.skip(k)?;
                }
            }
        }
        Some(())
    }
    fn subframe(&mut self, size: usize, mut depth: usize) -> Option<()> {
        if self.take(1)? != 0 {
            return None;
        }
        let mode = self.take(6)?;
        if self.take(1)? != 0 {
            depth = depth.checked_sub(self.unary()? + 1)?;
        }
        if depth == 0 {
            return None;
        }
        match mode {
            0 => self.skip(depth),
            1 => self.skip(depth * size),
            8..=12 | 32..=63 => {
                let lpc = mode >= 32;
                let order = if lpc { mode - 31 } else { mode - 8 };
                if order >= size {
                    return None;
                }
                self.skip(order * depth)?;
                if lpc {
                    let precision = self.take(4)? + 1;
                    if precision == 16 || self.take(5)? > 15 {
                        return None;
                    }
                    self.skip(precision * order)?;
                }
                self.residual(size, order)
            }
            _ => None,
        }
    }
}

fn crc8(data: &[u8]) -> u8 {
    let mut c = 0u8;
    for b in data {
        c ^= b;
        for _ in 0..8 {
            c = (c << 1) ^ if c & 0x80 != 0 { 7 } else { 0 };
        }
    }
    c
}
fn crc16(data: &[u8]) -> u16 {
    let mut c = 0u16;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = (c << 1) ^ if c & 0x8000 != 0 { 0x8005 } else { 0 };
        }
    }
    c
}

struct Stream {
    depth: usize,
    channels: usize,
    sample_rate: usize,
    block_max: usize,
    frames: usize,
    samples: usize,
    total: usize,
}
fn frame(b: &[u8], cfg: &Stream) -> Option<(usize, usize)> {
    if b.len() < 9 || b[0] != 255 || !matches!(b[1], 0xf8 | 0xf9) || b[3] & 1 != 0 {
        return None;
    }
    let assignment = b[3] >> 4;
    let channels = match assignment {
        0..=7 => assignment as usize + 1,
        8..=10 => 2,
        _ => return None,
    };
    let depth = match (b[3] >> 1) & 7 {
        0 => cfg.depth,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => return None,
    };
    if channels != cfg.channels || depth != cfg.depth {
        return None;
    }
    let n = b[4].leading_ones() as usize;
    if n == 1 || n > 7 {
        return None;
    }
    let mut number = if n == 0 {
        b[4] as usize
    } else {
        (b[4] & (127 >> n)) as usize
    };
    let mut pos = 5;
    for _ in 1..n {
        let byte = *b.get(pos)?;
        if byte & 192 != 128 {
            return None;
        }
        number = (number << 6) | usize::from(byte & 63);
        pos += 1;
    }
    if number
        != if b[1] & 1 == 0 {
            cfg.frames
        } else {
            cfg.samples
        }
    {
        return None;
    }
    let mut bits = Bits {
        buf: b,
        pos: pos * 8,
    };
    let block = match b[2] >> 4 {
        0 => return None,
        1 => 192,
        v @ 2..=5 => 144 << v,
        6 => bits.take(8)? + 1,
        7 => bits.take(16)? + 1,
        v => 1 << v,
    };
    let rate = match b[2] & 15 {
        0 => cfg.sample_rate,
        12 => bits.take(8)? * 1000,
        13 => bits.take(16)?,
        14 => bits.take(16)? * 10,
        15 => return None,
        i => [
            0, 88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
        ][i as usize],
    };
    if rate != cfg.sample_rate || block > cfg.block_max || block + cfg.samples > cfg.total {
        return None;
    }
    bits.skip(8)?;
    if crc8(&b[..bits.pos / 8]) != 0 {
        return None;
    }
    for ch in 0..channels {
        let extra = usize::from(matches!((assignment, ch), (8 | 10, 1) | (9, 0)));
        bits.subframe(block, depth + extra)?;
    }
    if bits.take((8 - bits.pos % 8) % 8)? != 0 {
        return None;
    }
    bits.skip(16)?;
    let len = bits.pos / 8;
    (crc16(&b[..len]) == 0).then_some((len, block))
}
pub(super) fn hit<R: Read + Seek>(r: &mut R, at: u64, max: u64, m: &Meter) -> Result<Option<Hit>> {
    if max < 51 {
        return Ok(None);
    }
    let head = read_at(r, at, 42)?;
    if &head[..4] != b"fLaC" || head[4] & 127 != 0 || head[5..8] != [0, 0, 34] {
        return Ok(None);
    }
    let x = u64::from_be_bytes(head[18..26].try_into()?);
    let mut info = Stream {
        depth: ((x >> 36) & 31) as usize + 1,
        channels: ((x >> 41) & 7) as usize + 1,
        sample_rate: (x >> 44) as usize,
        total: (x & 0xfffffffff) as usize,
        block_max: u16::from_be_bytes([head[10], head[11]]) as usize,
        frames: 0,
        samples: 0,
    };
    let minimum = u16::from_be_bytes([head[8], head[9]]) as usize;
    if minimum < 16
        || minimum > info.block_max
        || info.total == 0
        || info.depth < 4
        || info.sample_rate == 0
    {
        return Ok(None);
    }
    let mut last = head[4] & 128 != 0;
    let mut p = 42;
    for _ in 0..4096 {
        if last {
            break;
        }
        m.check()?;
        if p + 4 > max {
            return Ok(None);
        }
        let h = read_at(r, at + p, 4)?;
        if matches!(h[0] & 127, 0 | 127) {
            return Ok(None);
        }
        last = h[0] & 128 != 0;
        p += 4 + u64::from(be32(&h, 0) & 0xffffff);
        if p > max {
            return Ok(None);
        }
    }
    if !last || p >= max {
        return Ok(None);
    }
    let mut window = vec![0u8; ((max - p) as usize).min(FRAME_LIMIT)];
    let mut cursor = window.len();
    let mut filled = cursor;
    while info.samples < info.total {
        m.check()?;
        if info.frames >= 2_000_000 || p >= max {
            return Ok(None);
        }
        if cursor == filled {
            cursor = 0;
            filled = window.len().min((max - p) as usize);
            r.seek(SeekFrom::Start(at + p))?;
            r.read_exact(&mut window[..filled])?;
        }
        let Some((len, n)) = frame(&window[cursor..filled], &info) else {
            if cursor == 0 || p + (filled - cursor) as u64 >= max {
                return Ok(None);
            }
            cursor = filled; // a frame may straddle the window. Retry at its start only once.
            continue;
        };
        info.frames += 1;
        info.samples += n;
        cursor += len;
        p += len as u64;
    }
    Ok(Some(Hit {
        start: at,
        len: p,
        ext: "flac".into(),
        confidence: format!("{} 帧 CRC 一致 · {} Hz", info.frames, info.sample_rate),
        integrity: Integrity::Verified,
        detail: format!("{} Hz · {} bit", info.sample_rate, info.depth),
    }))
}
