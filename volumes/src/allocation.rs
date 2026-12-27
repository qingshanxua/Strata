//! Conservative occupied byte ranges for a filesystem-aware copy.
//!
//! Only blocks explicitly marked free by a supported allocation table may
//! be omitted. Partition padding, boot records and reserved areas are kept.
//! This is not a substitute for a sector-for-sector forensic image.
use super::*;

#[derive(Clone, Debug)]
pub struct Allocation {
    pub fs: String,
    pub block_size: u32,
    /// Bytes retained, including reserved space and trailing partition padding.
    pub used_bytes: u64,
    pub free_bytes: u64,
    /// Occupied fraction for each of the requested equal-width byte intervals.
    pub bins: Vec<f32>,
    /// Sorted, disjoint (absolute source byte offset, byte count) copy runs.
    pub ranges: Vec<(u64, u64)>,
    /// Explanations where an ambiguous region is retained in full.
    pub warnings: Vec<String>,
}

impl Allocation {
    /// Whether every byte in an input range will be preserved.
    pub fn retains(&self, offset: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let end = match offset.checked_add(len) {
            Some(v) => v,
            None => return false,
        };
        let n = self.ranges.partition_point(|(start, _)| *start <= offset);
        n != 0
            && self.ranges[n - 1]
                .0
                .checked_add(self.ranges[n - 1].1)
                .is_some_and(|limit| end <= limit)
    }
}

pub fn allocation<R: Read + Seek>(
    r: &mut R,
    start: u64,
    len: u64,
    bins: usize,
    cancel: &AtomicBool,
) -> io::Result<Allocation> {
    allocation_with_progress(r, start, len, bins, cancel, |_, _| {})
}

/// Progress is measured in filesystem allocation units (processed, total).
pub fn allocation_with_progress<R: Read + Seek, F: FnMut(u64, u64)>(
    r: &mut R,
    start: u64,
    len: u64,
    bins: usize,
    cancel: &AtomicBool,
    mut notify: F,
) -> io::Result<Allocation> {
    require((1..=65536).contains(&bins), "分配图分栏数应为 1 到 65536")?;
    let opt = ScanOptions {
        max_metadata_bytes: 32 << 30,
        ..Default::default()
    };
    let mut silent = |_: Progress| {};
    let mut s = Source::new(r, start, len, &opt, cancel, &mut silent)?;
    let mut a = Collector::new(s.part, bins.min(len as usize), &mut notify);
    let (fs, info) = Filesystem::open(&mut s)?;
    if s.catalog.truncated || !s.catalog.warnings.is_empty() {
        return Err(invalid(format!(
            "分配信息存在异常，建议逐扇区复制。{}",
            s.catalog.warnings.join("，")
        )));
    }
    match fs {
        Filesystem::Fat(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Ext(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Ntfs(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Refs(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Iso(_) => a.warn("光盘镜像完整保留，无可用空闲块表"),
        Filesystem::Udf(_) => a.warn("UDF 光盘或卷镜像完整保留，未跳过空闲区"),
        Filesystem::Xfs(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Btrfs(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Apfs(mut v) => v.allocation(&mut s, &mut a)?,
        Filesystem::Hfs(mut v) => v.allocation(&mut s, &mut a)?,
    }
    if s.catalog.truncated || !s.catalog.warnings.is_empty() {
        return Err(invalid(format!(
            "分配元数据不完整，建议逐扇区复制。{}",
            s.catalog.warnings.join("，")
        )));
    }
    check(cancel)?;
    a.finish(info)
}

const MAX_RANGES: usize = 2_000_000;

pub(super) struct Collector<'a> {
    part: Part,
    boundaries: Vec<u64>,
    free_bins: Vec<u64>,
    free_bytes: u64,
    pos: u64,
    copy: Vec<(u64, u64)>,
    required: Vec<(u64, u64)>,
    warnings: Vec<String>,
    notify: &'a mut dyn FnMut(u64, u64),
}

impl<'a> Collector<'a> {
    fn new(part: Part, bins: usize, notify: &'a mut dyn FnMut(u64, u64)) -> Self {
        let boundaries = (0..=bins)
            .map(|i| (part.len as u128 * i as u128 / bins as u128) as u64)
            .collect();
        Self {
            part,
            boundaries,
            free_bins: vec![0; bins],
            free_bytes: 0,
            pos: 0,
            copy: Vec::new(),
            required: Vec::new(),
            warnings: Vec::new(),
            notify,
        }
    }
    pub fn progress(&mut self, done: u64, total: u64) {
        (self.notify)(done, total);
    }
    pub fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }
    /// Absolute ranges that must not be advertised free.
    pub fn protect(&mut self, absolute: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        require(
            absolute >= self.part.start && add(absolute, len)? <= self.part.start + self.part.len,
            "关键元数据超出分区",
        )?;
        require(
            self.required.len() < MAX_RANGES,
            "关键元数据碎片过多，请逐扇区复制",
        )?;
        self.required.push((absolute, len));
        Ok(())
    }
    pub fn protect_map(&mut self, m: &Map) -> io::Result<()> {
        for (off, n) in m.ranges() {
            self.protect(off, n)?;
        }
        Ok(())
    }
    /// Coalesce metadata runs once before deriving ext's lazy-group bitmaps.
    pub fn seal_protected(&mut self) {
        self.required.sort_unstable();
        let mut n = 0;
        for i in 0..self.required.len() {
            let (start, len) = self.required[i];
            if n > 0 {
                let (prior, size) = self.required[n - 1];
                if start <= prior + size {
                    self.required[n - 1].1 = (prior + size).max(start + len) - prior;
                    continue;
                }
            }
            self.required[n] = (start, len);
            n += 1;
        }
        self.required.truncate(n);
    }
    pub fn protected_bits(&self, base: u64, count: u64, unit: u64) -> io::Result<Vec<u8>> {
        require(count <= 8 * 65536 && unit != 0, "惰性分配位图长度异常")?;
        let start = self.part.abs(base, mul(count, unit)?)?;
        let end = start + count * unit;
        let i = self.required.partition_point(|(off, n)| *off + *n <= start);
        let mut blocks = vec![0u8; count.div_ceil(8) as usize];
        for &(off, n) in &self.required[i..] {
            if off >= end {
                break;
            }
            let first = (off.max(start) - start) / unit;
            let last = ((off + n).min(end) - start).div_ceil(unit);
            for bit in first..last {
                blocks[bit as usize / 8] |= 1u8 << (bit % 8);
            }
        }
        Ok(blocks)
    }
    fn copy_until(&mut self, end: u64) -> io::Result<()> {
        require(end >= self.pos && end <= self.part.len, "分配表顺序异常")?;
        if end != self.pos {
            require(
                self.copy.len() < MAX_RANGES,
                "分配区段超过 200 万，请逐扇区复制",
            )?;
            self.copy.push((self.part.start + self.pos, end - self.pos));
            self.pos = end;
        }
        Ok(())
    }
    /// Mark an increasing, disjoint, partition-relative free interval.
    pub fn free(&mut self, off: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let end = add(off, len)?;
        require(end <= self.part.len, "空闲区间越过分区边界")?;
        self.copy_until(off)?;
        self.free_bytes += len;
        let mut i = self.boundaries.partition_point(|p| *p <= off) - 1;
        while self.pos < end {
            let to = self.boundaries[i + 1].min(end);
            self.free_bins[i] += to - self.pos;
            self.pos = to;
            i += 1;
        }
        Ok(())
    }
    /// Decode LSB-first bitmap bytes into coalesced free runs. The last byte
    /// may have padding bits, which must not influence the copy plan.
    pub fn bits(&mut self, raw: &[u8], count: u64, base: u64, unit: u64) -> io::Result<u64> {
        require(
            count <= raw.len() as u64 * 8 && unit != 0,
            "分配位图长度不足",
        )?;
        let mut bit = 0u64;
        let mut start = None;
        let mut free = 0;
        while bit < count {
            let byte = raw[(bit / 8) as usize];
            let clear = byte & (1 << (bit % 8)) == 0;
            if clear && start.is_none() {
                start = Some(bit);
            }
            if !clear {
                if let Some(from) = start.take() {
                    self.free(add(base, mul(from, unit)?)?, mul(bit - from, unit)?)?;
                    free += bit - from;
                }
            }
            let n = if bit.is_multiple_of(8) && matches!(byte, 0 | 255) {
                (count - bit).min(8)
            } else {
                1
            };
            bit += n;
        }
        if let Some(from) = start {
            self.free(add(base, mul(from, unit)?)?, mul(count - from, unit)?)?;
            free += count - from;
        }
        Ok(free)
    }
    pub fn mapped_bits<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        m: &Map,
        count: u64,
        base: u64,
        unit: u64,
    ) -> io::Result<()> {
        require(count.div_ceil(8) <= m.size, "分配位图短于数据区")?;
        self.protect_map(m)?;
        let mut start = 0;
        while start < count {
            check(s.stop)?;
            self.progress(start, count);
            let take = (count - start).min(8 << 20);
            let raw = s.map_bytes(m, start / 8, take.div_ceil(8) as usize)?;
            self.bits(&raw, take, add(base, mul(start, unit)?)?, unit)?;
            start += take;
        }
        self.progress(start, count);
        Ok(())
    }

    fn finish(mut self, info: VolumeInfo) -> io::Result<Allocation> {
        self.copy_until(self.part.len)?;
        let used_bytes = self.part.len - self.free_bytes;
        let mut total = 0;
        for (_, n) in &self.copy {
            total = add(total, *n)?;
        }
        require(total == used_bytes && total != 0, "已用区间总量异常")?;
        let bins = self
            .free_bins
            .iter()
            .enumerate()
            .map(|(i, free)| {
                let width = self.boundaries[i + 1] - self.boundaries[i];
                ((width - free) as f64 / width as f64) as f32
            })
            .collect();
        let plan = Allocation {
            fs: info.fs,
            block_size: info.block_size,
            used_bytes,
            free_bytes: self.free_bytes,
            bins,
            ranges: self.copy,
            warnings: self.warnings,
        };
        for (abs, len) in self.required {
            require(
                plan.retains(abs, len),
                "分配位图将关键元数据标记为空闲，请逐扇区复制",
            )?;
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_bins() {
        let mut silent = |_, _| {};
        let mut c = Collector::new(Part { start: 71, len: 64 }, 4, &mut silent);
        c.bits(&[0b0110_0101], 8, 0, 8).unwrap();
        let a = c.finish(VolumeInfo::default()).unwrap();
        assert_eq!(a.ranges, [(71, 8), (87, 8), (111, 16)]);
        assert_eq!(a.bins, [0.5, 0.5, 0.5, 0.5]);
        assert!(a.retains(72, 7));
        assert!(!a.retains(72, 8));
        assert_eq!((a.used_bytes, a.free_bytes), (32, 32));
    }
    #[test]
    fn protect_metadata() {
        let mut silent = |_, _| {};
        let mut c = Collector::new(
            Part {
                start: 64,
                len: 1000,
            },
            17,
            &mut silent,
        );
        c.protect(64 + 500, 120).unwrap();
        c.free(540, 100).unwrap();
        assert!(c.finish(VolumeInfo::default()).is_err());
    }
}
