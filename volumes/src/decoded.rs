//! Bounded byte windows for copy-on-write filesystems.
use super::*;
pub(super) type ReadAt<'a> = dyn FnMut(u64, &mut [u8]) -> io::Result<()> + 'a;
pub(super) struct Window<'a> {
    pub(super) len: u64,
    pub(super) pos: u64,
    pub(super) read_at: &'a mut ReadAt<'a>,
}
impl Read for Window<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.len.saturating_sub(self.pos).min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        // Prevent std::io::read_exact from retrying user cancellation.
        (self.read_at)(self.pos, &mut buf[..n]).map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                io::Error::other(e)
            } else {
                e
            }
        })?;
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Window<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(v) => Some(v),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| invalid("定位超出卷边界"))?;
        // Sparse mirror probes past EOF succeed as logical seeks only. Reads
        // there return zero bytes without ever positioning the underlying input.
        self.pos = at;
        Ok(at)
    }
}

#[derive(Clone, Debug)]
pub(super) enum Stored {
    Btrfs(btrfs::Locator),
    Apfs(apfs::Locator),
}
impl Stored {
    pub fn size(&self) -> u64 {
        match self {
            Self::Btrfs(v) => v.size(),
            Self::Apfs(v) => v.size(),
        }
    }
    pub fn copy<R: Read + Seek, W: Write, F: FnMut(u64, u64)>(
        &self,
        r: &mut R,
        out: &mut W,
        start: u64,
        n: u64,
        stop: &AtomicBool,
        notify: F,
    ) -> io::Result<u64> {
        match self {
            Self::Btrfs(v) => v.copy(r, out, start, n, stop, notify),
            Self::Apfs(v) => v.copy(r, out, start, n, stop, notify),
        }
    }
}

pub(super) fn stream<W: Write, F: FnMut(u64, u64)>(
    out: &mut W,
    start: u64,
    n: u64,
    stop: &AtomicBool,
    mut notify: F,
    mut read: impl FnMut(u64, &mut [u8]) -> io::Result<usize>,
) -> io::Result<u64> {
    notify(0, n);
    let mut buf = vec![0; n.min(1 << 20) as usize];
    let mut done = 0;
    while done < n {
        check(stop)?;
        let amount = (n - done).min(buf.len() as u64) as usize;
        let got = read(start + done, &mut buf[..amount])?;
        require(got == amount, "文件读取返回的数据长度不足")?;
        check(stop)?;
        out.write_all(&buf[..got])?;
        done += got as u64;
        notify(done, n);
    }
    check(stop)?;
    out.flush()?;
    Ok(done)
}
