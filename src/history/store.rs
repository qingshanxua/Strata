//! Content-addressed, bounded, independent DEFLATE objects. The final point is the
//! commit record. An interrupted capture can leave reusable, unreferenced blocks.
use super::*;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use std::{
    fs::OpenOptions,
    io::Cursor,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
};

const MARK: &[u8] = b"Strata File History\r\n1\r\n";
const TOP: &str = "StrataHistory";
const MAX: usize = 64 << 20;
pub(super) const UNIT: usize = 1 << 20;
pub(super) const LIMIT: usize = 600_000;
const REPARSE: u32 = 0x400;

fn directory(p: &Path) -> Result<PathBuf> {
    let md = p.symlink_metadata()?;
    ensure!(
        md.is_dir() && md.file_attributes() & REPARSE == 0,
        "备份库应为普通目录，链接或重解析点已被拦截"
    );
    Ok(p.canonicalize()?)
}
fn child(parent: &Path, name: &str) -> Result<PathBuf> {
    let sub = directory(&parent.join(name))?;
    ensure!(sub.parent() == Some(parent), "备份子目录已指向其他位置");
    Ok(sub)
}
fn bytes_of(p: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut b = Vec::new();
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(0x00200000)
        .open(p)?;
    let md = input.metadata()?;
    ensure!(
        md.is_file() && md.file_attributes() & REPARSE == 0 && md.len() <= limit as u64,
        "备份文件类型或大小不符"
    );
    input.take(limit as u64 + 1).read_to_end(&mut b)?;
    ensure!(b.len() as u64 == md.len(), "备份文件在读取过程中发生变化");
    Ok(b)
}
pub(super) fn valid_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c))
}
pub(super) fn hash(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}
fn digest(id: &str) -> Result<&str> {
    let (time, h) = id.split_once('-').context("时间点编号格式不符")?;
    ensure!(
        time.len() == 17 && time.bytes().all(|c| c.is_ascii_digit()) && valid_hash(h),
        "时间点编号格式不符"
    );
    Ok(h)
}

#[derive(Clone, Debug)]
pub(super) struct Repository {
    root: PathBuf,
}
impl Repository {
    pub(super) fn open(parent: &Path, create: bool) -> Result<Self> {
        let top = directory(parent)?;
        let path = top.join(TOP);
        if create && !path.try_exists()? {
            let staged = tempfile::Builder::new()
                .prefix(".history-")
                .tempdir_in(&top)?;
            fs::create_dir(staged.path().join("blocks"))?;
            fs::create_dir(staged.path().join("points"))?;
            save(&staged.path().join("FORMAT"), MARK)?;
            publish(staged.path(), &path)?;
        }
        let root =
            child(&top, TOP).context("请选取含 StrataHistory 的上级文件夹，或先创建时间点")?;
        ensure!(
            bytes_of(&root.join("FORMAT"), 1024)? == MARK,
            "目录并非盘序 v1 文件备份库"
        );
        child(&root, "points")?;
        child(&root, "blocks")?;
        Ok(Repository { root })
    }
    fn verify_base(&self, sub: &str) -> Result<PathBuf> {
        ensure!(directory(&self.root)? == self.root, "备份目录发生变化");
        child(&self.root, sub)
    }
    pub(super) fn outside(&self, dst: &Path) -> Result<PathBuf> {
        let out = check_dest(dst)?;
        ensure!(!out.starts_with(&self.root), "输出位置请选备份库以外的路径");
        Ok(out)
    }
    pub(super) fn ids(&self, m: &Meter) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for f in self.verify_base("points")?.read_dir()? {
            m.check()?;
            let name = f?.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".sfp")) {
                ensure!(ids.len() < 4096, "时间点数量超过 4096");
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        Ok(ids)
    }
    pub(super) fn load(&self, id: &str) -> Result<Point> {
        let sum = digest(id)?;
        let path = self.verify_base("points")?.join(format!("{id}.sfp"));
        let data = bytes_of(&path, MAX).context("读取时间点清单失败")?;
        ensure!(hash(&data) == sum, "时间点清单摘要错误");
        let point: Point = serde_json::from_slice(&data)?;
        point.validate()?;
        ensure!(point.id(sum)? == id, "时间点日期不符");
        Ok(point)
    }
    pub(super) fn commit(&self, p: &Point, m: &Meter) -> Result<String> {
        p.validate()?;
        let data = serde_json::to_vec(p)?;
        ensure!(data.len() <= MAX, "备份清单超过 64 MiB");
        let id = p.id(&hash(&data))?;
        let dest = self.verify_base("points")?.join(format!("{id}.sfp"));
        m.check()?;
        new_file(&dest, |f| {
            f.write_all(&data)?;
            f.sync_all()?;
            f.rewind()?;
            let mut h = Sha256::new();
            io::copy(f, &mut h)?;
            ensure!(hex(&h.finalize()) == digest(&id)?, "清单回读失败");
            m.check()
        })?;
        Ok(id)
    }
    fn block_path(&self, sum: &str, create: bool) -> Result<PathBuf> {
        ensure!(valid_hash(sum), "备份块编号无效");
        let base = self.verify_base("blocks")?;
        let sub = &sum[..2];
        if create {
            match fs::create_dir(base.join(sub)) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(child(&base, sub)?.join(format!("{sum}.sfb")))
    }
    pub(super) fn read(&self, sum: &str, n: usize) -> Result<Vec<u8>> {
        ensure!((1..=UNIT).contains(&n), "数据块长度越界");
        let data = bytes_of(&self.block_path(sum, false)?, UNIT + 1)
            .with_context(|| format!("读取备份块失败 {}", &sum[..12]))?;
        let (&tag, body) = data.split_first().context("空备份块")?;
        let raw = match tag {
            0 => body.to_vec(),
            1 => {
                let mut decoder = ZlibDecoder::new(body);
                let mut plain = Vec::with_capacity(n);
                decoder
                    .by_ref()
                    .take(n as u64 + 1)
                    .read_to_end(&mut plain)?;
                ensure!(
                    decoder.total_in() == body.len() as u64,
                    "压缩块末尾有额外数据"
                );
                plain
            }
            _ => anyhow::bail!("备份块类型不符"),
        };
        ensure!(
            raw.len() == n && hash(&raw) == sum,
            "备份块长度或 SHA-256 不符 {}",
            &sum[..12]
        );
        Ok(raw)
    }
    fn put(&self, b: &[u8], stats: &mut Stats) -> Result<String> {
        ensure!(stats.count < LIMIT, "备份超过 60 万个数据块");
        let sum = hash(b);
        let p = self.block_path(&sum, true)?;
        if !p.try_exists()? {
            let mut writer = ZlibEncoder::new(Vec::new(), Compression::fast());
            writer.write_all(b)?;
            let packed = writer.finish()?;
            let (tag, out) = if packed.len() < b.len() {
                (1, packed.as_slice())
            } else {
                (0, b)
            };
            let res = new_file(&p, |f| {
                f.write_all(&[tag])?;
                f.write_all(out)?;
                Ok(())
            });
            match res {
                Ok(()) => {
                    stats.packed += 1 + out.len() as u64;
                    stats.added += b.len() as u64;
                }
                Err(_) if p.try_exists()? => (),
                Err(e) => return Err(e),
            }
        }
        self.read(&sum, b.len())?;
        stats.count += 1;
        Ok(sum)
    }
    pub(super) fn remove_point(&self, id: &str) -> Result<()> {
        digest(id)?;
        let points = self.verify_base("points")?;
        let path = points.join(format!("{id}.sfp"));
        let md = path.symlink_metadata()?;
        ensure!(
            md.is_file() && md.file_attributes() & REPARSE == 0,
            "拒绝删除非普通时间点文件"
        );
        fs::remove_file(&path)?;
        Ok(())
    }
    pub(super) fn gc_unused_blocks(
        &self,
        live: &BTreeSet<String>,
        m: &Meter,
    ) -> Result<(usize, u64)> {
        let base = self.verify_base("blocks")?;
        let mut removed = 0usize;
        let mut reclaimed = 0u64;
        for bucket in base.read_dir()? {
            m.check()?;
            let bucket = bucket?;
            let bname = bucket.file_name();
            let Some(s) = bname.to_str() else { continue };
            if s.len() != 2
                || !s
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c))
            {
                continue;
            }
            let sub = child(&base, s)?;
            for entry in sub.read_dir()? {
                m.check()?;
                let entry = entry?;
                let fname = entry.file_name();
                let Some(stem) = fname.to_str().and_then(|n| n.strip_suffix(".sfb")) else {
                    continue;
                };
                if !valid_hash(stem) || live.contains(stem) {
                    continue;
                }
                let p = entry.path();
                let md = p.symlink_metadata()?;
                ensure!(
                    md.is_file() && md.file_attributes() & REPARSE == 0,
                    "拒绝清理非普通备份块文件"
                );
                let sz = md.len();
                fs::remove_file(&p)?;
                removed += 1;
                reclaimed = reclaimed.saturating_add(sz);
            }
        }
        Ok((removed, reclaimed))
    }
}
#[derive(Default)]
pub(super) struct Stats {
    pub packed: u64,
    pub added: u64,
    count: usize,
}
pub(super) struct Sink<'a> {
    repo: &'a Repository,
    stats: &'a mut Stats,
    meter: &'a Meter,
    buf: Vec<u8>,
    blocks: Vec<String>,
}
impl<'a> Sink<'a> {
    pub(super) fn new(repo: &'a Repository, stats: &'a mut Stats, meter: &'a Meter) -> Self {
        Self {
            repo,
            stats,
            meter,
            buf: Vec::new(),
            blocks: Vec::new(),
        }
    }
    fn drain(&mut self) -> Result<()> {
        self.meter.check()?;
        if !self.buf.is_empty() {
            self.blocks.push(self.repo.put(&self.buf, self.stats)?);
            self.buf.clear();
        }
        Ok(())
    }
    pub(super) fn finish(mut self) -> Result<Vec<String>> {
        self.drain()?;
        Ok(self.blocks)
    }
}
impl Write for Sink<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = b.len().min(UNIT - self.buf.len());
        self.buf.extend_from_slice(&b[..n]);
        if self.buf.len() == UNIT {
            self.drain().map_err(io::Error::other)?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub(super) struct Contents<'a> {
    repo: &'a Repository,
    row: &'a Item,
    index: usize,
    buf: Cursor<Vec<u8>>,
    meter: &'a Meter,
}
impl<'a> Contents<'a> {
    pub(super) fn new(repo: &'a Repository, row: &'a Item, meter: &'a Meter) -> Self {
        Self {
            repo,
            row,
            meter,
            buf: Cursor::new(Vec::new()),
            index: 0,
        }
    }
}
impl Read for Contents<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.buf.position() == self.buf.get_ref().len() as u64 {
            let Some(sum) = self.row.blocks.get(self.index) else {
                return Ok(0);
            };
            self.meter.check().map_err(io::Error::other)?;
            let n = (self.row.size - self.index as u64 * UNIT as u64).min(UNIT as u64) as usize;
            self.buf = Cursor::new(self.repo.read(sum, n).map_err(io::Error::other)?);
            self.index += 1;
        }
        self.buf.read(out)
    }
}
