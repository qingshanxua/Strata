//! Directory import is staged on a disposable image, with a second filesystem
//! reader used to check every directory, length and file digest.
use crate::{flow::*, media::Stamp};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Tree {
    root: PathBuf,
    pub destination: String,
    dirs: Vec<String>,
    files: BTreeMap<String, (Stamp, u64)>,
    pub bytes: u64,
}
fn valid(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && name == volumes::safe_filename(name)
        && name.encode_utf16().count() <= 255
}
fn target(raw: &str) -> Result<String> {
    let clean = raw.trim().replace('\\', "/");
    let stripped = clean.trim_matches('/');
    ensure!(
        !stripped.is_empty() && stripped.split('/').all(valid),
        "请填写有效的新目录，如 /备份资料"
    );
    ensure!(stripped.encode_utf16().count() < 1024, "卷内目录路径过长");
    Ok(format!("/{stripped}"))
}
fn dir(path: &Path) -> Result<PathBuf> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.file_attributes() & 0x400 == 0,
        "请选择普通文件夹，跳过链接或重解析点"
    );
    let root = path.canonicalize()?;
    ensure!(root.parent().is_some(), "请选择一个子目录");
    Ok(root)
}
impl Tree {
    pub fn collect(source: &Path, destination: &str, m: &Meter) -> Result<Self> {
        let root = dir(source)?;
        let dest = target(destination)?;
        let mut tree = Self {
            root: root.clone(),
            destination: dest.clone(),
            dirs: vec![dest.clone()],
            files: BTreeMap::new(),
            bytes: 0,
        };
        m.begin("核对目录结构和文件大小", 0, false);
        let mut seen = BTreeSet::new();
        let mut pending = vec![(root, dest, 0usize)];
        let mut name_bytes = 0usize;
        while let Some((base, inside, depth)) = pending.pop() {
            m.check()?;
            ensure!(depth <= 64, "文件夹超过 64 层");
            for item in fs::read_dir(&base)? {
                m.check()?;
                let item = item?;
                let p = item.path();
                let md = p.symlink_metadata()?;
                ensure!(
                    md.file_attributes() & 0x400 == 0,
                    "包含链接或重解析点，请先移出 {}",
                    p.display()
                );
                let name = item
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("无法表示的 Unicode 名称"))?;
                ensure!(valid(&name), "卷内文件名无效 {name}");
                let relative = format!("{inside}/{name}");
                name_bytes = name_bytes.saturating_add(relative.len());
                ensure!(
                    relative.encode_utf16().count() < 1024 && name_bytes <= 16 << 20,
                    "路径太长或名称数据合计超过 16 MiB"
                );
                ensure!(
                    seen.insert(relative.to_lowercase()),
                    "目录里有大小写重名项 {relative}"
                );
                ensure!(seen.len() <= 20000, "每批最多导入 20,000 项");
                if md.is_dir() {
                    let child = dir(&p)?;
                    ensure!(child.starts_with(&tree.root), "子目录已不在所选来源内");
                    tree.dirs.push(relative.clone());
                    pending.push((child, relative, depth + 1));
                } else {
                    ensure!(md.is_file(), "只导入普通文件");
                    let stamp = Stamp::capture(p)?;
                    ensure!(stamp.path.starts_with(&tree.root), "文件已不在所选来源内");
                    tree.bytes = tree.bytes.checked_add(md.len()).context("文件总量溢出")?;
                    tree.files.insert(relative, (stamp, md.len()));
                }
                if seen.len() % 64 == 0 {
                    m.progress(seen.len() as u64, 0);
                }
            }
        }
        Ok(tree)
    }
    pub fn count(&self) -> (usize, usize) {
        (self.dirs.len(), self.files.len())
    }
    pub fn validate_destination(&self, p: &Path) -> Result<()> {
        ensure!(
            !p.parent()
                .context("目标目录无效")?
                .canonicalize()?
                .starts_with(&self.root),
            "另存工作镜像时请选来源文件夹之外的位置"
        );
        Ok(())
    }
    pub fn apply(
        &self,
        d: &mut layout::Disk,
        w: &mut File,
        id: u32,
        sector: u32,
        m: &Meter,
    ) -> Result<()> {
        let volume = d.partition(id)?;
        let start = volume.start * sector as u64;
        let len = volume.sectors * sector as u64;
        ensure!(self.bytes < len, "导入内容大于卷容量");
        let fresh = Self::collect(&self.root, &self.destination, m)?;
        ensure!(
            fresh.files.keys().eq(self.files.keys())
                && fresh.dirs.iter().collect::<BTreeSet<_>>()
                    == self.dirs.iter().collect::<BTreeSet<_>>()
                && fresh.bytes == self.bytes,
            "来源目录发生变化，请重新加入"
        );
        for (i, folder) in self.dirs.iter().enumerate() {
            m.check()?;
            if i == 0 {
                m.begin("建立卷内目录", self.dirs.len() as u64, false)
            }
            d.mkdir(w, id, folder).with_context(|| {
                format!("建立 {folder} 失败，目标目录需为新名称，父目录须已存在")
            })?;
            m.progress((i + 1) as u64, self.dirs.len() as u64);
        }
        let mut expected = BTreeMap::new();
        let mut written = 0;
        m.begin("写入文件夹并计算 SHA-256", self.bytes, true);
        for (name, (file, length)) in &self.files {
            m.check()?;
            let newer = fresh.files.get(name).context("文件清单变化")?;
            ensure!(file.path == newer.0.path, "文件身份变化");
            let input = file.open()?;
            ensure!(input.metadata()?.len() == *length, "文件长度有变化");
            let mut buffered = HashReader(input, Sha256::new(), 0);
            d.write_file(w, id, name, &mut buffered, *length, |n, _| {
                m.progress(written + n, self.bytes)
            })
            .with_context(|| format!("写入 {name} 失败"))?;
            ensure!(buffered.2 == *length, "源文件读取长度不足");
            file.open()?;
            expected.insert(name.to_lowercase(), (*length, hex(&buffered.1.finalize())));
            written += length;
        }
        ensure!(written == self.bytes, "写入总量不一致");
        w.sync_all()?;
        let mut directory = self
            .dirs
            .iter()
            .map(|p| p.to_lowercase())
            .collect::<BTreeSet<_>>();
        m.begin("回读文件和目录", self.bytes, true);
        let tree = volumes::scan(
            w,
            start,
            len,
            &volumes::ScanOptions {
                include_system: true,
                max_entries: 500000,
                ..Default::default()
            },
            &m.stop,
        )?;
        let mut done = 0;
        for e in tree.entries {
            m.check()?;
            let path = e.path.to_lowercase();
            if e.is_dir && !e.deleted {
                directory.remove(&path);
                continue;
            }
            if e.deleted {
                continue;
            }
            if let Some((length, sum)) = expected.remove(&path) {
                ensure!(e.size == length, "卷内文件长度变化 {}", e.path);
                let mut hash = DigestWriter(Sha256::new());
                let read = volumes::export_with_progress(w, &e, &mut hash, &m.stop, |n, _| {
                    m.progress(done + n, self.bytes);
                })?;
                ensure!(
                    read == length && hex(&hash.0.finalize()) == sum,
                    "卷内文件回读不符 {}",
                    e.path
                );
                done += read;
            }
        }
        ensure!(
            expected.is_empty() && directory.is_empty() && done == written,
            "文件夹回读缺少 {} 个文件和 {} 个目录",
            expected.len(),
            directory.len()
        );
        m.check()
    }
}
struct HashReader(File, Sha256, u64);
impl Read for HashReader {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(b)?;
        self.1.update(&b[..n]);
        self.2 += n as u64;
        Ok(n)
    }
}
struct DigestWriter(Sha256);
impl Write for DigestWriter {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
