use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub trait Input: Read + Seek + Send {}
impl<T: Read + Seek + Send> Input for T {}
pub type Reader = Box<dyn Input>;
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub step: String,
    pub done: u64,
    pub total: u64,
    pub bytes: bool,
    pub started: Option<Instant>,
    pub ticks: Vec<f32>,
}
#[derive(Clone, Default)]
pub struct Meter {
    pub stop: Arc<AtomicBool>,
    pub status: Arc<Mutex<Status>>,
}
impl Meter {
    pub fn check(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            bail!("已取消操作")
        }
        Ok(())
    }
    pub fn begin(&self, step: impl Into<String>, total: u64, bytes: bool) {
        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        *s = Status {
            step: step.into(),
            total,
            bytes,
            started: Some(Instant::now()),
            ..Default::default()
        };
    }
    pub fn progress(&self, done: u64, total: u64) -> bool {
        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.done = done;
        s.total = total;
        !self.stop.load(Ordering::Relaxed)
    }
    pub fn sample(&self, speed: f32) {
        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.ticks.push(speed);
        if s.ticks.len() > 160 {
            s.ticks.remove(0);
        }
    }
    pub fn now(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}
pub fn bytes(n: u64) -> String {
    size(n, false)
}
pub fn size(n: u64, decimal: bool) -> String {
    let k = if decimal { 1000. } else { 1024. };
    let units = if decimal {
        ["B", "KB", "MB", "GB", "TB", "PB", "EB"]
    } else {
        ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"]
    };
    let mut x = n as f64;
    let mut i = 0;
    while x >= k && i < 6 {
        x /= k;
        i += 1
    }
    if i == 0 || x.fract() < 0.001 {
        format!("{x:.0} {}", units[i])
    } else if x >= 100. {
        format!("{x:.1} {}", units[i])
    } else {
        format!("{x:.2} {}", units[i])
    }
}
pub fn quantity(v: &str) -> Result<u64> {
    let t = v.trim().replace([' ', ',', '_'], "");
    if let Some(n) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u64::from_str_radix(n, 16).context("十六进制数无效");
    }
    t.parse::<u64>()
        .with_context(|| format!("请输入非负整数，当前为「{t}」"))
}
pub fn decode_hex(v: &str) -> Result<Vec<u8>> {
    let clean = v
        .replace("0x", "")
        .replace("0X", "")
        .replace(|c: char| c.is_whitespace() || c == ',', "");
    ensure!(
        !clean.is_empty()
            && clean.len().is_multiple_of(2)
            && clean.is_ascii()
            && clean.len() <= 2 << 20,
        "十六进制请按两个字符一组，最多 1 MiB"
    );
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).context("存在无效的十六进制字符"))
        .collect()
}
pub fn hex(data: &[u8]) -> String {
    const TABLE: &[u8] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(data.len() * 2);
    for v in data {
        s.push(TABLE[(v / 16) as usize] as char);
        s.push(TABLE[(v % 16) as usize] as char)
    }
    s
}
pub fn regular(path: &Path) -> Result<File> {
    let s = path.to_string_lossy();
    ensure!(
        !s.starts_with(r"\\.\") && !s.starts_with(r"\\?\GLOBALROOT") && !s.starts_with(r"\??\"),
        "请选择普通文件"
    );
    ensure!(fs::metadata(path)?.is_file(), "输入必须是普通文件");
    let f = File::open(path).with_context(|| format!("打开 {} 失败", path.display()))?;
    ensure!(f.metadata()?.is_file(), "输入类型已改变");
    Ok(f)
}
pub fn read_limited(path: &Path, max: usize) -> Result<Vec<u8>> {
    let f = regular(path)?;
    ensure!(f.metadata()?.len() <= max as u64, "输入文件过大");
    let mut d = vec![];
    f.take(max as u64 + 1).read_to_end(&mut d)?;
    ensure!(d.len() <= max, "输入超出限制");
    Ok(d)
}
pub fn check_dest(path: &Path) -> Result<PathBuf> {
    let s = path.to_string_lossy();
    ensure!(
        !s.starts_with(r"\\.\") && !s.starts_with(r"\\?\GLOBALROOT") && !s.starts_with(r"\??\"),
        "输出必须是普通文件路径"
    );
    let name = path.file_name().context("请选择文件名")?.to_string_lossy();
    ensure!(
        !name.contains(':') && !name.ends_with([' ', '.']) && !name.is_empty(),
        "文件名无效"
    );
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    ensure!(dir.is_dir(), "目标目录不存在");
    let out = dir.join(name.as_ref());
    ensure!(!out.try_exists()?, "输出文件已经存在，请另选新文件名");
    Ok(out)
}
/// Moves a complete file or directory to a new name without allowing replacement.
pub fn publish(tmp: &Path, out: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (src, dst) = (wide(tmp), wide(out));
    ensure!(
        !src[..src.len() - 1].contains(&0) && !dst[..dst.len() - 1].contains(&0),
        "路径包含无效字符"
    );
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(src.as_ptr(), dst.as_ptr(), 0)
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("发布失败，输出文件可能已存在");
    }
    Ok(())
}
/// A completed file is published with a no-replace rename on the destination volume.
pub fn new_file<T>(path: &Path, op: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
    let dst = check_dest(path)?;
    let mut t = tempfile::Builder::new()
        .prefix(".strata-")
        .suffix(".part")
        .tempfile_in(dst.parent().unwrap())?;
    let result = op(t.as_file_mut())?;
    t.as_file().sync_all()?;
    t.persist_noclobber(dst)
        .map_err(|e| e.error)
        .context("另存失败，目标可能已存在")?;
    Ok(result)
}
pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    new_file(path, |out| Ok(out.write_all(data)?))
}
pub fn read_at<R: Read + Seek>(r: &mut R, start: u64, length: usize) -> Result<Vec<u8>> {
    r.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0; length];
    r.read_exact(&mut buf)?;
    Ok(buf)
}
pub fn fingerprint<R: Read + Seek>(r: &mut R, len: u64) -> Result<String> {
    let mut h = Sha256::new();
    h.update(len.to_le_bytes());
    let sz = len.min(16 * 1024);
    for pos in [0, (len - sz) / 2, len - sz] {
        h.update(read_at(r, pos, sz as usize)?)
    }
    Ok(hex(&h.finalize()))
}
pub fn hash_range<R: Read + Seek>(r: &mut R, start: u64, len: u64, m: &Meter) -> Result<String> {
    m.begin("计算 SHA-256", len, true);
    let mut h = Sha256::new();
    let mut done = 0;
    let mut buf = vec![0u8; 2 << 20];
    r.seek(SeekFrom::Start(start))?;
    while done < len {
        m.check()?;
        let n = (len - done).min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..n])
            .with_context(|| format!("读取偏移 {} 失败", start + done))?;
        h.update(&buf[..n]);
        done += n as u64;
        m.progress(done, len);
    }
    Ok(hex(&h.finalize()))
}
pub fn pump<R: Read + Seek, W: Write>(
    r: &mut R,
    start: u64,
    len: u64,
    w: &mut W,
    m: &Meter,
    step: &str,
) -> Result<String> {
    r.seek(SeekFrom::Start(start))?;
    let mut h = Sha256::new();
    let mut done = 0;
    let mut buf = vec![0; 2 << 20];
    m.begin(step, len, true);
    while done < len {
        m.check()?;
        let n = (len - done).min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..n])
            .with_context(|| format!("偏移 {} 读取失败", start + done))?;
        w.write_all(&buf[..n])?;
        h.update(&buf[..n]);
        done += n as u64;
        m.progress(done, len);
    }
    m.check()?;
    Ok(hex(&h.finalize()))
}
pub fn fill<W: Write + Seek>(w: &mut W, start: u64, len: u64, byte: u8, m: &Meter) -> Result<()> {
    w.seek(SeekFrom::Start(start))?;
    let buf = vec![byte; 1 << 20];
    let mut done = 0;
    m.begin("填充所选范围", len, true);
    while done < len {
        m.check()?;
        let n = (len - done).min(buf.len() as u64) as usize;
        w.write_all(&buf[..n])?;
        done += n as u64;
        m.progress(done, len);
    }
    Ok(())
}
pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_overwrite() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.img");
        assert!(
            new_file::<()>(&p, |f| {
                f.write_all(b"x")?;
                bail!("cancel")
            })
            .is_err()
        );
        assert!(!p.exists());
        save(&p, b"old").unwrap();
        assert!(save(&p, b"new").is_err());
        assert_eq!(fs::read(&p).unwrap(), b"old");
        assert_eq!(d.path().read_dir().unwrap().count(), 1);
    }
    #[test]
    fn safe_parse() {
        assert_eq!(quantity("0x20").unwrap(), 32);
        assert_eq!(decode_hex("0x03, ab F2").unwrap(), [3, 171, 242]);
        assert!(decode_hex("7中").is_err());
        assert!(decode_hex("6").is_err());
    }
}
