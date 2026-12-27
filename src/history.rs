//! Incremental data-file restore points on an ordinary Windows folder.
//! Every point is self-contained except for the shared, immutable block store.
//! Contents, Unicode names and empty directories only. No system-state semantics.
mod store;
use crate::{
    flow::*,
    media::{Media, Source},
    scan::Span,
};
use anyhow::{Context, Result, ensure};
use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};
use store::{Contents, Repository, Sink, Stats, UNIT};

const MAXROWS: usize = 50_000;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub hash: String,
    blocks: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    version: u32,
    nonce: String,
    time_ms: i64,
    title: String,
    fs: String,
    capacity: u64,
    bytes: u64,
    added: u64,
    packed: u64,
    items: Vec<Item>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub id: String,
    pub when: String,
    pub title: String,
    pub fs: String,
    pub capacity: u64,
    pub bytes: u64,
    pub files: usize,
    pub dirs: usize,
    pub added: u64,
    pub packed: u64,
}
impl Summary {
    pub fn describe(&self) -> String {
        format!(
            "{} · {} · {} 个文件 / {} 个目录 · {} · 复用 {} · 新增写入 {}",
            self.when,
            self.title,
            self.files,
            self.dirs,
            bytes(self.bytes),
            bytes(self.bytes - self.added),
            bytes(self.packed)
        )
    }
}
#[derive(Debug)]
pub struct Snapshot {
    repo: Repository,
    point: Point,
    pub summary: Summary,
}
fn valid_title(title: &str) -> bool {
    !title.trim().is_empty()
        && title.chars().count() <= 80
        && !title
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}
fn ordinary(path: &str) -> bool {
    let Some(rel) = path.strip_prefix('/') else {
        return false;
    };
    let first = rel
        .split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !matches!(
        first.as_str(),
        "windows"
            | "boot"
            | "efi"
            | "bootmgr"
            | "system volume information"
            | "hiberfil.sys"
            | "pagefile.sys"
            | "swapfile.sys"
            | "recovery"
            | "$recycle.bin"
            | "lost+found"
    ) && rel.encode_utf16().count() < 1024
        && rel.split('/').count() <= 64
        && rel
            .split('/')
            .all(|s| !s.is_empty() && s != ".." && s != "." && volumes::safe_filename(s) == s)
}
fn file_system(fs: &str) -> bool {
    matches!(
        fs,
        "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS" | "ext2" | "ext3" | "ext4"
    )
}
pub(super) fn writable_file_system(fs: &str) -> bool {
    matches!(fs, "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS")
}
fn limits(items: &[Item]) -> Result<u64> {
    ensure!(items.len() <= MAXROWS, "文件或目录超过 50,000 项");
    let mut size = 0u64;
    let mut count = 0u64;
    let mut path_bytes = 0usize;
    let mut dirs = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for item in items {
        let path = &item.path;
        path_bytes = path_bytes.saturating_add(path.len());
        ensure!(path_bytes <= 16 << 20, "文件路径清单已超过限制");
        ensure!(
            ordinary(path),
            "只接受普通安全数据路径，检测到系统项、数据流或异常名称 {path}"
        );
        let (parent, _) = path.rsplit_once('/').context("缺少路径")?;
        ensure!(
            parent.is_empty() || dirs.contains(parent),
            "上级目录缺失 {path}"
        );
        ensure!(seen.insert(path.to_lowercase()), "文件名重复 {path}");
        if item.dir {
            dirs.insert(path.as_str());
            ensure!(
                item.size == 0 && item.blocks.is_empty() && item.hash.is_empty(),
                "目录含非预期数据"
            );
        } else {
            size = size.checked_add(item.size).context("总量溢出")?;
            count = count
                .checked_add(item.size.div_ceil(UNIT as u64))
                .context("块数量溢出")?;
            ensure!(count <= store::LIMIT as u64, "超出 60 万个文件块上限");
        }
    }
    Ok(size)
}
impl Point {
    fn date(&self) -> Result<chrono::DateTime<Utc>> {
        chrono::DateTime::from_timestamp_millis(self.time_ms).context("备份日期越界")
    }
    fn id(&self, sum: &str) -> Result<String> {
        Ok(format!("{}-{sum}", self.date()?.format("%Y%m%d%H%M%S%3f")))
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1
                && file_system(&self.fs)
                && self.capacity > 0
                && valid_title(&self.title)
                && uuid::Uuid::parse_str(&self.nonce).is_ok(),
            "时间点格式不符"
        );
        ensure!(
            limits(&self.items)? == self.bytes
                && self.added <= self.bytes
                && self.packed <= self.added + store::LIMIT as u64,
            "备份总量不符"
        );
        for f in self.items.iter().filter(|e| !e.dir) {
            ensure!(
                store::valid_hash(&f.hash)
                    && f.blocks.len() as u64 == f.size.div_ceil(UNIT as u64)
                    && f.blocks.iter().all(|s| store::valid_hash(s)),
                "文件块索引或摘要无效"
            );
        }
        Ok(())
    }
    fn summary(&self, id: String) -> Result<Summary> {
        let dirs = self.items.iter().filter(|e| e.dir).count();
        Ok(Summary {
            id,
            when: self
                .date()?
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            title: self.title.clone(),
            fs: self.fs.clone(),
            capacity: self.capacity,
            bytes: self.bytes,
            files: self.items.len() - dirs,
            dirs,
            added: self.added,
            packed: self.packed,
        })
    }
}
#[derive(Serialize)]
pub struct Index {
    pub valid: Vec<Summary>,
    pub errors: Vec<String>,
}
/// Validate each point independently, so one damaged manifest does not hide
/// intact older versions in the file browser.
pub fn index(parent: &Path, m: &Meter) -> Result<Index> {
    let repo = Repository::open(parent, false)?;
    let ids = repo.ids(m)?;
    let mut out = Index {
        valid: vec![],
        errors: vec![],
    };
    m.begin("核对时间点与清单摘要", ids.len() as u64, false);
    for id in &ids {
        m.check()?;
        match repo.load(id).and_then(|p| p.summary(id.clone())) {
            Ok(entry) => out.valid.push(entry),
            Err(e) => out.errors.push(format!(
                "{} · {e}",
                volumes::safe_filename(&format!("{id}.sfp"))
            )),
        }
        m.progress(
            (out.valid.len() + out.errors.len()) as u64,
            ids.len() as u64,
        );
    }
    Ok(out)
}
pub fn list(parent: &Path, m: &Meter) -> Result<Vec<Summary>> {
    let out = index(parent, m)?;
    if let Some(first) = out.errors.first() {
        anyhow::bail!(
            "时间点清单存在 {} 处错误，包括 {first}。可用 history-index 查看其余时间点。",
            out.errors.len()
        );
    }
    Ok(out.valid)
}
fn catalogue<R: Read + Seek>(r: &mut R, area: &Span, m: &Meter) -> Result<volumes::Catalog> {
    let cat = volumes::scan(
        r,
        area.start,
        area.len,
        &volumes::ScanOptions {
            max_entries: MAXROWS + 1,
            ..Default::default()
        },
        &m.stop,
    )?;
    ensure!(
        file_system(&cat.info.fs),
        "文件时间点仅适用于 FAT、exFAT、NTFS 或 ext2/3/4 数据分区"
    );
    ensure!(
        !cat.truncated && cat.warnings.is_empty(),
        "目录有缺损或警告，请保留完整镜像。{}",
        cat.warnings.first().map_or("", String::as_str)
    );
    for e in &cat.entries {
        ensure!(
            !e.deleted
                && (e.is_dir || e.readable())
                && !["重解析", "数据流", "属性损坏", "归属不明", "链接", "加密"]
                    .iter()
                    .any(|k| e.note.contains(k)),
            "含未支持的文件或目录 {} {}",
            e.path,
            e.note
        );
    }
    Ok(cat)
}
struct HashPipe<'a, W>(&'a mut W, Sha256);
impl<W: Write> Write for HashPipe<'_, W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.0.write(b)?;
        self.1.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
pub fn capture(src: &Media, area: Span, parent: &Path, title: &str, m: &Meter) -> Result<Summary> {
    ensure!(valid_title(title), "请给时间点起名，最多 80 个字");
    ensure!(
        matches!(src.source, Source::Image { .. } | Source::Archive { .. }),
        "请先把来源保存为独立的静态镜像"
    );
    Span::new(area.start, area.len, src.len)?;
    src.source.protect(parent)?;
    let mut r = src.source.open(m)?;
    m.begin("读取当前目录并核实路径", 0, false);
    let mut cat = catalogue(&mut r, &area, m)?;
    if matches!(cat.info.fs.as_str(), "ext2" | "ext3" | "ext4") {
        // Every standard mkfs.ext* volume creates an empty `/lost+found` directory;
        // ignore it only when completely empty so real orphaned files are never silently skipped.
        let has_lost_children = cat
            .entries
            .iter()
            .any(|e| e.path.starts_with("/lost+found/"));
        if !has_lost_children {
            cat.entries.retain(|e| !(e.is_dir && e.path == "/lost+found"));
        }
    }
    cat.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let mut items: Vec<_> = cat
        .entries
        .iter()
        .map(|e| Item {
            path: e.path.clone(),
            dir: e.is_dir,
            size: if e.is_dir { 0 } else { e.size },
            hash: String::new(),
            blocks: vec![],
        })
        .collect();
    let bytes = limits(&items)?;
    m.check()?;
    let repo = Repository::open(parent, true)?;
    ensure!(
        repo.ids(m)?.len() < 4096,
        "请新建另一个备份库，当前库已有 4096 个时间点"
    );
    m.begin("分块、压缩并校验新增和复用内容", bytes, true);
    let mut done = 0;
    let mut stats = Stats::default();
    for (e, item) in cat.entries.iter().zip(&mut items) {
        m.check()?;
        if e.is_dir {
            continue;
        }
        let mut sink = Sink::new(&repo, &mut stats, m);
        let mut writer = HashPipe(&mut sink, Sha256::new());
        let n = volumes::export_with_progress(&mut r, e, &mut writer, &m.stop, |n, _| {
            m.progress(done + n, bytes);
        })
        .with_context(|| format!("读取或备份 {} 失败", item.path))?;
        ensure!(n == item.size, "读取长度不符 {}", e.path);
        item.hash = hex(&writer.1.finalize());
        item.blocks = sink.finish()?;
        done += n;
    }
    ensure!(done == bytes, "文件读取总量不符");
    // Recheck file stamps before publishing a restorable point.
    src.source.open(m)?;
    let point = Point {
        version: 1,
        nonce: uuid::Uuid::new_v4().to_string(),
        time_ms: Utc::now().timestamp_millis(),
        title: title.into(),
        fs: cat.info.fs,
        capacity: area.len,
        bytes,
        added: stats.added,
        packed: stats.packed,
        items,
    };
    let id = repo.commit(&point, m)?;
    point.summary(id)
}

impl Snapshot {
    pub fn open(parent: &Path, id: &str) -> Result<Self> {
        let repo = Repository::open(parent, false)?;
        let point = repo.load(id)?;
        let summary = point.summary(id.into())?;
        Ok(Self {
            repo,
            point,
            summary,
        })
    }
    pub fn rows(&self) -> &[Item] {
        &self.point.items
    }
    pub fn compare(&self, older: &Self) -> Changes {
        let mut old: BTreeMap<_, _> = older.rows().iter().map(|e| (&e.path, e)).collect();
        let mut diff = Changes::default();
        for e in self.rows() {
            match old.remove(&e.path) {
                Some(prev) if prev != e => diff.changed.push(e.path.clone()),
                None => diff.added.push(e.path.clone()),
                _ => (),
            }
        }
        diff.removed.extend(old.into_keys().cloned());
        diff
    }

    /// Detailed structured diff between this snapshot (newer) and `older`,
    /// including file/directory counts, byte deltas and per-entry breakdown.
    pub fn diff_detailed(&self, older: &Self) -> DiffReport {
        let mut old: BTreeMap<_, _> = older.rows().iter().map(|e| (&e.path, e)).collect();
        let mut report = DiffReport {
            older_id: older.summary.id.clone(),
            newer_id: self.summary.id.clone(),
            ..Default::default()
        };
        for e in self.rows() {
            match old.remove(&e.path) {
                Some(prev) if prev != e => {
                    let delta = e.size as i64 - prev.size as i64;
                    if !e.dir {
                        report.modified_files += 1;
                    }
                    report.net_delta_bytes += delta;
                    report.entries.push(DiffEntry {
                        path: e.path.clone(),
                        dir: e.dir,
                        kind: DiffKind::Modified,
                        old_size: prev.size,
                        new_size: e.size,
                        delta_bytes: delta,
                    });
                }
                None => {
                    if e.dir {
                        report.added_dirs += 1;
                    } else {
                        report.added_files += 1;
                        report.added_bytes += e.size;
                        report.net_delta_bytes += e.size as i64;
                    }
                    report.entries.push(DiffEntry {
                        path: e.path.clone(),
                        dir: e.dir,
                        kind: DiffKind::Added,
                        old_size: 0,
                        new_size: e.size,
                        delta_bytes: e.size as i64,
                    });
                }
                _ => {}
            }
        }
        for (_, prev) in old {
            if prev.dir {
                report.removed_dirs += 1;
            } else {
                report.removed_files += 1;
                report.removed_bytes += prev.size;
                report.net_delta_bytes -= prev.size as i64;
            }
            report.entries.push(DiffEntry {
                path: prev.path.clone(),
                dir: prev.dir,
                kind: DiffKind::Removed,
                old_size: prev.size,
                new_size: 0,
                delta_bytes: -(prev.size as i64),
            });
        }
        report.entries.sort_by(|a, b| a.path.cmp(&b.path));
        report
    }

    /// Exhaustive non-stopping block integrity verification that reports every
    /// corrupted or missing block hash along with all affected file paths.
    pub fn verify_detailed(&self, m: &Meter) -> Result<VerifyReport> {
        self.repo.load(&self.summary.id)?;
        let files: Vec<&Item> = self.rows().iter().filter(|e| !e.dir).collect();
        let total_files = files.len();
        m.begin("全面校验时间点全部数据块与文件摘要", self.point.bytes, true);
        let mut block_status: BTreeMap<String, Result<(), String>> = BTreeMap::new();
        let mut block_users: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
        let mut ok_files = 0usize;
        let mut damaged_files = 0usize;
        let mut hash_mismatch_files = Vec::new();
        let mut total_blocks_checked = 0usize;
        let mut done = 0u64;

        for row in files {
            m.check()?;
            let mut hasher = Sha256::new();
            let mut file_ok = true;
            for (idx, sum) in row.blocks.iter().enumerate() {
                m.check()?;
                total_blocks_checked += 1;
                let expected_len =
                    (row.size - idx as u64 * UNIT as u64).min(UNIT as u64) as usize;
                let res = self.repo.read(sum, expected_len);
                match res {
                    Ok(bytes) => {
                        block_status.entry(sum.clone()).or_insert(Ok(()));
                        if file_ok {
                            hasher.update(&bytes);
                        }
                        done += expected_len as u64;
                    }
                    Err(e) => {
                        file_ok = false;
                        block_status.insert(sum.clone(), Err(e.to_string()));
                        let entry = block_users
                            .entry(sum.clone())
                            .or_insert_with(|| (expected_len, BTreeSet::new()));
                        entry.1.insert(row.path.clone());
                    }
                }
                m.progress(done.min(self.point.bytes), self.point.bytes);
            }
            if file_ok {
                if hex(&hasher.finalize()) == row.hash {
                    ok_files += 1;
                } else {
                    damaged_files += 1;
                    hash_mismatch_files.push(row.path.clone());
                }
            } else {
                damaged_files += 1;
            }
        }

        let mut corrupted_blocks = Vec::new();
        for (hash, status) in &block_status {
            if let Err(reason) = status {
                let (expected_len, users) = block_users
                    .get(hash)
                    .cloned()
                    .unwrap_or_else(|| (0, BTreeSet::new()));
                corrupted_blocks.push(CorruptedBlock {
                    hash: hash.clone(),
                    expected_len,
                    reason: reason.clone(),
                    affected_files: users.into_iter().collect(),
                });
            }
        }
        let healthy = corrupted_blocks.is_empty() && hash_mismatch_files.is_empty();
        Ok(VerifyReport {
            id: self.summary.id.clone(),
            healthy,
            total_files,
            ok_files,
            damaged_files,
            total_blocks_checked,
            unique_blocks_checked: block_status.len(),
            corrupted_blocks,
            hash_mismatch_files,
        })
    }
    fn copy<W: Write>(
        &self,
        e: &Item,
        out: &mut W,
        done: u64,
        total: u64,
        m: &Meter,
    ) -> Result<()> {
        ensure!(!e.dir, "请选择文件");
        let mut src = Contents::new(&self.repo, e, m);
        let mut buf = vec![0u8; 128 << 10];
        let mut sink = HashPipe(out, Sha256::new());
        let mut n = 0;
        while n < e.size {
            m.check()?;
            let size = src.read(&mut buf)?;
            ensure!(size > 0, "文件内容截断");
            sink.write_all(&buf[..size])?;
            n += size as u64;
            m.progress(done + n, total);
        }
        ensure!(
            n == e.size && hex(&sink.1.finalize()) == e.hash,
            "文件内容校验失败 {}",
            e.path
        );
        m.check()
    }
    pub fn verify(&self, m: &Meter) -> Result<()> {
        m.begin("核对清单、数据块和各文件摘要", self.point.bytes, true);
        self.repo.load(&self.summary.id)?;
        let mut done = 0;
        for row in self.rows().iter().filter(|e| !e.dir) {
            self.copy(row, &mut io::sink(), done, self.point.bytes, m)?;
            done += row.size;
        }
        m.check()
    }
    pub fn extract(&self, path: &str, dst: &Path, m: &Meter) -> Result<()> {
        let e = self
            .rows()
            .iter()
            .find(|e| e.path == path && !e.dir)
            .context("未找到该文件")?;
        m.begin("校验并提取历史版本", e.size, true);
        new_file(&self.repo.outside(dst)?, |w| {
            self.copy(e, w, 0, e.size, m)?;
            w.sync_all()?;
            ensure!(hash_range(w, 0, e.size, m)? == e.hash, "文件写入后校验失败");
            m.check()
        })
    }
    pub fn export(&self, dst: &Path, m: &Meter) -> Result<()> {
        let out = self.repo.outside(dst)?;
        let tmp = tempfile::Builder::new()
            .prefix(".restore-")
            .tempdir_in(out.parent().context("无效路径")?)?;
        let mut done = 0;
        m.begin("展开普通文件并回读校验", self.point.bytes, true);
        for row in self.rows() {
            m.check()?;
            let path = row.path[1..]
                .split('/')
                .fold(tmp.path().to_owned(), |p, s| p.join(s));
            ensure!(
                path.starts_with(tmp.path())
                    && path
                        .parent()
                        .context("无上级目录")?
                        .canonicalize()?
                        .starts_with(tmp.path().canonicalize()?),
                "输出超出临时目录"
            );
            if row.dir {
                fs::create_dir(&path)?;
            } else {
                let mut f = File::options()
                    .create_new(true)
                    .read(true)
                    .write(true)
                    .open(&path)?;
                self.copy(row, &mut f, done, self.point.bytes, m)?;
                f.sync_all()?;
                f.rewind()?;
                let mut h = Sha256::new();
                let n = io::copy(&mut f, &mut h)?;
                ensure!(
                    n == row.size && hex(&h.finalize()) == row.hash,
                    "还原文件回读失败 {}",
                    row.path
                );
                done += n;
            }
        }
        m.check()?;
        publish(tmp.path(), &out)
    }
}
#[derive(Debug, Default, Serialize)]
pub struct Changes {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum DiffKind {
    Added,
    Modified,
    Removed,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiffEntry {
    pub path: String,
    pub dir: bool,
    pub kind: DiffKind,
    pub old_size: u64,
    pub new_size: u64,
    pub delta_bytes: i64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DiffReport {
    pub older_id: String,
    pub newer_id: String,
    pub added_files: usize,
    pub added_dirs: usize,
    pub modified_files: usize,
    pub removed_files: usize,
    pub removed_dirs: usize,
    pub added_bytes: u64,
    pub removed_bytes: u64,
    pub net_delta_bytes: i64,
    pub entries: Vec<DiffEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CorruptedBlock {
    pub hash: String,
    pub expected_len: usize,
    pub reason: String,
    pub affected_files: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct VerifyReport {
    pub id: String,
    pub healthy: bool,
    pub total_files: usize,
    pub ok_files: usize,
    pub damaged_files: usize,
    pub total_blocks_checked: usize,
    pub unique_blocks_checked: usize,
    pub corrupted_blocks: Vec<CorruptedBlock>,
    pub hash_mismatch_files: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Always keep at least the newest N valid snapshots (None = no count limit).
    pub keep_latest: Option<usize>,
    /// Delete valid snapshots older than `max_age_days` unless protected by `keep_latest` or `protect_ids`.
    pub max_age_days: Option<u32>,
    /// Explicit snapshot IDs that must never be deleted.
    pub protect_ids: Vec<String>,
    /// Run reference-counted block garbage collection after removing expired manifests.
    pub gc_blocks: bool,
    /// Conservative guard: refuse block GC if any damaged `.sfp` manifest exists unless set true.
    pub force_gc_on_damaged_manifests: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PruneReport {
    pub removed_points: Vec<String>,
    pub kept_points: Vec<String>,
    pub removed_blocks: usize,
    pub reclaimed_bytes: u64,
    pub warnings: Vec<String>,
}

/// Apply a retention policy to a history repository and optionally garbage-collect
/// unreferenced `.sfb` blocks.
pub fn prune(parent: &Path, policy: &RetentionPolicy, m: &Meter) -> Result<PruneReport> {
    let repo = Repository::open(parent, false)?;
    let ids = repo.ids(m)?;
    let now_ms = Utc::now().timestamp_millis();
    let max_age_ms = policy
        .max_age_days
        .map(|d| i64::from(d).saturating_mul(86_400_000));
    let protected: BTreeSet<&str> = policy.protect_ids.iter().map(String::as_str).collect();

    let mut valid_points: Vec<(String, Point)> = Vec::new();
    let mut damaged_count = 0usize;
    let mut report = PruneReport::default();

    for id in ids {
        m.check()?;
        match repo.load(&id) {
            Ok(p) => valid_points.push((id, p)),
            Err(e) => {
                damaged_count += 1;
                report
                    .warnings
                    .push(format!("保留损坏清单 {id}.sfp 未自动删除 · {e}"));
            }
        }
    }

    // `ids` is already sorted newest-first.
    let mut kept_points = Vec::new();
    for (rank, (id, point)) in valid_points.into_iter().enumerate() {
        m.check()?;
        let keep_by_protect = protected.contains(id.as_str());
        let keep_by_count = policy.keep_latest.is_some_and(|n| rank < n);
        let too_old = max_age_ms.is_some_and(|limit| now_ms.saturating_sub(point.time_ms) > limit);
        let over_count = policy.keep_latest.is_some_and(|n| rank >= n);

        let should_remove = if keep_by_protect {
            false
        } else if policy.keep_latest.is_some() && policy.max_age_days.is_some() {
            over_count && too_old
        } else if policy.keep_latest.is_some() {
            over_count
        } else if policy.max_age_days.is_some() {
            too_old
        } else {
            false
        };

        if should_remove && !keep_by_count {
            repo.remove_point(&id)?;
            report.removed_points.push(id);
        } else {
            report.kept_points.push(id);
            kept_points.push(point);
        }
    }

    if policy.gc_blocks {
        if damaged_count > 0 && !policy.force_gc_on_damaged_manifests {
            report.warnings.push(format!(
                "检测到 {damaged_count} 份损坏清单，为防止误删仍被引用的数据块，已保守跳过块垃圾回收"
            ));
        } else {
            let mut live_hashes = BTreeSet::new();
            for p in &kept_points {
                for item in &p.items {
                    if !item.dir {
                        for h in &item.blocks {
                            live_hashes.insert(h.clone());
                        }
                    }
                }
            }
            let (removed_blocks, reclaimed_bytes) = repo.gc_unused_blocks(&live_hashes, m)?;
            report.removed_blocks = removed_blocks;
            report.reclaimed_bytes = reclaimed_bytes;
        }
    }

    Ok(report)
}
mod image;
#[cfg(test)]
mod tests;
