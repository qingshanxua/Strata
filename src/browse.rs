mod export_tree;
use crate::{
    carve::{Hit, Session},
    flow::*,
    media::{Media, Stamp},
    preview::{self, Preview},
    scan::Span,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};
#[derive(Clone)]
pub enum Record {
    File(volumes::Entry),
    Hit(Hit),
    Live(PathBuf),
}
#[derive(Clone)]
pub struct Item {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub modified: String,
    pub deleted: bool,
    pub dir: bool,
    pub note: String,
    pub offset: Option<u64>,
    pub recovery: volumes::RecoveryHealth,
    pub fragments: usize,
    pub orphan: bool,
    pub data: Record,
}
impl Item {
    pub fn readable(&self) -> bool {
        !self.dir
            && match &self.data {
                Record::File(f) => f.readable(),
                Record::Hit(_) | Record::Live(_) => true,
            }
    }
    pub fn is_signature(&self) -> bool {
        matches!(self.data, Record::Hit(_))
    }
    pub fn from_entry(e: volumes::Entry) -> Self {
        let fragments = e.fragment_count();
        let orphan = e.path.starts_with("/孤立")
            || e.path.starts_with("/LostFiles")
            || e.path.contains("/孤立文件/");
        Self {
            name: e.name.clone(),
            path: e.path.clone(),
            size: e.size,
            modified: e.modified.clone(),
            deleted: e.deleted,
            dir: e.is_dir,
            note: e.note.clone(),
            offset: e.offset,
            recovery: e.recovery.clone(),
            fragments,
            orphan,
            data: Record::File(e),
        }
    }
    fn from_hit(h: &Hit) -> Self {
        let name = h.name();
        let level = match h.integrity {
            crate::carve::Integrity::Verified | crate::carve::Integrity::HeaderFooter => {
                volumes::RecoveryLevel::Good
            }
            crate::carve::Integrity::Estimated => volumes::RecoveryLevel::PartialOverwrite,
            crate::carve::Integrity::Suspect => volumes::RecoveryLevel::HighRisk,
        };
        let reason = if h.detail.is_empty() {
            format!("{} · {}", h.integrity.label(), h.confidence)
        } else {
            format!("{} · {} · {}", h.integrity.label(), h.confidence, h.detail)
        };
        let health = volumes::RecoveryHealth {
            level,
            total_units: 1,
            conflicted_units: u64::from(matches!(
                h.integrity,
                crate::carve::Integrity::Suspect
            )),
            conflict_ratio: match h.integrity {
                crate::carve::Integrity::Suspect => 1.0,
                crate::carve::Integrity::Estimated => 0.25,
                _ => 0.0,
            },
            inferred_contiguous: true,
            reason: reason.clone(),
        };
        Self {
            path: format!("/{}/{}", h.ext, name),
            name,
            size: h.len,
            modified: String::new(),
            deleted: false,
            dir: false,
            note: reason,
            offset: Some(h.start),
            recovery: health,
            fragments: 1,
            orphan: false,
            data: Record::Hit(h.clone()),
        }
    }
    pub fn details(&self) -> String {
        let mut out = format!("{}   ·   {}", bytes(self.size), self.path);
        if self.deleted || self.is_signature() || self.recovery.level != volumes::RecoveryLevel::Active {
            out += &format!("\n恢复评估  {}", self.recovery.level.label());
            if !self.recovery.reason.is_empty() {
                out += &format!("  ·  {}", self.recovery.reason);
            }
        }
        if let Some(at) = self.offset {
            out += &format!("\n数据偏移  {at} B")
        }
        if let Record::File(e) = &self.data {
            for (key, value) in [
                ("属性", &e.attributes),
                ("短文件名", &e.short_name),
                ("创建", &e.created),
                ("修改", &e.modified),
                ("访问", &e.accessed),
            ] {
                if !value.is_empty() {
                    out += &format!("\n{key}  {value}")
                }
            }
            if let Some(v) = e.metadata_offset {
                out += &format!("    元数据  {v} B")
            }
            if e.fragment_count() > 0 {
                out += &format!("    片段  {}", e.fragment_count())
            }
        }
        if !self.note.is_empty() {
            out += &format!("\n{}", self.note)
        }
        out
    }
    fn preview_bytes(&self, media: &Media, m: &Meter) -> Result<Vec<u8>> {
        ensure!(self.readable(), "当前记录没有完整的数据映射");
        let n = self.size.min(32 << 20) as usize;
        let data = match &self.data {
            Record::File(e) => volumes::preview(&mut media.source.open(m)?, e, n, &m.stop)?,
            Record::Hit(h) => read_at(&mut media.source.open(m)?, h.start, n)?,
            Record::Live(p) => {
                media.source.physical().context("挂载卷已更改")?.recheck()?;
                let mut f = live_file(media, p)?;
                let mut data = Vec::new();
                f.by_ref_read(n, &mut data)?;
                data
            }
        };
        m.check()?;
        Ok(data)
    }
    pub fn tile_pixels(&self, media: &Media, m: &Meter) -> Result<image::RgbaImage> {
        ensure!(
            self.size <= 32 << 20
                && media.source.file().is_some()
                && !matches!(&self.data, Record::Live(_)),
            "仅对静态镜像中不超过 32 MiB 的条目生成缩略图"
        );
        let data = self.preview_bytes(media, m)?;
        ensure!(data.len() as u64 == self.size, "缩略图源不完整");
        preview::cover(&data)
    }
    pub fn preview(&self, media: &Media, m: &Meter) -> Result<Preview> {
        let data = self.preview_bytes(media, m)?;
        Ok(preview::preview(
            self.name.clone(),
            self.details(),
            data,
            self.size,
        ))
    }
    fn write(
        &self,
        media: &Media,
        r: &mut Option<Reader>,
        w: &mut File,
        m: &Meter,
        progress: bool,
    ) -> Result<u64> {
        ensure!(self.readable(), "缺失有效文件映射");
        if !matches!(self.data, Record::Live(_)) && r.is_none() {
            *r = Some(media.source.open(m)?)
        }
        match &self.data {
            Record::File(e) => {
                if progress {
                    m.begin("导出文件", self.size, true)
                }
                let n =
                    volumes::export_with_progress(r.as_mut().unwrap(), e, w, &m.stop, |a, b| {
                        if progress {
                            m.progress(a, b);
                        }
                    })?;
                ensure!(n == self.size, "文件内容不完整");
            }
            Record::Hit(h) => write_range(r.as_mut().unwrap(), h.start, h.len, w, m, progress)?,
            Record::Live(p) => {
                let mut file = live_file(media, p)?;
                ensure!(file.metadata()?.len() == self.size, "文件已改变");
                write_range(&mut file, 0, self.size, w, m, progress)?
            }
        }
        m.check()?;
        Ok(self.size)
    }
    pub fn export(&self, media: &Media, dest: &Path, m: &Meter) -> Result<u64> {
        media.source.protect(dest)?;
        new_file(dest, |w| self.write(media, &mut None, w, m, true))
    }
}
trait Limited {
    fn by_ref_read(&mut self, n: usize, out: &mut Vec<u8>) -> std::io::Result<usize>;
}
impl Limited for File {
    fn by_ref_read(&mut self, n: usize, out: &mut Vec<u8>) -> std::io::Result<usize> {
        Read::by_ref(self).take(n as u64).read_to_end(out)
    }
}
fn live_file(media: &Media, p: &Path) -> Result<File> {
    let device = media.source.physical().context("未选择已挂载磁盘")?;
    let mut units = crate::device::output_disk(p)?;
    units.sort_unstable();
    units.dedup();
    ensure!(units == [device.n], "卷挂载目标已改变");
    ensure!(
        p.symlink_metadata()?.file_attributes() & 0x400 == 0,
        "已跳过重解析点"
    );
    regular(p)
}
fn write_range<R: Read + std::io::Seek>(
    r: &mut R,
    at: u64,
    len: u64,
    w: &mut File,
    m: &Meter,
    progress: bool,
) -> Result<()> {
    r.seek(std::io::SeekFrom::Start(at))?;
    if progress {
        m.begin("导出文件", len, true)
    }
    let mut done = 0;
    let mut buf = vec![0u8; len.min(1 << 20) as usize];
    while done < len {
        m.check()?;
        let n = (len - done).min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..n])?;
        w.write_all(&buf[..n])?;
        done += n as u64;
        if progress {
            m.progress(done, len);
        }
    }
    Ok(())
}
#[derive(Clone)]
pub struct Listing {
    pub rows: Arc<Vec<Item>>,
    pub source: String,
    pub warnings: Vec<String>,
    pub live: Option<PathBuf>,
    pub session: Option<Arc<Session>>,
    pub checkpoint: Option<Arc<crate::progress::Work>>,
    pub info: Option<volumes::VolumeInfo>,
}
impl Listing {
    pub fn scan(
        media: &Media,
        range: Span,
        deleted: bool,
        meta: bool,
        limit: usize,
        m: &Meter,
    ) -> Result<Self> {
        Self::scan_with_options(media, range, deleted, meta, false, limit, m)
    }
    pub fn scan_with_options(
        media: &Media,
        range: Span,
        deleted: bool,
        meta: bool,
        allow_overwritten: bool,
        limit: usize,
        m: &Meter,
    ) -> Result<Self> {
        let mut r = media.source.open(m)?;
        let opts = volumes::ScanOptions {
            include_deleted: deleted,
            include_system: meta,
            allow_overwritten,
            max_entries: limit.clamp(1, 500000),
            ..Default::default()
        };
        let checkpoint = if deleted {
            Some(Arc::new(crate::progress::Work::start(
                media,
                &mut r,
                range.clone(),
                meta,
                limit,
            )?))
        } else {
            None
        };
        m.begin(
            if deleted {
                "搜索文件和已删除记录"
            } else {
                "读取文件系统"
            },
            0,
            false,
        );
        let mut cat =
            volumes::scan_with_progress(&mut r, range.start, range.len, &opts, &m.stop, |p| {
                if p.total_records > 0 {
                    m.progress(p.records, p.total_records);
                } else {
                    m.progress(p.entries as u64, 0);
                }
            })?;
        if cat.truncated {
            cat.warnings
                .push("目录部分截断，可能存在受损记录或已达到扫描限额".into())
        }
        let mut items: Vec<_> = cat.entries.into_iter().map(Item::from_entry).collect();
        items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Listing {
            rows: Arc::new(items),
            source: cat.info.fs.clone(),
            warnings: cat.warnings,
            live: None,
            session: None,
            checkpoint,
            info: Some(cat.info),
        })
    }
    pub fn propose_names(&mut self, media: &Media, chosen: &[usize], m: &Meter) -> Result<usize> {
        let s = self.session.as_ref().context("仅用于按类型恢复的条目")?;
        let mut reader = media.source.open(m)?;
        s.validate(&mut reader, media.len)?;
        let ids = chosen
            .iter()
            .copied()
            .filter(|&i| {
                s.hits.get(i).is_some_and(|h| {
                    h.len <= 32 << 20
                        && (crate::office::is_document(&h.ext)
                            || matches!(
                                h.ext.as_str(),
                                "pdf"
                                    | "ai"
                                    | "mp3"
                                    | "aac"
                                    | "flac"
                                    | "jpg"
                                    | "tif"
                                    | "cr2"
                                    | "nef"
                                    | "arw"
                                    | "dng"
                                    | "pef"
                                    | "orf"
                                    | "rw2"
                            ))
                })
            })
            .collect::<std::collections::BTreeSet<_>>();
        let total = ids.len() as u64;
        m.begin("按文档标题、音频标签或 EXIF 建议名称", total, false);
        let rows = Arc::make_mut(&mut self.rows);
        let mut updated = 0;
        for (step, i) in ids.into_iter().enumerate() {
            m.check()?;
            let hit = &s.hits[i];
            let data = read_at(&mut reader, hit.start, hit.len as usize)?;
            let proposed = if crate::office::is_document(&hit.ext) {
                crate::office::suggest(&data, &hit.ext, hit.start)
            } else {
                crate::carve::suggest_name(&data, &hit.ext, hit.start)
            };
            if let Some(name) = proposed {
                let row = rows.get_mut(i).context("扫描结果已改变")?;
                row.path = format!("/{}/{}", hit.ext, name);
                row.name = name;
                row.note = format!("{}  ·  名称取自内部元数据，原始名称未知", hit.confidence);
                updated += 1;
            }
            m.progress(step as u64 + 1, total);
        }
        if updated > 0 {
            let msg = "部分 Office 名称来自文档标题、工作表或正文，非原文件名。导出时名称可能包含敏感内容。";
            if !self.warnings.iter().any(|s| s == msg) {
                self.warnings.insert(0, msg.into())
            }
        }
        Ok(updated)
    }
    pub fn hits(s: Session) -> Self {
        let rows = Arc::new(s.hits.iter().map(Item::from_hit).collect());
        let mut warnings =
            vec!["仅按连续数据推断边界，建议预览并逐份验证。结果可能包含现存文件。".into()];
        if s.skipped > 0 {
            warnings.push(format!("密集签名区已跳过 {} 个候选", s.skipped))
        }
        if s.hits.len() >= 100000 {
            warnings.push("已到 10 万条上限，请缩小范围后扫描".into())
        }
        Self {
            rows,
            source: "按类型恢复".into(),
            warnings,
            live: None,
            session: Some(Arc::new(s)),
            checkpoint: None,
            info: None,
        }
    }
    pub fn live(media: &Media, root: &str, relative: &str, m: &Meter) -> Result<Self> {
        let p = media
            .source
            .physical()
            .context("仅本机已挂载卷支持按盘符浏览")?;
        p.recheck()?;
        ensure!(
            p.parts
                .iter()
                .any(|a| !a.letter.is_empty() && a.letter == root),
            "请先选择有盘符的分区"
        );
        let mut path = PathBuf::from(format!("{root}\\"));
        for name in relative.split('/').filter(|s| !s.is_empty()) {
            ensure!(
                !matches!(name, "." | "..") && !name.contains(['\\', ':']),
                "目录无效"
            );
            path.push(name);
            ensure!(
                path.symlink_metadata()?.file_attributes() & 0x400 == 0,
                "已跳过链接和重解析点"
            );
        }
        let mut rows = vec![];
        let mut skipped = 0;
        m.begin("浏览本机目录", 0, false);
        for entry in fs::read_dir(&path)? {
            m.check()?;
            let Ok(entry) = entry else {
                skipped += 1;
                continue;
            };
            let Ok(md) = entry.metadata() else {
                skipped += 1;
                continue;
            };
            if md.file_attributes() & 0x400 != 0 {
                skipped += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let modified = md
                .modified()
                .map(|t| {
                    chrono::DateTime::<chrono::Local>::from(t)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            let item = Item {
                path: format!("{}/{}", relative.trim_end_matches('/'), name),
                name,
                modified,
                size: md.len(),
                dir: md.is_dir(),
                deleted: false,
                offset: None,
                note: String::new(),
                recovery: volumes::RecoveryHealth::active(),
                fragments: 0,
                orphan: false,
                data: Record::Live(entry.path()),
            };
            rows.push(item);
            if rows.len() >= 100000 {
                skipped += 1;
                break;
            }
        }
        rows.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.cmp(&b.name)));
        Ok(Self {
            rows: Arc::new(rows),
            source: "已挂载目录".into(),
            warnings: if skipped > 0 {
                vec![format!(
                    "已跳过链接、访问受限或超出上限的条目（至少 {skipped} 项）"
                )]
            } else {
                vec![]
            },
            live: Some(path),
            session: None,
            checkpoint: None,
            info: None,
        })
    }
    pub fn html(&self, media: &Media, dest: &Path, m: &Meter) -> Result<usize> {
        media.source.protect(dest)?;
        new_file(dest, |f| {
            let mut w = std::io::BufWriter::new(f);
            write!(
                w,
                "<!doctype html><html lang=zh-CN><meta charset=utf-8><meta http-equiv=Content-Security-Policy content=\"default-src 'none'; style-src 'unsafe-inline'\"><title>盘序 · 目录清单</title><style>body{{font:15px 'Microsoft YaHei',sans-serif;background:#f6f8fb;color:#142747;margin:3%}}table{{width:100%;background:white;border-collapse:collapse}}th,td{{padding:10px;text-align:left;border-bottom:1px solid #e2e9f0;overflow-wrap:anywhere}}th{{background:#133055;color:white;position:sticky;top:0}}.d{{color:#a85326}}</style><h1>目录清单</h1><p>{} · {} · {} 项</p><table><tr><th>路径</th><th>类型</th><th>字节</th><th>属性</th><th>短文件名</th><th>创建时间</th><th>修改时间</th><th>访问时间</th><th>数据偏移</th><th>元数据偏移</th><th>片段数</th><th>备注</th></tr>",
                html_escape(&media.name),
                html_escape(&self.source),
                self.rows.len()
            )?;
            m.begin("导出目录结构", self.rows.len() as u64, false);
            for (i, e) in self.rows.iter().enumerate() {
                m.check()?;
                let (attr, short, created, accessed, meta, frags) =
                    if let Record::File(data) = &e.data {
                        (
                            html_escape(&data.attributes),
                            html_escape(&data.short_name),
                            html_escape(&data.created),
                            html_escape(&data.accessed),
                            data.metadata_offset
                                .map(|n| n.to_string())
                                .unwrap_or_default(),
                            data.fragment_count().to_string(),
                        )
                    } else {
                        Default::default()
                    };
                write!(
                    w,
                    "<tr class={}><td>{}</td><td>{}</td><td>{}</td><td>{attr}</td><td>{short}</td><td>{created}</td><td>{}</td><td>{accessed}</td><td>{}</td><td>{meta}</td><td>{frags}</td><td>{}</td></tr>",
                    if e.deleted { "d" } else { "n" },
                    html_escape(&e.path),
                    if e.deleted {
                        "已删除"
                    } else if e.dir {
                        "文件夹"
                    } else {
                        "文件"
                    },
                    e.size,
                    html_escape(&e.modified),
                    e.offset.map(|v| v.to_string()).unwrap_or_default(),
                    html_escape(&e.note)
                )?;
                m.progress(i as u64 + 1, self.rows.len() as u64);
            }
            w.write_all(b"</table></html>")?;
            w.flush()?;
            Ok(self.rows.len())
        })
    }
    pub fn batch(
        &self,
        media: &Media,
        indices: &[usize],
        parent: &Path,
        m: &Meter,
    ) -> Result<Batch> {
        ensure!(!indices.is_empty(), "请勾选至少一个文件");
        let prefix = parent.join(format!(
            "Strata-{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")
        ));
        media.source.protect(&prefix)?;
        let mut result = Batch {
            root: prefix.clone(),
            ..Default::default()
        };
        let mut r = None;
        let mut selected = std::collections::BTreeSet::new();
        let mut dirs = std::collections::HashSet::new();
        for &i in indices {
            if let Some(e) = self.rows.get(i) {
                selected.insert(i);
                if e.dir {
                    dirs.insert(e.path.trim_end_matches('/').to_owned());
                }
            }
        }
        if !dirs.is_empty() {
            if self.live.is_some() {
                bail!("本机按目录浏览只导出当前文件。请用文件系统扫描导出完整目录树")
            }
            for (i, e) in self.rows.iter().enumerate() {
                if e.path
                    .match_indices('/')
                    .any(|(pos, _)| dirs.contains(&e.path[..pos]))
                {
                    selected.insert(i);
                }
            }
        }
        let total = selected.len() as u64;
        ensure!(total > 0, "所选目录下没有可导出的文件");
        fs::create_dir(&prefix)?;
        let mut tree = export_tree::Tree::new(&prefix)?;
        m.begin("按目录导出", total, false);
        for (done, i) in selected.into_iter().enumerate() {
            if m.check().is_err() {
                result.cancelled = true;
                break;
            }
            let entry = &self.rows[i];
            let export = || -> Result<u64> {
                let target = tree.target(&entry.path, entry.dir, i)?;
                if entry.dir {
                    return Ok(0);
                }
                new_file(&target, |w| entry.write(media, &mut r, w, m, false))
            };
            let mut write_item = export;
            match write_item() {
                Ok(size) => {
                    result.bytes += size;
                    result.saved += usize::from(!entry.dir);
                }
                Err(e) => {
                    result.failed += 1;
                    if result.errors.len() < 100 {
                        result.errors.push(format!("{}  {e}", entry.path))
                    }
                }
            }
            m.progress(done as u64 + 1, total);
        }
        result.directories = tree.count();
        Ok(result)
    }
}
#[derive(Debug, Default)]
pub struct Batch {
    pub root: PathBuf,
    pub saved: usize,
    pub directories: usize,
    pub failed: usize,
    pub bytes: u64,
    pub cancelled: bool,
    pub errors: Vec<String>,
}
pub fn restore_session(file: &Path, media: &Media, m: &Meter) -> Result<Session> {
    let f = Stamp::capture(file)?;
    ensure!(f.open()?.metadata()?.len() <= 64 << 20, "进度文件过大");
    let state = Session::load_checked(&f.path)?;
    state.validate(&mut media.source.open(m)?, media.len)?;
    Ok(state)
}
