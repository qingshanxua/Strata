//! File extents. Both metadata and user files go through the same reader.
use super::*;

#[derive(Debug, Clone)]
enum Storage {
    Disk(u64),
    Hole,
    Inline(Arc<[u8]>),
}

#[derive(Debug, Clone)]
pub(super) struct Run {
    at: u64,
    len: u64,
    storage: Storage,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Map {
    pub size: u64,
    pub mapped: u64,
    pub parts: Vec<Run>,
    initialized: u64,
    compression_unit: u64,
    limit: usize,
}

impl Map {
    pub fn initialized_len(&self) -> u64 {
        self.initialized
    }
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.min(1 << 20),
            ..Self::default()
        }
    }
    fn push(&mut self, len: u64, storage: Storage) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = add(self.mapped, len)?;
        if let Some(last) = self.parts.last_mut() {
            let adjacent = match (&last.storage, &storage) {
                (Storage::Disk(a), Storage::Disk(b)) => a.checked_add(last.len) == Some(*b),
                (Storage::Hole, Storage::Hole) => true,
                _ => false,
            };
            if adjacent {
                last.len += len;
                self.mapped = end;
                return Ok(());
            }
        }
        require(
            self.parts.len() < self.limit,
            "单个文件的数据段数量超过上限",
        )?;
        self.parts.push(Run {
            at: self.mapped,
            len,
            storage,
        });
        self.mapped = end;
        Ok(())
    }
    pub fn disk(&mut self, part: Part, offset: u64, len: u64) -> io::Result<()> {
        self.push(len, Storage::Disk(part.abs(offset, len)?))
    }
    pub fn zero(&mut self, len: u64) -> io::Result<()> {
        self.push(len, Storage::Hole)
    }
    pub fn pad_to(&mut self, pos: u64) -> io::Result<()> {
        require(pos >= self.mapped, "数据段逻辑位置重叠")?;
        self.zero(pos - self.mapped)
    }
    pub fn inline(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        self.push(bytes.len() as u64, Storage::Inline(bytes.into()))
    }
    pub fn finish(self, len: u64) -> io::Result<Arc<Self>> {
        self.finish_with(len, len, 0)
    }
    pub fn finish_with(mut self, len: u64, initialized: u64, unit: u64) -> io::Result<Arc<Self>> {
        require(
            initialized <= len && initialized <= self.mapped,
            "文件数据段不足或初始化长度异常",
        )?;
        require(
            unit == 0 || (unit.is_power_of_two() && (4096..=1 << 20).contains(&unit)),
            "压缩单元大小无效",
        )?;
        self.size = len;
        self.initialized = initialized;
        self.compression_unit = unit;
        Ok(Arc::new(self))
    }
    pub fn cost(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.parts.capacity() * std::mem::size_of::<Run>()
            + self
                .parts
                .iter()
                .filter_map(|p| {
                    if let Storage::Inline(v) = &p.storage {
                        Some(v.len())
                    } else {
                        None
                    }
                })
                .sum::<usize>()
    }
    pub fn fragments(&self) -> Vec<Fragment> {
        self.parts
            .iter()
            .map(|p| {
                let (offset, kind) = match &p.storage {
                    Storage::Disk(off) => (
                        Some(*off),
                        if self.compression_unit != 0 {
                            "压缩单元数据"
                        } else {
                            "数据"
                        },
                    ),
                    Storage::Hole => (
                        None,
                        if self.compression_unit != 0 {
                            "压缩填充或稀疏区"
                        } else {
                            "稀疏或未写入"
                        },
                    ),
                    Storage::Inline(_) => (None, "内联数据"),
                };
                Fragment {
                    file_offset: p.at,
                    offset,
                    len: p.len,
                    kind,
                }
            })
            .collect()
    }
    pub fn ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.parts.iter().filter_map(|p| match p.storage {
            Storage::Disk(off) => Some((off, p.len)),
            _ => None,
        })
    }
    fn index(&self, pos: u64) -> usize {
        self.parts.partition_point(|r| r.at + r.len <= pos)
    }
    pub fn absolute_at(&self, pos: u64) -> Option<u64> {
        if pos >= self.initialized || self.compression_unit != 0 {
            return None;
        }
        let p = self.parts.get(self.index(pos))?;
        if let Storage::Disk(off) = p.storage {
            Some(off + (pos - p.at))
        } else {
            None
        }
    }
    fn read_raw<R: Read + Seek>(
        &self,
        r: &mut R,
        mut pos: u64,
        mut buf: &mut [u8],
        stop: &AtomicBool,
    ) -> io::Result<()> {
        require(add(pos, buf.len() as u64)? <= self.mapped, "文件数据段越界")?;
        for p in &self.parts[self.index(pos)..] {
            check(stop)?;
            if buf.is_empty() {
                break;
            }
            let within = pos - p.at;
            let n = (p.len - within).min(buf.len() as u64) as usize;
            let (head, tail) = buf.split_at_mut(n);
            match &p.storage {
                Storage::Disk(abs) => read_exact_at(r, *abs + within, head, stop)?,
                Storage::Hole => head.fill(0),
                Storage::Inline(bytes) => {
                    head.copy_from_slice(&bytes[within as usize..within as usize + n])
                }
            }
            pos += n as u64;
            buf = tail;
        }
        require(buf.is_empty(), "读取的数据段不完整")
    }
    pub fn read<R: Read + Seek>(
        &self,
        r: &mut R,
        pos: u64,
        buf: &mut [u8],
        stop: &AtomicBool,
    ) -> io::Result<()> {
        check(stop)?;
        require(
            add(pos, buf.len() as u64)? <= self.size,
            "读取超出文件逻辑大小",
        )?;
        let n = self.initialized.saturating_sub(pos).min(buf.len() as u64) as usize;
        let (init, tail) = buf.split_at_mut(n);
        tail.fill(0);
        if n == 0 {
            return Ok(());
        }
        let unit = self.compression_unit;
        if unit == 0 {
            return self.read_raw(r, pos, init, stop);
        }
        let mut done = 0;
        while done < n {
            check(stop)?;
            let start = pos + done as u64;
            let base = start / unit * unit;
            let within = start - base;
            let take = (unit - within).min((n - done) as u64) as usize;
            let end = add(base, unit)?.min(self.mapped);
            let mut packed = 0;
            let mut hole = false;
            for p in &self.parts[self.index(base)..] {
                if p.at >= end {
                    break;
                }
                match p.storage {
                    Storage::Hole => hole = true,
                    Storage::Disk(_) => {
                        require(!hole, "NTFS 压缩单元数据次序异常")?;
                        packed += (p.at + p.len).min(end) - p.at.max(base);
                    }
                    Storage::Inline(_) => return Err(invalid("NTFS 压缩单元映射异常")),
                }
            }
            let dst = &mut init[done..done + take];
            if packed == 0 {
                dst.fill(0);
            } else if !hole {
                self.read_raw(r, start, dst, stop)?;
            } else {
                let mut packed_buf = vec![0; packed as usize];
                self.read_raw(r, base, &mut packed_buf, stop)?;
                let out = lznt1(&packed_buf, within as usize + take)?;
                dst.copy_from_slice(&out[within as usize..within as usize + take]);
            }
            done += take;
        }
        Ok(())
    }
}

/// Standard NTFS LZNT1 compression. Each 4 KiB chunk has its own dictionary.
/// Only the requested prefix is materialized.
fn lznt1(input: &[u8], want: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(want);
    let mut pos = 0;
    while out.len() < want {
        require(pos + 2 <= input.len(), "LZNT1 数据块头被截断")?;
        let header = le16(input, pos);
        pos += 2;
        require((header & 0x7000) == 0x3000, "LZNT1 数据块标识损坏")?;
        let end = pos + 1 + (header & 0xfff) as usize;
        require(end <= input.len(), "LZNT1 数据块超出压缩单元")?;
        let base = out.len();
        if header & 0x8000 == 0 {
            let n = (end - pos).min(want - out.len());
            out.extend_from_slice(&input[pos..pos + n]);
        } else {
            while pos < end && out.len() < want && out.len() - base < 4096 {
                let control = input[pos];
                pos += 1;
                for bit in 0..8 {
                    if pos >= end || out.len() >= want || out.len() - base >= 4096 {
                        break;
                    }
                    if control & (1 << bit) == 0 {
                        out.push(input[pos]);
                        pos += 1;
                    } else {
                        require(pos + 2 <= end, "LZNT1 引用被截断")?;
                        let token = le16(input, pos) as usize;
                        pos += 2;
                        let available = out.len() - base;
                        let mut shift = 12;
                        while shift > 4 && available > (1usize << (16 - shift)) {
                            shift -= 1;
                        }
                        let distance = (token >> shift) + 1;
                        let length = (token & ((1 << shift) - 1)) + 3;
                        require(
                            distance <= available && available + length <= 4096,
                            "LZNT1 引用越界",
                        )?;
                        for _ in 0..length.min(want - out.len()) {
                            out.push(out[out.len() - distance]);
                        }
                    }
                }
            }
        }
        require(
            out.len() >= want || out.len() - base == 4096,
            "LZNT1 数据块解压长度不足",
        )?;
        pos = end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decompress() {
        let packed = [0x05, 0xb0, 0x08, b'a', b'b', b'c', 0x03, 0x20];
        assert_eq!(lznt1(&packed, 9).unwrap(), b"abcabcabc");
        assert_eq!(lznt1(&packed, 4).unwrap(), b"abca");
        assert!(lznt1(&packed[..7], 9).is_err());
        assert!(lznt1(&[2, 0xb0, 1, 0, 0], 3).is_err());
    }
    #[test]
    fn multi_run() {
        let p = Part { start: 3, len: 7 };
        let mut input = io::Cursor::new(b"---ABCDEFZ");
        let stop = AtomicBool::new(false);
        let mut m = Map::new(20);
        m.disk(p, 3, 2).unwrap();
        m.disk(p, 5, 1).unwrap();
        m.zero(2).unwrap();
        m.disk(p, 0, 3).unwrap();
        let m = m.finish_with(11, 8, 0).unwrap();
        let mut dst = [1; 10];
        m.read(&mut input, 1, &mut dst, &stop).unwrap();
        assert_eq!(&dst, b"EF\0\0ABC\0\0\0");
        assert_eq!(m.fragments().len(), 3);
        assert_eq!(m.absolute_at(6), Some(4));
        assert_eq!(m.absolute_at(8), None);
    }
}
