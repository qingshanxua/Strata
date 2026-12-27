use super::*;

pub(super) fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}
pub(super) fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.into())
}
pub(super) fn check(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "操作已取消"))
    } else {
        Ok(())
    }
}
pub(super) fn add(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b).ok_or_else(|| invalid("偏移量超出范围"))
}
pub(super) fn mul(a: u64, b: u64) -> io::Result<u64> {
    a.checked_mul(b).ok_or_else(|| invalid("字节数超出范围"))
}
pub(super) fn require(ok: bool, msg: &str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(invalid(msg))
    }
}
pub(super) fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
pub(super) fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
pub(super) fn le64(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
pub(super) fn be16(b: &[u8], i: usize) -> u16 {
    u16::from_be_bytes(b[i..i + 2].try_into().unwrap())
}
pub(super) fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
pub(super) fn be64(b: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(b[i..i + 8].try_into().unwrap())
}
const CRC_TABLE: [u32; 256] = {
    let mut tab = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut v = i as u32;
        let mut j = 0;
        while j < 8 {
            v = (v >> 1) ^ if v & 1 == 1 { 0x82f63b78 } else { 0 };
            j += 1;
        }
        tab[i] = v;
        i += 1;
    }
    tab
};
pub(super) fn crc(mut seed: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        seed = CRC_TABLE[((seed as u8) ^ b) as usize] ^ (seed >> 8);
    }
    seed
}
pub(super) fn uuid(b: &[u8]) -> String {
    let mut name = String::new();
    for (i, v) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            name.push('-');
        }
        name.push_str(&format!("{v:02x}"));
    }
    name
}

pub(super) fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| le16(p, 0))
        .take_while(|u| *u != 0 && *u != 0xffff)
        .collect();
    String::from_utf16_lossy(&units)
}
pub(super) fn utf8(b: &[u8]) -> String {
    String::from_utf8_lossy(b.split(|v| *v == 0).next().unwrap_or_default()).into_owned()
}

pub(super) fn dos_attributes(flags: u32) -> String {
    [
        (0x1, 'R'),
        (0x2, 'H'),
        (0x4, 'S'),
        (0x10, 'D'),
        (0x20, 'A'),
        (0x80, 'N'),
        (0x100, 'T'),
        (0x200, 'P'),
        (0x400, 'L'),
        (0x800, 'C'),
        (0x1000, 'O'),
        (0x2000, 'I'),
        (0x4000, 'E'),
    ]
    .into_iter()
    .filter_map(|(mask, c)| (flags & mask != 0).then_some(c))
    .collect()
}

pub(super) fn posix_mode(mode: u16) -> String {
    if mode == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(18);
    out.push(match mode >> 12 {
        1 => 'p',
        2 => 'c',
        4 => 'd',
        6 => 'b',
        8 => '-',
        10 => 'l',
        12 => 's',
        _ => '?',
    });
    for (shift, flag, c) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        let val = (mode >> shift) & 7;
        out.push(if val & 4 != 0 { 'r' } else { '-' });
        out.push(if val & 2 != 0 { 'w' } else { '-' });
        out.push(match (mode & flag != 0, val & 1 != 0) {
            (true, true) => c,
            (true, false) => c.to_ascii_uppercase(),
            (false, true) => 'x',
            (false, false) => '-',
        });
    }
    out.push_str(&format!(" ({:04o})", mode & 0o7777));
    out
}

/// Ensure image names are safe for use as display path components. No host
/// path is ever constructed from these components in this library.
pub(super) fn component(s: &str) -> Option<String> {
    if matches!(s, "" | "." | "..") {
        return None;
    }
    Some(
        s.chars()
            .map(|c| {
                if c.is_control()
                    || matches!(c,'/' | '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    '�'
                } else {
                    c
                }
            })
            .collect(),
    )
}

pub(super) fn date(y: i64, m: u32, d: u32, h: u32, min: u32, sec: u32) -> String {
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let lengths = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || d == 0
        || d > lengths[(m - 1) as usize]
        || h >= 24
        || min >= 60
        || sec >= 60
    {
        return String::new();
    }
    format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{sec:02}")
}

pub(super) fn utc(ts: i64) -> String {
    // Partition the proleptic Gregorian calendar into 400-year cycles.
    let per_day = ts.rem_euclid(86_400) as u32;
    let days = ts.div_euclid(86_400) + 719_162;
    if !(0..=3_652_058).contains(&days) {
        return String::new();
    }
    let mut rem = days % 146097;
    let mut y = 1 + (days / 146097) * 400;
    for (len, years, cap) in [(36524, 100, 3), (1461, 4, 24), (365, 1, 3)] {
        let n = (rem / len).min(cap);
        y += n * years;
        rem -= n * len;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let mut month = 1;
    for len in [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if rem < len {
            break;
        }
        month += 1;
        rem -= len;
    }
    let text = date(
        y,
        month,
        rem as u32 + 1,
        per_day / 3600,
        per_day / 60 % 60,
        per_day % 60,
    );
    if text.is_empty() {
        text
    } else {
        format!("{text} UTC")
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Part {
    pub start: u64,
    pub len: u64,
}
impl Part {
    pub fn abs(self, off: u64, len: u64) -> io::Result<u64> {
        require(add(off, len)? <= self.len, "数据越过分区边界")?;
        add(self.start, off)
    }
    pub fn within(self, len: u64) -> io::Result<Self> {
        require(len > 0 && len <= self.len, "卷声明长度超出分区")?;
        Ok(Self { len, ..self })
    }
}

pub(super) struct Source<'a, R> {
    pub r: &'a mut R,
    pub part: Part,
    pub opt: &'a ScanOptions,
    pub stop: &'a AtomicBool,
    pub catalog: Catalog,
    pub stopped: bool,
    pub notify: &'a mut dyn FnMut(Progress),
    pub progress: Progress,
    used: usize,
    last_report: u64,
}
impl<'a, R: Read + Seek> Source<'a, R> {
    pub fn new(
        r: &'a mut R,
        start: u64,
        len: u64,
        opt: &'a ScanOptions,
        stop: &'a AtomicBool,
        notify: &'a mut dyn FnMut(Progress),
    ) -> io::Result<Self> {
        check(stop)?;
        add(start, len)?;
        require(len >= 512, "分区小于 512 字节")?;
        Ok(Self {
            r,
            part: Part { start, len },
            opt,
            stop,
            catalog: Catalog::default(),
            stopped: false,
            notify,
            progress: Progress::default(),
            used: 0,
            last_report: 0,
        })
    }

    pub fn tick(&mut self, n: u64) -> io::Result<()> {
        check(self.stop)?;
        self.progress.metadata_bytes = add(self.progress.metadata_bytes, n)?;
        if self.progress.metadata_bytes > self.opt.max_metadata_bytes {
            self.stopped = true;
            return Err(invalid("已达到元数据读取上限，扫描结果不完整"));
        }
        if self.progress.metadata_bytes - self.last_report >= 1 << 20 {
            self.progress.entries = self.catalog.entries.len();
            (self.notify)(self.progress);
            self.last_report = self.progress.metadata_bytes;
            check(self.stop)?;
        }
        Ok(())
    }
    pub fn read(&mut self, off: u64, n: usize) -> io::Result<Vec<u8>> {
        self.tick(n as u64)?;
        require(n <= 32 << 20, "单段元数据超过读取上限")?;
        let abs = self.part.abs(off, n as u64)?;
        let mut b = vec![0; n];
        read_exact_at(self.r, abs, &mut b, self.stop)?;
        Ok(b)
    }
    pub fn map_bytes(&mut self, m: &Map, off: u64, n: usize) -> io::Result<Vec<u8>> {
        self.tick(n as u64)?;
        require(n <= 32 << 20, "单段元数据超过读取上限")?;
        let mut b = vec![0; n];
        m.read(self.r, off, &mut b, self.stop)?;
        Ok(b)
    }
    pub fn warn(&mut self, msg: impl Into<String>) {
        if self.catalog.warnings.len() < 64 {
            let mut text = msg.into();
            if text.len() > 1024 {
                text.truncate(text.floor_char_boundary(1024));
            }
            if !self.catalog.warnings.contains(&text) {
                self.catalog.warnings.push(text);
            }
        }
    }
    pub fn truncate(&mut self, msg: impl Into<String>) {
        self.catalog.truncated = true;
        self.warn(msg);
    }
    /// Called on recoverable per-entry errors. Cancellation and a reached
    /// global limit always propagate to the outer loop.
    pub fn skip(&mut self, context: &str, err: io::Error) -> io::Result<()> {
        if err.kind() == io::ErrorKind::Interrupted || self.stopped {
            return Err(err);
        }
        self.truncate(format!("{context} · {err}"));
        Ok(())
    }
    pub fn push(&mut self, e: Entry) -> io::Result<()> {
        check(self.stop)?;
        self.used = self.used.saturating_add(
            std::mem::size_of::<Entry>()
                + e.path.len()
                + e.name.len()
                + e.note.len()
                + e.recovery.reason.len()
                + e.modified.len()
                + e.created.len()
                + e.accessed.len()
                + e.attributes.len()
                + e.short_name.len()
                + e.decoded
                    .as_ref()
                    .map_or(0, |_| std::mem::size_of::<decoded::Stored>() + 16)
                + e.data.as_ref().map_or(0, |v| v.cost()),
        );
        if self.catalog.entries.len() >= self.opt.max_entries
            || self.used > self.opt.max_catalog_bytes
        {
            self.stopped = true;
            return Err(invalid("已达到目录条目数量或内存上限，结果已截断"));
        }
        self.catalog.entries.push(e);
        Ok(())
    }
    pub fn depth(&mut self, d: usize) -> bool {
        if d <= self.opt.max_depth.min(512) {
            true
        } else {
            self.truncate("已达到目录递归深度上限");
            false
        }
    }
    pub fn detail(&mut self, label: &str, value: impl ToString) {
        self.catalog
            .info
            .details
            .push((label.to_string(), value.to_string()));
    }
}

pub(super) fn read_exact_at<R: Read + Seek>(
    r: &mut R,
    abs: u64,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> io::Result<()> {
    check(stop)?;
    if r.seek(SeekFrom::Start(abs))? != abs {
        return Err(invalid("输入源定位不完整"));
    }
    for mut block in buf.chunks_mut(1 << 20) {
        while !block.is_empty() {
            check(stop)?;
            match r.read(block) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "源数据被截断")),
                Ok(n) if n <= block.len() => block = &mut block[n..],
                Ok(_) => return Err(invalid("输入源返回的长度异常")),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Window into a bitmap stored in a mapped file.
pub(super) struct Bitmap {
    pub map: Arc<Map>,
    pos: u64,
    bytes: Vec<u8>,
}
impl Bitmap {
    pub fn new(map: Arc<Map>) -> Self {
        Self {
            map,
            pos: 0,
            bytes: Vec::new(),
        }
    }
    /// Check that a consecutive range of bits is clear.
    pub fn free<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        start: u64,
        n: u64,
    ) -> io::Result<bool> {
        let end = add(start, n)?;
        require(end.div_ceil(8) <= self.map.size, "位图长度不足")?;
        let mut bit = start;
        while bit < end {
            let byte = bit / 8;
            if !(self.pos..self.pos + self.bytes.len() as u64).contains(&byte) {
                let start = byte & !65535;
                let len = (self.map.size - start).min(65536) as usize;
                let updated = s.map_bytes(&self.map, start, len)?;
                self.pos = start;
                self.bytes = updated;
            }
            let i = (byte - self.pos) as usize;
            if bit.is_multiple_of(8) && end - bit >= 8 {
                let take = ((end - bit) / 8).min((self.bytes.len() - i) as u64) as usize;
                if self.bytes[i..i + take].iter().any(|b| *b != 0) {
                    return Ok(false);
                }
                bit += take as u64 * 8;
            } else {
                if self.bytes[i] & (1 << (bit % 8)) != 0 {
                    return Ok(false);
                }
                bit += 1;
            }
        }
        Ok(true)
    }
    /// Count allocated (set) bits in `[start, start + n)` and report whether the
    /// first bit is set. Used to quantify overwrite risk for deleted candidates.
    pub fn conflicts<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        start: u64,
        n: u64,
    ) -> io::Result<(u64, bool)> {
        if n == 0 {
            return Ok((0, false));
        }
        let end = add(start, n)?;
        require(end.div_ceil(8) <= self.map.size, "位图长度不足")?;
        let mut bit = start;
        let mut used = 0u64;
        let mut first_used = false;
        while bit < end {
            let byte = bit / 8;
            if !(self.pos..self.pos + self.bytes.len() as u64).contains(&byte) {
                let win = byte & !65535;
                let len = (self.map.size - win).min(65536) as usize;
                let updated = s.map_bytes(&self.map, win, len)?;
                self.pos = win;
                self.bytes = updated;
            }
            let i = (byte - self.pos) as usize;
            if bit == start {
                first_used = self.bytes[i] & (1 << (bit % 8)) != 0;
            }
            if bit.is_multiple_of(8) && end - bit >= 8 {
                let take = ((end - bit) / 8).min((self.bytes.len() - i) as u64) as usize;
                for &b in &self.bytes[i..i + take] {
                    used += b.count_ones() as u64;
                }
                bit += take as u64 * 8;
            } else {
                if self.bytes[i] & (1 << (bit % 8)) != 0 {
                    used += 1;
                }
                bit += 1;
            }
        }
        Ok((used, first_used))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamps() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(-1), "1969-12-31 23:59:59 UTC");
        assert_eq!(utc(-11644473600), "1601-01-01 00:00:00 UTC");
        assert_eq!(utc(951782400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(253402300799), "9999-12-31 23:59:59 UTC");
        assert_eq!(utc(i64::MAX), "");
    }
    #[test]
    fn host_names() {
        assert_eq!(safe_filename(".."), "_");
        assert_eq!(safe_filename("NUL.txt"), "_NUL.txt");
        assert_eq!(safe_filename("test.bin:abc"), "test.bin_abc");
        assert_eq!(safe_filename("a/../x\\y"), "a_.._x_y");
        assert_eq!(safe_filename("COM1 .txt"), "_COM1 .txt");
        assert_eq!(safe_filename("正常.txt."), "正常.txt");
    }
}
