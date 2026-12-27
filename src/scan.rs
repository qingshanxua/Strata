use crate::flow::*;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    time::Instant,
};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Span {
    pub start: u64,
    pub len: u64,
}
impl Span {
    pub fn new(start: u64, len: u64, total: u64) -> Result<Self> {
        ensure!(
            len > 0 && start.checked_add(len).is_some_and(|s| s <= total),
            "所选范围超出介质或长度为零"
        );
        Ok(Self { start, len })
    }
}
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub bytes: u64,
    pub failed: u64,
    pub failures: Vec<Span>,
    pub overflow: bool,
    pub hist: [u64; 6],
    pub elapsed: f64,
    pub speeds: Vec<f32>,
    pub cells: Vec<u8>,
    pub max_ms: f64,
    pub slowest: u64,
    pub sha256: String,
    pub warning: String,
}
impl Report {
    pub fn mib(&self) -> f64 {
        self.bytes as f64 / (1024. * 1024.) / self.elapsed.max(0.000001)
    }
    fn bad(&mut self, start: u64, len: u64) {
        self.failed += len;
        if let Some(p) = self.failures.last_mut() {
            if p.start + p.len == start {
                p.len += len;
                return;
            }
            if start + len == p.start {
                p.start = start;
                p.len += len;
                return;
            }
        }
        if self.failures.len() < 20000 {
            self.failures.push(Span { start, len })
        } else {
            self.overflow = true
        }
    }
    pub fn csv(&self, sector: u32) -> String {
        let mut s = "\u{feff}起始字节,长度字节,开始LBA,结束LBA\n".to_string();
        let sec = sector.max(1) as u64;
        for f in &self.failures {
            s.push_str(&format!(
                "{},{},{},{}\n",
                f.start,
                f.len,
                f.start / sec,
                (f.start + f.len - 1) / sec
            ))
        }
        if self.overflow {
            s.push_str("范围过多，后续已省略,,,\n")
        }
        s
    }
}
#[derive(Clone, Debug)]
pub struct Options {
    pub sector: u32,
    pub block: usize,
    pub reverse: bool,
    pub skip: bool,
    pub retries: u8,
    pub verify: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            sector: 512,
            block: 1 << 20,
            reverse: false,
            skip: false,
            retries: 0,
            verify: true,
        }
    }
}
fn exact<R: Read + Seek>(r: &mut R, at: u64, b: &mut [u8]) -> std::io::Result<()> {
    r.seek(SeekFrom::Start(at))?;
    r.read_exact(b)
}
pub(crate) fn salvage<R: Read + Seek>(
    r: &mut R,
    at: u64,
    b: &mut [u8],
    o: &Options,
    m: &Meter,
    rep: &mut Report,
    depth: usize,
) -> Result<()> {
    m.check()?;
    let mut error = match exact(r, at, b) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    if !o.skip {
        return Err(error).with_context(|| format!("起始字节 {at} 读取失败"));
    }
    if !matches!(
        error.kind(),
        std::io::ErrorKind::Other
            | std::io::ErrorKind::InvalidData
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::TimedOut
    ) && !matches!(
        error.raw_os_error(),
        Some(23 | 27 | 30 | 1117 | 121 | 483 | 1392 | 1393 | 323)
    ) {
        return Err(error).context("设备或权限异常，已停止");
    }
    let sector = o.sector as usize;
    if b.len() > sector && depth < 24 {
        let k = (b.len() / sector / 2).max(1) * sector;
        let (lo, hi) = b.split_at_mut(k);
        salvage(r, at, lo, o, m, rep, depth + 1)?;
        salvage(r, at + k as u64, hi, o, m, rep, depth + 1)?;
    } else {
        for _ in 0..o.retries.min(4) {
            m.check()?;
            match exact(r, at, b) {
                Ok(()) => return Ok(()),
                Err(e) => error = e,
            }
        }
        b.fill(0);
        rep.bad(at, b.len() as u64);
        if rep.warning.is_empty() {
            rep.warning = format!("读取失败的范围已标记，首个错误为 {error}")
        }
    }
    Ok(())
}
/// A read test when out is None. Otherwise copy bytes into a new seekable file.
pub fn walk<R: Read + Seek>(
    r: &mut R,
    range: Span,
    mut out: Option<&mut File>,
    o: &Options,
    m: &Meter,
) -> Result<Report> {
    ensure!(
        range.len > 0 && range.start.checked_add(range.len).is_some(),
        "无效范围"
    );
    ensure!(
        (512..=65536).contains(&o.sector) && o.sector.is_power_of_two(),
        "不支持此扇区大小"
    );
    let block = o.block.clamp(o.sector as usize, 8 << 20) / o.sector as usize * o.sector as usize;
    if let Some(w) = out.as_mut() {
        ensure!(w.metadata()?.len() == 0, "目标应为空文件");
        w.set_len(range.len)?;
    }
    let mut report = Report::default();
    let count = range.len.div_ceil(block as u64);
    let cells = count.min(1200) as usize;
    report.cells = vec![0; cells];
    let samples = count.min(128) as usize;
    let mut speed_len = vec![0u64; samples];
    let mut speed_time = vec![0f64; samples];
    let mut buf = vec![0u8; block];
    let start = Instant::now();
    m.begin(
        if out.is_some() {
            "逐块克隆"
        } else {
            "只读检测"
        },
        range.len,
        true,
    );
    let mut last = Instant::now();
    let mut last_n = 0;
    let mut digest = sha2::Sha256::default();
    use sha2::Digest;
    for t in 0..count {
        m.check()?;
        let idx = if o.reverse { count - 1 - t } else { t };
        let off = idx * block as u64;
        let n = (range.len - off).min(block as u64) as usize;
        let begin = Instant::now();
        let prev = report.failed;
        salvage(r, range.start + off, &mut buf[..n], o, m, &mut report, 0)?;
        let secs = begin.elapsed().as_secs_f64().max(0.0000001);
        let ms = secs * 1000.;
        let class = if report.failed != prev {
            5
        } else if ms < 5. {
            0
        } else if ms < 20. {
            1
        } else if ms < 100. {
            2
        } else if ms < 500. {
            3
        } else {
            4
        };
        if ms > report.max_ms {
            report.max_ms = ms;
            report.slowest = range.start + off;
        }
        report.hist[class] += 1;
        let cell = (idx as u128 * cells as u128 / count as u128) as usize;
        report.cells[cell] = report.cells[cell].max(class as u8 + 1);
        let si = (idx as u128 * samples as u128 / count as u128) as usize;
        speed_len[si] += n as u64;
        speed_time[si] += secs;
        if let Some(w) = out.as_mut() {
            w.seek(SeekFrom::Start(off))?;
            w.write_all(&buf[..n])?;
            if o.verify {
                digest.update(&buf[..n])
            }
        }
        report.bytes += n as u64;
        m.progress(report.bytes, range.len);
        if last.elapsed().as_millis() > 240 || t + 1 == count {
            m.sample(
                ((report.bytes - last_n) as f64 / last.elapsed().as_secs_f64().max(1e-6) / 1048576.)
                    as f32,
            );
            last = Instant::now();
            last_n = report.bytes;
        }
    }
    report.elapsed = start.elapsed().as_secs_f64();
    report.speeds = speed_time
        .into_iter()
        .zip(speed_len)
        .map(|(t, n)| (n as f64 / t.max(1e-6) / 1048576.) as f32)
        .collect();
    if let Some(w) = out {
        w.sync_all()?;
        if o.verify {
            m.begin("回读校验克隆结果", range.len, true);
            let mut readback = sha2::Sha256::new();
            for t in 0..count {
                m.check()?;
                let idx = if o.reverse { count - 1 - t } else { t };
                let off = idx * block as u64;
                let n = (range.len - off).min(block as u64) as usize;
                exact(w, off, &mut buf[..n])?;
                readback.update(&buf[..n]);
                m.progress(((t + 1) * block as u64).min(range.len), range.len);
            }
            let check = readback.finalize();
            ensure!(check == digest.finalize(), "克隆回读校验未通过");
            report.sha256 = if o.reverse {
                hash_range(w, 0, range.len, m)?
            } else {
                hex(&check)
            };
        }
        if report.failed > 0 {
            report.warning = format!(
                "{} 存在读取错误，克隆结果相应位置补零。{}",
                bytes(report.failed),
                report.warning
            );
        }
    }
    m.check()?;
    Ok(report)
}
pub fn find<R: Read + Seek>(
    r: &mut R,
    range: Span,
    needle: &[u8],
    max: usize,
    m: &Meter,
) -> Result<Vec<u64>> {
    ensure!(
        !needle.is_empty() && needle.len() <= 1 << 20,
        "请输入 1 字节至 1 MiB 范围的查找内容"
    );
    ensure!(range.start.checked_add(range.len).is_some(), "超出范围");
    m.begin("查找字节序列", range.len, true);
    r.seek(SeekFrom::Start(range.start))?;
    let mut b = vec![0u8; (2 << 20) + needle.len()];
    let mut done = 0;
    let mut tail = 0;
    let mut results = vec![];
    let pat = memchr::memmem::Finder::new(needle);
    while done < range.len {
        m.check()?;
        let n = (range.len - done).min(2 << 20) as usize;
        r.read_exact(&mut b[tail..tail + n])?;
        let mut begin = 0;
        while let Some(at) = pat.find(&b[begin..tail + n]) {
            begin += at;
            results.push(range.start + done - tail as u64 + begin as u64);
            if results.len() >= max.clamp(1, 100000) {
                return Ok(results);
            }
            begin += 1;
        }
        done += n as u64;
        let next = (needle.len() - 1).min(tail + n);
        b.copy_within(tail + n - next..tail + n, 0);
        tail = next;
        m.progress(done, range.len);
    }
    Ok(results)
}
pub fn compare<A: Read + Seek, B: Read + Seek>(
    a: &mut A,
    b: &mut B,
    s: Span,
    m: &Meter,
) -> Result<Report> {
    let len = s.len;
    let mut report = Report::default();
    let mut x = vec![0u8; 1 << 20];
    let mut y = x.clone();
    a.seek(SeekFrom::Start(s.start))?;
    b.seek(SeekFrom::Start(0))?;
    m.begin("逐字节比对", len, true);
    while report.bytes < len {
        m.check()?;
        let n = (len - report.bytes).min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            let mut i = 0;
            while i < n {
                if x[i] != y[i] {
                    let lo = i;
                    while i < n && x[i] != y[i] {
                        i += 1
                    }
                    report.bad(s.start + report.bytes + lo as u64, (i - lo) as u64)
                } else {
                    i += 1
                }
            }
        }
        report.bytes += n as u64;
        m.progress(report.bytes, len);
    }
    if b.read(&mut [0])? > 0 {
        bail!("对比文件大于所选范围，请选择等长文件")
    }
    Ok(report)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor};
    struct Fault(Cursor<Vec<u8>>);
    impl Read for Fault {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let p = self.0.position();
            if p < 1536 && p + b.len() as u64 > 1024 {
                return Err(io::Error::other("bad"));
            }
            self.0.read(b)
        }
    }
    impl Seek for Fault {
        fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
            self.0.seek(p)
        }
    }
    #[test]
    fn bad_range_and_reverse() {
        let d = vec![11; 7301];
        let mut f = Fault(Cursor::new(d.clone()));
        let mut w = tempfile::tempfile().unwrap();
        let op = Options {
            skip: true,
            reverse: true,
            block: 2048,
            ..Default::default()
        };
        let rep = walk(
            &mut f,
            Span {
                start: 0,
                len: 7301,
            },
            Some(&mut w),
            &op,
            &Meter::default(),
        )
        .unwrap();
        let mut expected = d;
        expected[1024..1536].fill(0);
        assert_eq!(rep.failed, 512);
        assert_eq!(rep.failures[0].start, 1024);
        assert_eq!(read_at(&mut w, 0, 7301).unwrap(), expected);
        assert_eq!(rep.sha256.len(), 64);
    }
    #[test]
    fn boundary() {
        let mut v = vec![1; (2 << 20) + 14];
        let p = (2 << 20) - 2;
        v[p..p + 4].fill(22);
        let n = v.len();
        assert_eq!(
            find(
                &mut Cursor::new(v),
                Span {
                    start: 0,
                    len: n as u64
                },
                &[22, 22, 22],
                10,
                &Meter::default()
            )
            .unwrap(),
            [p as u64, p as u64 + 1]
        );
    }
}
