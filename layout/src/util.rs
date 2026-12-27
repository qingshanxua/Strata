use std::io::{self, Read, Result, Seek, SeekFrom, Write};
use uuid::Uuid;

pub(crate) fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub(crate) fn ensure(ok: bool, msg: impl Into<String>) -> Result<()> {
    if ok { Ok(()) } else { Err(bad(msg)) }
}

pub(crate) fn progress(cb: &mut impl FnMut(u64, u64) -> bool, done: u64, total: u64) -> Result<()> {
    if cb(done, total) {
        Ok(())
    } else {
        Err(io::Error::other("已取消，请丢弃尚未完成的镜像副本"))
    }
}

pub(crate) fn geometry(size: u64, ss: u32) -> Result<u64> {
    ensure(
        matches!(ss, 512 | 1024 | 2048 | 4096),
        "逻辑扇区必须为 512、1024、2048 或 4096 字节",
    )?;
    ensure(size >= u64::from(ss), "镜像不足一个逻辑扇区")?;
    Ok(size / u64::from(ss))
}

pub(crate) fn align(x: u64, by: u64) -> u64 {
    x.div_ceil(by) * by
}

pub(crate) fn get(r: &mut (impl Read + Seek), pos: u64, n: usize) -> Result<Vec<u8>> {
    r.seek(SeekFrom::Start(pos))?;
    let mut out = vec![0; n];
    r.read_exact(&mut out)?;
    Ok(out)
}

pub(crate) fn put(w: &mut (impl Write + Seek), pos: u64, data: &[u8]) -> Result<()> {
    w.seek(SeekFrom::Start(pos))?;
    w.write_all(data)
}

pub(crate) fn u16le(d: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(d[i..i + 2].try_into().unwrap())
}
pub(crate) fn u32le(d: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(d[i..i + 4].try_into().unwrap())
}
pub(crate) fn u64le(d: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
}
pub(crate) fn w16(d: &mut [u8], i: usize, v: u16) {
    d[i..i + 2].copy_from_slice(&v.to_le_bytes())
}
pub(crate) fn w32(d: &mut [u8], i: usize, v: u32) {
    d[i..i + 4].copy_from_slice(&v.to_le_bytes())
}
pub(crate) fn w64(d: &mut [u8], i: usize, v: u64) {
    d[i..i + 8].copy_from_slice(&v.to_le_bytes())
}

pub(crate) fn utf16(d: &[u8]) -> String {
    let words: Vec<u16> = d
        .as_chunks::<2>()
        .0
        .iter()
        .map(|x| u16le(x, 0))
        .take_while(|&w| w != 0)
        .collect();
    String::from_utf16_lossy(&words)
}
pub(crate) fn label8(d: &[u8]) -> String {
    let end = d.iter().position(|&x| x == 0).unwrap_or(d.len());
    String::from_utf8_lossy(&d[..end]).trim_end().to_owned()
}

pub(crate) fn guid(d: &[u8], i: usize) -> String {
    Uuid::from_bytes_le(d[i..i + 16].try_into().unwrap())
        .hyphenated()
        .to_string()
        .to_ascii_uppercase()
}
pub(crate) fn parse_guid(s: &str) -> Result<[u8; 16]> {
    let id = Uuid::parse_str(s.trim()).map_err(|_| bad(format!("无效的 GUID {s}")))?;
    ensure(!id.is_nil(), "GUID 不可全为零")?;
    Ok(id.to_bytes_le())
}
pub(crate) fn new_guid() -> String {
    Uuid::new_v4().hyphenated().to_string().to_ascii_uppercase()
}
pub(crate) fn serial() -> u32 {
    u32le(Uuid::new_v4().as_bytes(), 0).max(1)
}
pub(crate) fn parse_hex(s: &str) -> Result<u32> {
    let s = s.trim();
    u32::from_str_radix(
        s.strip_prefix("0x")
            .or_else(|| s.strip_prefix("0X"))
            .unwrap_or(s),
        16,
    )
    .map_err(|_| bad(format!("无效的十六进制值 {s}")))
}

/// A seekable view with hard EOF and write barriers at the partition boundaries.
/// Position is local to the view and does not depend on another consumer's last seek.
pub(crate) struct Region<'a, R> {
    inner: &'a mut R,
    start: u64,
    len: u64,
    off: u64,
    callback: Option<&'a mut dyn FnMut(u64, u64) -> bool>,
    written: u64,
    cancelled: bool,
}
impl<'a, R> Region<'a, R> {
    pub fn new(inner: &'a mut R, start: u64, len: u64) -> Self {
        Self {
            inner,
            start,
            len,
            off: 0,
            callback: None,
            written: 0,
            cancelled: false,
        }
    }
    pub fn observe(&mut self, cb: &'a mut dyn FnMut(u64, u64) -> bool) {
        self.callback = Some(cb);
    }
}
impl<R: Read + Seek> Read for Region<'_, R> {
    fn read(&mut self, b: &mut [u8]) -> Result<usize> {
        let n = self.len.saturating_sub(self.off).min(b.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.inner.seek(SeekFrom::Start(self.start + self.off))?;
        let got = self.inner.read(&mut b[..n])?;
        self.off += got as u64;
        Ok(got)
    }
}
impl<R: Write + Seek> Write for Region<'_, R> {
    fn write(&mut self, b: &[u8]) -> Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        ensure(
            b.len() as u64 <= self.len.saturating_sub(self.off),
            "写入超出分区边界",
        )?;
        if let Some(cb) = self.callback.as_deref_mut()
            && (self.cancelled || !cb(self.written.min(self.len.saturating_sub(1)), self.len))
        {
            self.cancelled = true;
            return Err(io::Error::other("已取消，请丢弃尚未完成的镜像副本"));
        }
        self.inner.seek(SeekFrom::Start(self.start + self.off))?;
        let n = self.inner.write(b)?;
        self.off += n as u64;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
}
impl<R> Seek for Region<'_, R> {
    fn seek(&mut self, p: SeekFrom) -> Result<u64> {
        let off = match p {
            SeekFrom::Start(s) => Some(s),
            SeekFrom::Current(x) => self.off.checked_add_signed(x),
            SeekFrom::End(x) => self.len.checked_add_signed(x),
        };
        self.off = off
            .filter(|x| *x <= self.len)
            .ok_or_else(|| bad("定位超出分区边界"))?;
        Ok(self.off)
    }
}
