use super::*;
use strata::browse::{Item, Record};
use strata::progress;
use volumes::RecoveryLevel;
mod tiles;

const FILE_CATS: [&str; 8] = [
    "全部", "图像", "相机RAW", "文档", "数据库", "工程设计", "压缩归档", "音视频",
];
fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}
fn match_category(name: &str, cat: usize) -> bool {
    if cat == 0 {
        return true;
    }
    let ext = ext_of(name);
    match cat {
        1 => matches!(
            ext.as_str(),
            "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" | "heic"
                | "heif" | "avif" | "jxl" | "jp2" | "psd" | "psb" | "svg" | "jxr" | "wdp"
        ),
        2 => matches!(
            ext.as_str(),
            "cr2" | "cr3" | "nef" | "nrw" | "arw" | "dng" | "orf" | "rw2" | "raf" | "pef"
                | "srw" | "x3f" | "3fr" | "mrw"
        ),
        3 => matches!(
            ext.as_str(),
            "pdf" | "doc" | "docx" | "docm" | "xls" | "xlsx" | "xlsm" | "xlsb" | "ppt" | "pptx"
                | "pptm" | "odt" | "ods" | "odp" | "odg" | "rtf" | "txt" | "md" | "csv" | "tsv"
                | "xml" | "json" | "html" | "htm" | "epub" | "mobi" | "azw3" | "djvu" | "chm"
                | "vsd" | "vsdx" | "ole" | "wps"
        ),
        4 => matches!(
            ext.as_str(),
            "sqlite" | "db" | "mdb" | "accdb" | "dbf" | "pst" | "ost" | "eml" | "mbox"
                | "parquet" | "ldb" | "sst" | "sql"
        ),
        5 => matches!(
            ext.as_str(),
            "dwg" | "dxf" | "eps" | "ai" | "stl" | "blend" | "3mf" | "step" | "stp" | "iges"
                | "igs" | "obj" | "fbx" | "woff2" | "ttf" | "otf"
        ),
        6 => matches!(
            ext.as_str(),
            "zip" | "7z" | "rar" | "gz" | "tar" | "xz" | "bz2" | "zst" | "lz4" | "cab" | "iso"
                | "wim" | "rpm" | "deb" | "ar" | "cpio" | "jar" | "apk"
        ),
        7 => matches!(
            ext.as_str(),
            "mp4" | "mov" | "avi" | "mkv" | "webm" | "flv" | "3gp" | "m2ts" | "ts" | "asf"
                | "wmv" | "wma" | "mpg" | "mpeg" | "mp3" | "wav" | "flac" | "aac" | "m4a"
                | "ogg" | "opus" | "aiff" | "mid" | "midi" | "ape" | "wv"
        ),
        _ => true,
    }
}
fn health_style(level: RecoveryLevel, t: Theme) -> (&'static str, Color32, Color32) {
    match level {
        RecoveryLevel::Active => ("正常", t.info, t.info_bg),
        RecoveryLevel::Good => ("良好", t.green, t.mint),
        RecoveryLevel::PartialOverwrite => ("部分覆盖", t.alert, t.warm),
        RecoveryLevel::HighRisk => ("高风险", t.danger, t.danger_bg),
        RecoveryLevel::MetadataOnly => ("仅元数据", t.muted, t.low),
        RecoveryLevel::Unknown => ("待评估", t.muted, t.low),
    }
}
fn health_rank(level: RecoveryLevel) -> u8 {
    match level {
        RecoveryLevel::Good => 0,
        RecoveryLevel::Active => 1,
        RecoveryLevel::PartialOverwrite => 2,
        RecoveryLevel::Unknown => 3,
        RecoveryLevel::HighRisk => 4,
        RecoveryLevel::MetadataOnly => 5,
    }
}
#[derive(Default)]
pub(super) struct Browser {
    pub listing: Option<Listing>,
    dir: String,
    search: String,
    deleted: bool,
    all: bool,
    meta: bool,
    smart_deleted: bool,
    allow_overwritten: bool,
    hide_empty_dirs: bool,
    cat_filter: usize,
    state_filter: usize,
    health_filter: usize,
    quick_preview: bool,
    focused_row: Option<usize>,
    mark: BTreeSet<usize>,
    pub mode: usize,
    plan: carve::Plan,
    types: String,
    head: String,
    tail: String,
    fixed: String,
    cap: String,
    start: String,
    length: String,
    clusters: String,
    records: String,
    limit: String,
    show_plan: bool,
    filter: String,
    sort: usize,
    ascending: bool,
    filtered: Vec<usize>,
    invalid: bool,
    tree: tree::Tree,
    tiles: tiles::Tiles,
}
impl Browser {
    pub fn reset_view(&mut self) {
        self.tiles = Default::default();
        self.listing = None;
        self.tree = Default::default();
        self.dir.clear();
        self.mark.clear();
        self.deleted = false;
        self.search.clear();
        self.all = false;
        self.filtered.clear();
        self.invalid = true;
        self.filter.clear();
        self.cat_filter = 0;
        self.state_filter = 0;
        self.health_filter = 0;
        self.focused_row = None;
        self.start.clear();
        self.length.clear()
    }
    pub fn preserve_context(&self) -> (String, String, bool, bool, usize, usize, usize, bool) {
        (
            self.dir.clone(),
            self.search.clone(),
            self.all,
            self.deleted,
            self.cat_filter,
            self.state_filter,
            self.health_filter,
            self.tiles.on,
        )
    }
    pub fn restore_context(
        &mut self,
        ctx: (String, String, bool, bool, usize, usize, usize, bool),
    ) {
        self.dir = ctx.0;
        self.search = ctx.1;
        self.all = ctx.2;
        self.deleted = ctx.3;
        self.cat_filter = ctx.4;
        self.state_filter = ctx.5;
        self.health_filter = ctx.6;
        self.tiles.on = ctx.7;
        self.invalid = true;
    }
    pub fn set_titles(&mut self, v: Listing) {
        self.tiles = Default::default();
        self.listing = Some(v);
        self.invalid = true;
    }
    pub fn receive(&mut self, v: Listing) {
        self.tiles = Default::default();
        self.mark.clear();
        self.invalid = true;
        self.search.clear();
        self.filter.clear();
        if let Some(p) = &v.live {
            self.dir = p
                .strip_prefix(p.ancestors().last().unwrap_or(p))
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");
            if !self.dir.is_empty() && !self.dir.starts_with('/') {
                self.dir.insert(0, '/')
            }
            self.all = false;
            self.deleted = false;
        } else {
            self.dir.clear();
            self.all = v.session.is_some() || v.rows.iter().any(|e| e.deleted);
            self.deleted = false;
        }
        if v.live.is_none() && v.session.is_none() {
            self.tree.load(&v.rows)
        } else {
            self.tree = Default::default()
        }
        if let Some(ref work) = v.checkpoint {
            self.mark = work.marks.clone();
            self.meta = work.system;
            self.limit = work.limit.to_string();
            if let Some(deep) = &work.deep {
                self.mode = 2;
                self.clusters = if deep.cluster == 0 {
                    String::new()
                } else {
                    deep.cluster.to_string()
                };
                self.records = if deep.record == 0 {
                    String::new()
                } else {
                    deep.record.to_string()
                };
            } else {
                self.mode = 0
            }
        } else if v.session.is_some() {
            self.mode = 1
        }
        self.sort = 0;
        self.ascending = true;
        self.listing = Some(v)
    }
    fn reindex(&mut self, rows: &[Item]) {
        if !self.invalid {
            return;
        }
        self.invalid = false;
        self.filtered.clear();
        let q = self.search.to_lowercase();
        let dir = format!("{}/", self.dir.trim_end_matches('/'));
        let global = self.all
            || self.deleted
            || !q.is_empty()
            || self.cat_filter > 0
            || self.state_filter > 0
            || self.health_filter > 0;
        let non_empty_dirs: Option<std::collections::HashSet<&str>> = if self.hide_empty_dirs {
            let mut set = std::collections::HashSet::new();
            for row in rows.iter().filter(|r| !r.dir) {
                let mut cur = row.path.as_str();
                while let Some((p, _)) = cur.rsplit_once('/') {
                    if p.is_empty() {
                        break;
                    }
                    set.insert(p);
                    cur = p;
                }
            }
            Some(set)
        } else {
            None
        };
        for (i, e) in rows.iter().enumerate() {
            if self.deleted && !e.deleted {
                continue;
            }
            if self.hide_empty_dirs
                && e.dir
                && let Some(ref set) = non_empty_dirs
                && !set.contains(e.path.trim_end_matches('/'))
            {
                continue;
            }
            match self.state_filter {
                1 if !e.deleted => continue,
                2 if !e.orphan => continue,
                3 if !e.is_signature() => continue,
                _ => {}
            }
            match self.health_filter {
                1 if e.recovery.level != RecoveryLevel::Good => continue,
                2 if e.recovery.level != RecoveryLevel::PartialOverwrite => continue,
                3 if e.recovery.level != RecoveryLevel::HighRisk => continue,
                4 if e.recovery.level != RecoveryLevel::MetadataOnly => continue,
                _ => {}
            }
            if self.cat_filter > 0 && (e.dir || !match_category(&e.name, self.cat_filter)) {
                continue;
            }
            if !global && !e.path.strip_prefix(&dir).is_some_and(|v| !v.contains('/')) {
                continue;
            }
            if !q.is_empty() && !e.path.to_lowercase().contains(&q) {
                continue;
            }
            if !self.filter.is_empty()
                && !e
                    .name
                    .to_lowercase()
                    .ends_with(&format!(".{}", self.filter))
            {
                continue;
            }
            self.filtered.push(i);
        }
        self.filtered.sort_by(|&a, &b| {
            let (x, y) = (&rows[a], &rows[b]);
            let cmp = match self.sort {
                1 => x.size.cmp(&y.size),
                2 => x.modified.cmp(&y.modified),
                3 => x.offset.cmp(&y.offset),
                4 => health_rank(x.recovery.level)
                    .cmp(&health_rank(y.recovery.level))
                    .then(x.fragments.cmp(&y.fragments)),
                _ => x.name.cmp(&y.name),
            };
            y.dir
                .cmp(&x.dir)
                .then(if self.ascending { cmp } else { cmp.reverse() })
        });
    }
}
impl App {
    pub(super) fn mark_view(&mut self, select: bool) {
        if select {
            self.browse
                .mark
                .extend(self.browse.filtered.iter().copied())
        } else {
            self.browse.mark.clear()
        }
    }
    pub(super) fn smart_files(&mut self) {
        self.action(|app| {
            let disk = app.require()?;
            ensure!(
                app.part.is_some() || disk.areas.len() <= 1,
                "请在上方选择要加载的数据分区"
            );
            let part = app.part.or_else(|| (disk.areas.len() == 1).then_some(0));
            let range = disk.range(part)?;
            let limit = if app.browse.limit.is_empty() {
                100000
            } else {
                num(&app.browse.limit)? as usize
            };
            let include_deleted = app.browse.smart_deleted;
            app.job("智能加载当前分区", move |m| {
                Ok(Outcome::Listing(strata::smart_load::open_with_deleted(
                    &disk,
                    range,
                    include_deleted,
                    limit,
                    m,
                )?))
            });
            Ok(())
        })
    }
    pub(super) fn do_files(&mut self, recovery: bool) {
        self.action(|app| {
            let disk = app.require()?;
            let range = disk.range(app.part)?;
            let meta = app.browse.meta;
            let limit = if app.browse.limit.is_empty() {
                100000
            } else {
                num(&app.browse.limit)? as usize
            };
            if !recovery
                && !meta
                && disk.source.physical().is_some()
                && let Some(a) = app.part.and_then(|i| disk.areas.get(i))
                && !a.letter.is_empty()
            {
                let letter = a.letter.clone();
                app.job("浏览文件夹", move |m| {
                    Ok(Outcome::Listing(Listing::live(&disk, &letter, "", m)?))
                });
            } else {
                ensure!(
                    app.part.is_some() || disk.areas.len() <= 1 || disk.scheme == "RAW",
                    "请先在上方选择分区，整盘搜索请使用按类型恢复"
                );
                let zone = if app.part.is_none() && disk.areas.len() == 1 {
                    disk.range(Some(0))?
                } else {
                    range
                };
                let allow_overwritten = app.browse.allow_overwritten;
                app.job(
                    if recovery {
                        "扫描删除记录"
                    } else {
                        "读取文件系统"
                    },
                    move |m| {
                        Ok(Outcome::Listing(Listing::scan_with_options(
                            &disk,
                            zone,
                            recovery,
                            meta,
                            recovery && allow_overwritten,
                            limit,
                            m,
                        )?))
                    },
                )
            }
            Ok(())
        })
    }
    fn nav_folder(&mut self, dir: String) {
        if self
            .browse
            .listing
            .as_ref()
            .is_some_and(|v| v.live.is_some())
        {
            self.action(|app| {
                let d = app.require()?;
                let letter = app
                    .part
                    .and_then(|i| d.areas.get(i))
                    .context("请选择已挂载分区")?
                    .letter
                    .clone();
                app.job("浏览文件夹", move |m| {
                    Ok(Outcome::Listing(Listing::live(&d, &letter, &dir, m)?))
                });
                Ok(())
            });
        } else {
            self.browse.dir = dir;
            self.browse.all = false;
            self.browse.deleted = false;
            self.browse.search.clear();
            self.browse.invalid = true;
        }
    }
    fn do_carve(&mut self, resume: bool) {
        self.action(|app| {
            let d = app.require()?;
            let v = &app.browse;
            if resume {
                let mut session = v
                    .listing
                    .as_ref()
                    .and_then(|l| l.session.as_ref())
                    .context("没有暂停的扫描")?
                    .as_ref()
                    .clone();
                app.job("沿用进度中的范围和类型", move |m| {
                    let mut r = d.source.open(m)?;
                    session.run(&mut r, d.len, m)?;
                    Ok(Outcome::Listing(Listing::hits(session)))
                });
                return Ok(());
            }
            let selected = d.range(app.part)?;
            let st = if v.start.trim().is_empty() {
                0
            } else {
                quantity(&v.start)?
                    .checked_mul(d.sector as u64)
                    .context("扇区位置溢出")?
            };
            ensure!(st < selected.len, "起始位置超出所选范围");
            let len = opt_mib(&v.length, selected.len - st)?;
            let span = Span::new(selected.start + st, len, selected.start + selected.len)?;
            let mut plan = v.plan.clone();
            plan.only = carve::type_list(&v.types)?;
            plan.max_file = opt_mib(&v.cap, 128 << 20)?;
            if !v.head.is_empty() {
                plan.custom_start = decode_hex(&v.head)?;
                if !v.tail.is_empty() {
                    plan.custom_end = decode_hex(&v.tail)?
                }
                if !v.fixed.is_empty() {
                    plan.custom_len = quantity(&v.fixed)?
                }
            }
            app.job("按类型恢复", move |m| {
                let mut f = d.source.open(m)?;
                let mut s = carve::Session::new(&mut f, span, d.len, plan)?;
                s.run(&mut f, d.len, m)?;
                Ok(Outcome::Listing(Listing::hits(s)))
            });
            Ok(())
        });
    }
    fn ntfs_deep(&mut self, resume: bool) {
        self.action(|app| {
            let d = app.require()?;
            let range = d.range(app.part)?;
            let parse = |s: &str| if s.is_empty() { Ok(0u32) } else { num(s) };
            let cluster = parse(&app.browse.clusters)?;
            let record = parse(&app.browse.records)?;
            let meta = app.browse.meta;
            let previous = if resume {
                Some(
                    app.browse
                        .listing
                        .as_ref()
                        .and_then(|l| l.checkpoint.as_deref())
                        .context("缺少保存的扫描范围")?
                        .clone(),
                )
            } else {
                None
            };
            let previous_rows = if resume {
                app.browse.listing.clone()
            } else {
                None
            };
            let picks = app.browse.mark.clone();
            app.job("扫描残留 NTFS 记录", move |m| {
                let mut result =
                    progress::scan_deep(&d, range, cluster, record, meta, previous, false, m)?;
                if let Some(old) = previous_rows {
                    progress::keep_picks(&old, &picks, &mut result)
                }
                Ok(Outcome::Listing(result))
            });
            Ok(())
        })
    }
    fn save_metadata_progress(&mut self) {
        self.action(|app| {
            let d = app.require()?;
            let listing = app.browse.listing.clone().context("请先读取扫描结果")?;
            let work = listing.checkpoint.clone().context("当前列表没有恢复进度")?;
            let picks = app.browse.mark.clone();
            if let Some(p) = save_as(if work.deep.is_some() {
                "NTFS 进度.nscan"
            } else {
                "删除记录.nscan"
            }) {
                app.job("保存恢复进度", move |_| {
                    work.save(&d, &p, &listing, &picks)?;
                    Ok(Outcome::Written(
                        p,
                        "已保存扫描参数、源指纹和文件选择".into(),
                    ))
                })
            }
            Ok(())
        })
    }
    pub(super) fn files(&mut self, ui: &mut Ui, recovery: bool) {
        let t = self.t;
        let d = self.require().unwrap();
        card(ui, t, 16, |ui| {
            if recovery {
                ui.horizontal_wrapped(|ui| {
                    for (i, name) in [
                        "删除记录",
                        "按类型恢复",
                        "残留 NTFS",
                        "智能加载",
                        "丢失分区",
                    ]
                    .iter()
                    .enumerate()
                    {
                        if t.tab(ui, self.browse.mode == i, name) {
                            if i == 4 {
                                self.go(Page::Partition);
                                self.edit.tab = 3;
                                return;
                            }
                            if self.browse.mode != i {
                                self.browse.reset_view();
                                self.browse.mode = i
                            }
                        }
                    }
                    right(ui, |ui| {
                        if self.browse.listing.is_some() && t.btn(ui, "关闭结果") {
                            self.browse.reset_view()
                        }
                        if t.btn(ui, "载入进度")
                            && let Some(p) = rfd::FileDialog::new()
                                .add_filter("盘序进度文件", &["scan", "nscan", "json"])
                                .pick_file()
                        {
                            let src = d.clone();
                            let part = self.part;
                            self.job("载入扫描进度", move |m| {
                                if p.extension()
                                    .is_some_and(|s| s.eq_ignore_ascii_case("nscan"))
                                {
                                    let work = progress::Work::load(&p)?;
                                    let part = if part.is_none()
                                        && src.areas.len() == 1
                                        && work.deep.is_none()
                                    {
                                        Some(0)
                                    } else {
                                        part
                                    };
                                    Ok(Outcome::Listing(work.restore(&src, src.range(part)?, m)?))
                                } else {
                                    Ok(Outcome::Listing(Listing::hits(browse::restore_session(
                                        &p, &src, m,
                                    )?)))
                                }
                            })
                        }
                    });
                });
                t.line(ui)
            }
            if recovery && self.browse.mode == 3 {
                ui.horizontal_wrapped(|ui| {
                    if t.button(ui, Icon::Restore, "智能加载当前分区", true)
                        .clicked()
                    {
                        self.smart_files();
                    }
                    ui.checkbox(&mut self.browse.smart_deleted, loc("含已删除记录"));
                    ui.label(txt(loc("记录上限"), 13., t.muted));
                    field(ui, &mut self.browse.limit, 76., "100000");
                    t.pill(ui, "只读临时视图", t.green, t.mint);
                });
                if self.browse.listing.is_none() {
                    t.tip(ui,loc("适用于打不开的 NTFS、FAT32、exFAT 与 ext2/3/4 卷。主引导区或主超级块损坏时自动回退备用副本，在内存中只读加载原目录。"));
                    t.tip(ui,loc("若主备记录都无效，试试残留 NTFS 或按类型恢复。请将文件导出到另一块物理盘。"));
                }
            } else if !recovery || self.browse.mode == 0 {
                ui.horizontal_wrapped(|ui| {
                    if t.button(
                        ui,
                        if recovery { Icon::Search } else { Icon::Files },
                        if recovery {
                            "扫描删除记录"
                        } else {
                            "打开文件列表"
                        },
                        true,
                    )
                    .clicked()
                    {
                        self.do_files(recovery)
                    }
                    ui.checkbox(&mut self.browse.meta, loc("含系统元文件"))
                        .on_hover_text(loc("对物理卷启用此项将改用扇区读取"));
                    if recovery {
                        ui.checkbox(&mut self.browse.allow_overwritten, loc("保留冲突数据映射"))
                            .on_hover_text(loc("尝试保留与现存簇冲突的已删除文件数据映射，便于抢救未覆写部分"));
                    }
                    ui.label(txt(loc("记录上限"), 13., t.muted));
                    field(ui, &mut self.browse.limit, 76., "100000");
                    if recovery
                        && self
                            .browse
                            .listing
                            .as_ref()
                            .is_some_and(|l| l.checkpoint.is_some())
                        && t.btn(ui, "保存进度")
                    {
                        self.save_metadata_progress()
                    }
                    if !recovery && t.btn(ui, "编辑卷内文件") {
                        self.go(Page::Partition);
                        self.edit.tab = 4;
                        self.edit.form = Default::default()
                    }
                });
                if self.browse.listing.is_none() {
                    t.tip(ui,if recovery{"通过文件系统元数据查找已删除或丢失的文件，现已覆盖全 9 大文件系统（FAT、exFAT、NTFS、ext2/3/4、Btrfs、XFS、HFS+/HFSX、APFS、ReFS）及恢复可信度评级。建议选中一个分区，从镜像中恢复。"}else{"已挂载卷按盘符打开；镜像通过文件系统解析。单击文件名预览，勾选后批量导出。"})
                }
            } else if self.browse.mode == 1 {
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(self.browse.types.trim().is_empty(), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for (i, g) in carve::GROUPS.iter().enumerate() {
                                ui.checkbox(&mut self.browse.plan.groups[i], *g);
                            }
                        });
                    });
                    right(ui, |ui| {
                        if t.btn(
                            ui,
                            if self.browse.show_plan {
                                "收起选项"
                            } else {
                                "范围与规则"
                            },
                        ) {
                            self.browse.show_plan = !self.browse.show_plan
                        }
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("指定类型"));
                    field(ui, &mut self.browse.types, 224., "如 cr2, dwg, sqlite, pdf, jpg");
                    if !self.browse.types.is_empty() && t.btn(ui, "按大类") {
                        self.browse.types.clear()
                    }
                    t.badge(
                        ui,
                        format!("内置 {} 种签名", carve::format_count()),
                        t.accent,
                        t.tint,
                    );
                    t.tip(ui, loc("涵盖相机 RAW、数据库/邮件、工程 CAD/3D、压缩镜像与音视频。"));
                });
                if self.browse.show_plan {
                    let mut values = carve::type_list(&self.browse.types).unwrap_or_default();
                    let mut changed = false;
                    for cat in carve::FormatCategory::ALL {
                        let specs: Vec<_> = carve::format_specs()
                            .iter()
                            .filter(|s| s.category == cat)
                            .collect();
                        if specs.is_empty() {
                            continue;
                        }
                        ui.horizontal_wrapped(|ui| {
                            let all_picked = specs
                                .iter()
                                .all(|s| values.iter().any(|x| x == s.ext));
                            if t.chip(ui, all_picked, format!("{} ({})", cat.label(), specs.len())) {
                                if all_picked {
                                    values.retain(|x| !specs.iter().any(|s| s.ext == x));
                                } else {
                                    for s in &specs {
                                        if !values.iter().any(|x| x == s.ext) {
                                            values.push(s.ext.to_owned());
                                        }
                                    }
                                }
                                changed = true;
                            }
                            for spec in &specs {
                                let chosen = values.iter().any(|x| x == spec.ext);
                                if ui
                                    .selectable_label(chosen, spec.ext)
                                    .on_hover_text(spec.label)
                                    .clicked()
                                {
                                    if chosen {
                                        values.retain(|x| x != spec.ext);
                                    } else {
                                        values.push(spec.ext.to_owned());
                                    }
                                    changed = true;
                                }
                            }
                        });
                    }
                    if changed {
                        self.browse.types = values.join(", ");
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("相对 LBA"));
                        field(ui, &mut self.browse.start, 97., "0");
                        ui.label(loc("扫描 MiB"));
                        field(ui, &mut self.browse.length, 95., "到末尾");
                        ui.label(loc("单文件上限 MiB"));
                        field(ui, &mut self.browse.cap, 85., "128");
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("自定义"));
                        field(ui, &mut self.browse.head, 170., "头部十六进制");
                        field(ui, &mut self.browse.tail, 165., "尾部十六进制");
                        field(ui, &mut self.browse.fixed, 130., "或指定字节数");
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    if t.button(ui, Icon::Search, "开始扫描", true).clicked() {
                        self.do_carve(false)
                    }
                    if let Some(session) =
                        self.browse.listing.as_ref().and_then(|v| v.session.clone())
                    {
                        if !session.complete() && t.btn(ui, "继续扫描") {
                            self.do_carve(true)
                        }
                        if t.btn(ui, "保存进度")
                            && let Some(p) = save_as("恢复进度.scan")
                        {
                            let src = d.clone();
                            let state = session.clone();
                            self.job("保存进度", move |_| {
                                src.source.protect(&p)?;
                                state.save_checked(&p)?;
                                Ok(Outcome::Written(p, "已保存带防篡改摘要的进度和结果索引".into()))
                            })
                        }
                        let st = session.stats();
                        t.tip(
                            ui,
                            format!(
                                "{:.1}%  ·  {} 个候选（完整 {} / 头尾 {} / 估算 {}）",
                                session.pos as f64 * 100. / session.span.len.max(1) as f64,
                                st.total_hits,
                                st.verified,
                                st.header_footer,
                                st.estimated
                            ),
                        );
                    } else {
                        t.tip(ui, loc("搜索连续文件结构。扫描可暂停，结果与进度可另存。"))
                    }
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("簇大小"));
                    field(ui, &mut self.browse.clusters, 116., "自动 / 字节");
                    ui.label(loc("记录长"));
                    field(ui, &mut self.browse.records, 102., "自动 / 字节");
                    if t.primary(ui, "深度扫描") {
                        self.ntfs_deep(false)
                    }
                    if let Some(work) = self
                        .browse
                        .listing
                        .as_ref()
                        .and_then(|l| l.checkpoint.clone())
                        && let Some(state) = &work.deep
                    {
                        if work.paused() && t.btn(ui, "继续扫描") {
                            self.ntfs_deep(true)
                        }
                        if t.btn(ui, "保存进度") {
                            self.save_metadata_progress()
                        }
                        t.tip(
                            ui,
                            format!(
                                "{:.1}%  ·  已检查 {}",
                                state.checked as f64 * 100. / work.len_bytes() as f64,
                                bytes(state.checked)
                            ),
                        );
                    }
                });
                t.tip(ui,loc("可暂停并保存区段索引。载入时重新校验和解析候选区段。非常驻内容还需要正确的簇大小与分区起点。"))
            }
        });
        ui.add_space(6.);
        if let Some(v) = &self.browse.listing {
            let v = v.clone();
            card(ui, t, 16, |ui| self.file_table(ui, &d, &v, recovery));
        } else {
            card(ui, t, 24, |ui| {
                let (r, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 115.), Sense::hover());
                ui.painter()
                    .circle_filled(r.center() + vec2(0., -10.), 41., t.tint);
                icon(
                    ui.painter(),
                    if recovery { Icon::Restore } else { Icon::Files },
                    r.center() + vec2(0., -10.),
                    39.,
                    t.accent,
                );
                ui.vertical_centered(|ui| {
                    ui.label(strong(
                        if recovery {
                            "选择恢复方式和扫描范围"
                        } else {
                            "选择上方分区并打开文件列表"
                        },
                        17.,
                        t.text,
                    ));
                    t.tip(
                        ui,
                        if recovery {
                            "按类型扫描适合文件系统损坏的场景。已删除文件可能已被覆盖。"
                        } else {
                            "支持 FAT、exFAT、NTFS、ext2/3/4、Btrfs、XFS、HFS+/HFSX、APFS、ReFS 与 ISO 9660 / Joliet 等文件系统。"
                        },
                    );
                    if t.btn(ui, "创建练习镜像") {
                        self.demo()
                    }
                });
                ui.add_space(25.);
            });
        }
    }
    fn file_table(&mut self, ui: &mut Ui, d: &Media, l: &Listing, recovery: bool) {
        let t = self.t;
        if !l.warnings.is_empty() {
            let a = l.warnings.first().unwrap();
            if ui
                .add(
                    eg::Label::new(txt(a, 13., t.alert))
                        .truncate()
                        .sense(Sense::click()),
                )
                .on_hover_text(
                    l.warnings
                        .iter()
                        .take(10)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
                .clicked()
            {
                self.dialog = Some((
                    "读取提示".into(),
                    l.warnings
                        .iter()
                        .take(60)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n"),
                ))
            }
        }
        // 数据恢复统计摘要栏
        if recovery && !l.rows.is_empty() {
            let mut del_n = 0usize;
            let mut good_n = 0usize;
            let mut part_n = 0usize;
            let mut risk_n = 0usize;
            let mut good_bytes = 0u64;
            for r in l.rows.iter() {
                if r.deleted {
                    del_n += 1;
                }
                match r.recovery.level {
                    RecoveryLevel::Good => {
                        good_n += 1;
                        if !r.dir {
                            good_bytes = good_bytes.saturating_add(r.size);
                        }
                    }
                    RecoveryLevel::PartialOverwrite => part_n += 1,
                    RecoveryLevel::HighRisk => risk_n += 1,
                    _ => {}
                }
            }
            ui.horizontal_wrapped(|ui| {
                t.pill(ui, format!("总计 {} 项", l.rows.len()), t.accent, t.tint);
                if del_n > 0 {
                    t.pill(ui, format!("已删除 {del_n}"), t.alert, t.warm);
                }
                t.pill(
                    ui,
                    format!("良好可恢复 {good_n} ({})", size(good_bytes, self.decimal)),
                    t.green,
                    t.mint,
                );
                if part_n > 0 {
                    t.pill(ui, format!("部分覆盖 {part_n}"), t.alert, t.warm);
                }
                if risk_n > 0 {
                    t.pill(ui, format!("高风险 {risk_n}"), t.danger, t.danger_bg);
                }
            });
            ui.add_space(4.);
        }
        // 第一行：面包屑路径 + 全目录/已删除/空目录 + 搜索
        let mut crumb_nav: Option<String> = None;
        ui.horizontal_wrapped(|ui|{
            t.pill(ui,&l.source,t.green,t.mint);
            if !self.browse.dir.is_empty()&&t.mini(ui,Icon::Left,"上一级"){
                let parent=self.browse.dir.rsplit_once('/').map(|v|v.0).unwrap_or("").to_owned();
                crumb_nav = Some(parent);
            }
            if !self.view.no_path {
                if ui.link(txt(loc("根目录"), 13., if self.browse.dir.is_empty() { t.text } else { t.accent })).clicked() && !self.browse.dir.is_empty() {
                    crumb_nav = Some(String::new());
                }
                let mut acc = String::new();
                for seg in self.browse.dir.split('/').filter(|s| !s.is_empty()) {
                    acc.push('/');
                    acc.push_str(seg);
                    ui.label(txt("›", 12., t.muted));
                    let target = acc.clone();
                    if ui.link(txt(elide(ui.painter(), seg, &font(13.), 110.), 13., t.accent)).on_hover_text(&target).clicked() {
                        crumb_nav = Some(target);
                    }
                }
            }
            if let Some(session)=&l.session{
                let help="按内部元数据智能命名：支持 Office 文档标题/工作表、PDF 标题、MP3/FLAC 曲目标签以及 JPEG/相机 RAW EXIF 日期与机型。";
                if t.button(ui,Icon::Book,"按内容命名",false).on_hover_text(help).clicked(){
                    let choose=if self.browse.mark.is_empty(){self.browse.filtered.clone()}else{self.browse.mark.iter().copied().collect()};
                    let mut copy=l.clone();let disk=d.clone();
                    self.job("文档与媒体建议名称",move|m|{
                        let n=copy.propose_names(&disk,&choose,m)?;
                        ensure!(n>0,"当前匹配或选中的条目缺少可提取标题/标签/EXIF 的文档或媒体文件（单文件上限 32 MiB）。");
                        Ok(Outcome::Titles(copy,n))
                    });
                }
                if l.warnings.first().is_some_and(|s|s.starts_with("部分 Office"))&&t.btn(ui,"还原编号"){
                    self.browse.set_titles(Listing::hits(session.as_ref().clone()));
                }
            }
            if l.live.is_none()&&l.session.is_none(){
                self.browse.invalid|=ui.checkbox(&mut self.browse.all,loc("全目录")).changed();
                self.browse.invalid|=ui.checkbox(&mut self.browse.deleted,loc("仅已删除")).changed();
                self.browse.invalid|=ui.checkbox(&mut self.browse.hide_empty_dirs,loc("隐藏空目录")).changed();
            }
            right(ui,|ui|{
                if t.mini(ui,Icon::Info,"文件系统详情"){
                    let msg=if let Some(info)=&l.info{format!("{}    {}\n分配单元  {} B\n容量  {}\n{}",info.fs,info.label,info.block_size,bytes(info.bytes),info.details.iter().map(|(a,b)|format!("{a}    {b}")).collect::<Vec<_>>().join("\n"))}else{format!("{}   {} 项",l.source,l.rows.len())};
                    self.dialog=Some(("文件系统详情".into(),msg))
                }
                self.browse.invalid|=field(ui,&mut self.browse.search,ui.available_width().min(220.)-20.,"搜索文件名或路径").changed();
            });
        });
        if let Some(target) = crumb_nav {
            self.nav_folder(target);
        }
        // 分类筛选胶囊 + 恢复状态/可信度筛选
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5., 4.);
            for (ci, cname) in FILE_CATS.iter().enumerate() {
                if t.chip(ui, self.browse.cat_filter == ci, *cname) && self.browse.cat_filter != ci {
                    self.browse.cat_filter = ci;
                    self.browse.invalid = true;
                }
            }
            if recovery {
                ui.add_space(4.);
                let old_s = self.browse.state_filter;
                combo(
                    ui,
                    "rec_state",
                    &mut self.browse.state_filter,
                    &[(0, "全部状态"), (1, "已删除"), (2, "孤立文件"), (3, "签名恢复")],
                );
                if old_s != self.browse.state_filter {
                    self.browse.invalid = true;
                }
                let old_h = self.browse.health_filter;
                combo(
                    ui,
                    "rec_health",
                    &mut self.browse.health_filter,
                    &[
                        (0, "全部可信度"),
                        (1, "良好"),
                        (2, "部分覆盖"),
                        (3, "高风险"),
                        (4, "仅元数据"),
                    ],
                );
                if old_h != self.browse.health_filter {
                    self.browse.invalid = true;
                }
            }
        });
        self.browse.reindex(&l.rows);
        ui.horizontal_wrapped(|ui| {
            if d.source.file().is_some() && l.live.is_none() {
                let grid = self.browse.tiles.on;
                let text = if grid { "列表" } else { "缩略图" };
                if t.button(ui, if grid { Icon::Book } else { Icon::Grid }, text, false)
                    .on_hover_text(loc(
                        "只在内存中生成当前可见文件的缩略图，每个文件最大 32 MiB。",
                    ))
                    .clicked()
                {
                    self.browse.tiles = Default::default();
                    self.browse.tiles.on = !grid;
                }
            }
            if t.button(
                ui,
                Icon::Eye,
                if self.browse.quick_preview { "收起详情" } else { "详情抽屉" },
                false,
            )
            .clicked()
            {
                self.browse.quick_preview = !self.browse.quick_preview;
            }
            if t.btn(ui, "全选匹配项") {
                self.browse
                    .mark
                    .extend(self.browse.filtered.iter().copied())
            }
            if t.btn(ui, "取消选择") {
                self.browse.mark.clear()
            }
            t.tip(
                ui,
                format!(
                    "{} 项  ·  已选 {}",
                    self.browse.filtered.len(),
                    self.browse.mark.len()
                ),
            );
            right(ui, |ui| {
                if t.button(ui, Icon::Down, "导出所选", true).clicked() {
                    let chosen = self.browse.mark.iter().copied().collect::<Vec<_>>();
                    if chosen.len() == 1 && !l.rows[chosen[0]].dir {
                        self.save_item(d, &l.rows[chosen[0]])
                    } else if chosen.is_empty() {
                        self.toast("请先勾选文件", false)
                    } else if let Some(parent) = rfd::FileDialog::new().pick_folder() {
                        let disk = d.clone();
                        let v = l.clone();
                        self.job("批量导出", move |m| {
                            let result = v.batch(&disk, &chosen, &parent, m)?;
                            let detail = format!(
                                "{}  导出 {} 个文件、{} 个文件夹，{}，失败 {} 项\n{}\n{}",
                                if result.cancelled {
                                    "已取消，保留已完成文件"
                                } else {
                                    "导出结束"
                                },
                                result.saved,
                                result.directories,
                                bytes(result.bytes),
                                result.failed,
                                result.root.display(),
                                result.errors.join("\n")
                            );
                            if result.failed > 0 || result.cancelled {
                                bail!(detail)
                            }
                            Ok(Outcome::Note(detail))
                        })
                    }
                }
                if t.btn(ui, "导出目录 HTML")
                    && let Some(path) = save_as("目录清单.html")
                {
                    let disk = d.clone();
                    let v = l.clone();
                    self.job("保存目录清单", move |m| {
                        let n = v.html(&disk, &path, m)?;
                        Ok(Outcome::Written(path, format!("导出 {n} 个目录项")))
                    })
                }
            });
        });
        let w = ui.available_width();
        let show_tree = self.browse.tree.present() && !self.view.no_tree && w > 795.;
        let show_drawer = self.browse.quick_preview && w > 780.;
        let side_w = if show_tree { (w * 0.19).clamp(150., 224.) } else { 0. };
        let drawer_w = if show_drawer { (w * 0.26).clamp(220., 295.) } else { 0. };
        let h = (ui.ctx().screen_rect().height() - ui.cursor().top() - 78.).clamp(195., 620.);
        let mut choice = None;
        let mut drawer_action: Option<(usize, usize)> = None;
        if show_tree || show_drawer {
            ui.horizontal_top(|ui| {
                if show_tree {
                    ui.vertical(|ui| {
                        choice = self
                            .browse
                            .tree
                            .draw(ui, t, side_w, h, &l.rows, &self.browse.dir);
                    });
                }
                let mid_w = (w - side_w - drawer_w - if show_tree { 12. } else { 0. } - if show_drawer { 12. } else { 0. }).max(360.);
                ui.vertical(|ui| {
                    ui.set_width(mid_w);
                    self.file_rows(ui, d, l);
                });
                if show_drawer {
                    ui.vertical(|ui| {
                        ui.set_width(drawer_w);
                        drawer_action = self.quick_drawer(ui, t, l, h);
                    });
                }
            });
            if let Some(dir) = choice {
                self.nav_folder(dir)
            }
            if let Some((idx, code)) = drawer_action {
                self.file_action(ui, d, l, idx, code);
            }
        } else {
            self.file_rows(ui, d, l)
        }
    }
    fn quick_drawer(&mut self, ui: &mut Ui, t: Theme, l: &Listing, h: f32) -> Option<(usize, usize)> {
        let mut act = None;
        let target = self
            .browse
            .focused_row
            .filter(|&i| i < l.rows.len())
            .or_else(|| self.browse.filtered.first().copied());
        Frame::new()
            .fill(t.low)
            .corner_radius(10)
            .stroke(Stroke::new(0.9_f32, t.border))
            .inner_margin(12)
            .show(ui, |ui| {
                ui.set_min_height(h.min(340.));
                ui.horizontal(|ui| {
                    ui.label(strong(loc("快速详情"), 14., t.text));
                    right(ui, |ui| {
                        if t.mini(ui, Icon::Close, "关闭详情抽屉") {
                            self.browse.quick_preview = false;
                        }
                    });
                });
                t.line(ui);
                let Some(id) = target else {
                    t.tip(ui, loc("选择或悬停列表条目查看详情。"));
                    return;
                };
                let item = &l.rows[id];
                ui.label(strong(
                    elide(ui.painter(), &item.name, &bold(14.), ui.available_width() - 6.),
                    14.,
                    t.text,
                ))
                .on_hover_text(&item.path);
                ui.horizontal_wrapped(|ui| {
                    let (lbl, fg, bg) = health_style(item.recovery.level, t);
                    t.badge(ui, lbl, fg, bg);
                    if item.deleted {
                        t.badge(ui, "已删除", t.alert, t.warm);
                    }
                    if item.orphan {
                        t.badge(ui, "孤立", t.info, t.info_bg);
                    }
                    if item.is_signature() {
                        t.badge(ui, "签名", t.accent, t.tint);
                    }
                    if item.fragments > 1 {
                        t.badge(ui, format!("{} 片段", item.fragments), t.muted, t.card);
                    }
                });
                if !item.recovery.reason.is_empty() {
                    ui.add_space(3.);
                    ui.label(txt(&item.recovery.reason, 12.5, t.muted));
                }
                if item.recovery.total_units > 0 {
                    let ok_ratio = (1.0 - item.recovery.conflict_ratio).clamp(0., 1.);
                    ui.add_space(2.);
                    ui.add(
                        ProgressBar::new(ok_ratio)
                            .fill(if item.recovery.conflict_ratio == 0. {
                                t.green
                            } else if item.recovery.conflict_ratio < 0.5 {
                                t.alert
                            } else {
                                t.danger
                            })
                            .desired_height(6.),
                    );
                    t.tip(
                        ui,
                        format!(
                            "未冲突 {:.0}% ({}/{} 单元)",
                            ok_ratio * 100.,
                            item.recovery.total_units.saturating_sub(item.recovery.conflicted_units),
                            item.recovery.total_units
                        ),
                    );
                }
                ui.add_space(4.);
                ScrollArea::vertical()
                    .id_salt("quick_drawer_scroll")
                    .max_height((h - 190.).max(90.))
                    .show(ui, |ui| {
                        ui.label(txt(format!("路径  {}", item.path), 12., t.muted));
                        ui.label(txt(
                            format!("大小  {}", if item.dir { "目录".into() } else { bytes(item.size) }),
                            12.5,
                            t.text,
                        ));
                        if !item.modified.is_empty() {
                            ui.label(txt(format!("修改  {}", item.modified), 12., t.muted));
                        }
                        if let Some(off) = item.offset {
                            ui.label(txt(format!("数据偏移  {off} B"), 12., t.muted));
                        }
                        if !item.note.is_empty() {
                            ui.label(txt(&item.note, 12., t.alert));
                        }
                    });
                ui.add_space(6.);
                ui.horizontal_wrapped(|ui| {
                    if !item.dir && t.primary(ui, "预览") {
                        act = Some((id, 0));
                    }
                    if item.readable() && t.btn(ui, "导出") {
                        act = Some((id, 1));
                    }
                    if item.offset.is_some() && t.btn(ui, "扇区") {
                        act = Some((id, 2));
                    }
                });
            });
        act
    }
    fn file_rows(&mut self, ui: &mut Ui, d: &Media, l: &Listing) {
        if self.browse.tiles.on && d.source.file().is_some() && l.live.is_none() {
            let idle = self.jobs.is_none() && self.viewer.is_none();
            if let Some((i, code)) = self.browse.grid(ui, self.t, d, l, idle) {
                self.file_action(ui, d, l, i, code);
            }
            return;
        }
        let t = self.t;
        let w = ui.available_width();
        let show_health = self.page == Page::Recovery || l.rows.iter().any(|r| r.deleted || r.is_signature());
        let (r, response) = ui.allocate_exact_size(vec2(w, 30.), Sense::click());
        let p = ui.painter();
        p.rect_filled(r, 6, t.low);
        let x = |k: f32| r.left() + k * w;
        let cols: &[(usize, f32, &str)] = if show_health && w > 640. {
            &[
                (0, 0.05, "名称 / 路径"),
                (4, 0.42, "恢复可信度"),
                (1, 0.57, "大小"),
                (2, 0.69, "修改时间"),
                (3, 0.84, "偏移"),
            ]
        } else {
            &[
                (0, 0.05, "名称 / 路径"),
                (1, 0.48, "大小"),
                (2, 0.62, "修改时间"),
                (3, 0.81, "偏移"),
            ]
        };
        for &(sort_id, k, caption) in cols {
            let arrow = if self.browse.sort != sort_id {
                ""
            } else if self.browse.ascending {
                " ↑"
            } else {
                " ↓"
            };
            label(
                p,
                pos2(x(k), r.center().y),
                Align2::LEFT_CENTER,
                format!("{}{arrow}", loc(caption)),
                font(12.5),
                t.muted,
            );
        }
        if response.clicked()
            && let Some(at) = response.interact_pointer_pos()
        {
            let k = if show_health && w > 640. {
                if at.x < x(0.42) {
                    0
                } else if at.x < x(0.57) {
                    4
                } else if at.x < x(0.69) {
                    1
                } else if at.x < x(0.84) {
                    2
                } else {
                    3
                }
            } else if at.x < x(0.48) {
                0
            } else if at.x < x(0.62) {
                1
            } else if at.x < x(0.81) {
                2
            } else {
                3
            };
            self.browse.ascending = k != self.browse.sort || !self.browse.ascending;
            self.browse.sort = k;
            self.browse.invalid = true;
        }
        let mut action = None;
        let h = (ui.ctx().screen_rect().height() - ui.cursor().top() - 44.).clamp(195., 620.);
        let b = &mut self.browse;
        let show_path = b.all || b.deleted || !b.search.is_empty() || b.cat_filter > 0 || b.state_filter > 0 || b.health_filter > 0;
        let with_health_col = show_health && w > 640.;
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            ScrollArea::vertical()
                .id_salt("entries_table")
                .max_height(h)
                .auto_shrink([false, true])
                .show_rows(ui, 45., b.filtered.len(), |ui, range| {
                    for i in range {
                        let id = b.filtered[i];
                        let item = &l.rows[id];
                        let checked = b.mark.contains(&id);
                        let focused = b.focused_row == Some(id);
                        let (r, res) = ui.allocate_exact_size(vec2(w, 45.), Sense::click());
                        let p = ui.painter();
                        if checked || focused || res.hovered() {
                            p.rect_filled(r, 6, if checked || focused { t.tint } else { t.low });
                        }
                        let pos = |v: f32| pos2(x(v), r.center().y);
                        let boxarea = Rect::from_center_size(pos(0.021), vec2(15., 15.));
                        p.rect_filled(boxarea, 4, if checked { BLUE } else { t.card });
                        p.rect_stroke(
                            boxarea,
                            4,
                            Stroke::new(
                                1_f32,
                                if checked {
                                    BLUE
                                } else {
                                    t.muted.gamma_multiply(0.62)
                                },
                            ),
                            StrokeKind::Inside,
                        );
                        if checked {
                            icon(p, Icon::Check, boxarea.center(), 12., Color32::WHITE);
                        }
                        icon(
                            p,
                            if item.dir {
                                Icon::Files
                            } else if item.deleted {
                                Icon::Trash
                            } else {
                                Icon::Book
                            },
                            pos(0.059),
                            16.,
                            if item.deleted {
                                t.alert
                            } else if item.dir {
                                rgb(0xd89120)
                            } else {
                                t.accent
                            },
                        );
                        let name_w = if with_health_col { w * 0.325 } else { w * 0.38 };
                        clip(
                            p,
                            pos(0.083) - vec2(0., if show_path { 8. } else { 0. }),
                            &item.name,
                            13.5,
                            false,
                            if item.deleted { t.alert } else { t.text },
                            name_w,
                        );
                        if show_path {
                            clip(
                                p,
                                pos(0.083) + vec2(0., 10.),
                                &item.path,
                                11.,
                                false,
                                t.muted,
                                name_w,
                            )
                        }
                        if with_health_col {
                            let (hlabel, fg, bg) = if item.dir {
                                ("目录", t.muted, t.low)
                            } else {
                                health_style(item.recovery.level, t)
                            };
                            let badge_txt = if !item.dir && item.fragments > 1 {
                                format!("{hlabel} · {}段", item.fragments)
                            } else {
                                hlabel.into()
                            };
                            let bw = (badge_txt.chars().count() as f32 * 10.5 + 14.).min(w * 0.14);
                            let br = Rect::from_min_size(pos(0.42) - vec2(0., 10.), vec2(bw, 20.));
                            p.rect_filled(br, 5, bg);
                            p.rect_stroke(br, 5, Stroke::new(0.75_f32, fg.gamma_multiply(0.32)), StrokeKind::Inside);
                            label(p, br.center(), Align2::CENTER_CENTER, badge_txt, bold(11.), fg);
                            clip(
                                p,
                                pos(0.57),
                                &if item.dir {
                                    "目录".into()
                                } else {
                                    bytes(item.size)
                                },
                                13.,
                                false,
                                t.muted,
                                w * 0.11,
                            );
                            clip(p, pos(0.69), &item.modified, 11.5, false, t.muted, w * 0.14);
                            clip(
                                p,
                                pos(0.84),
                                &item
                                    .offset
                                    .map(|a| a.to_string())
                                    .unwrap_or_else(|| "—".into()),
                                11.5,
                                false,
                                t.muted,
                                w * 0.10,
                            );
                        } else {
                            clip(
                                p,
                                pos(0.48),
                                &if item.dir {
                                    "目录".into()
                                } else {
                                    bytes(item.size)
                                },
                                13.,
                                false,
                                t.muted,
                                w * 0.132,
                            );
                            clip(p, pos(0.62), &item.modified, 12., false, t.muted, w * 0.177);
                            clip(
                                p,
                                pos(0.81),
                                &item
                                    .offset
                                    .map(|a| a.to_string())
                                    .unwrap_or_else(|| "—".into()),
                                12.,
                                false,
                                t.muted,
                                w * 0.125,
                            );
                        }
                        icon(
                            p,
                            if item.dir { Icon::Right } else { Icon::Down },
                            pos(0.962),
                            16.,
                            if item.readable() { t.accent } else { t.muted },
                        );
                        p.hline(r.x_range(), r.bottom(), Stroke::new(0.6_f32, t.border));
                        if res.hovered() && b.quick_preview && b.focused_row.is_none() {
                            b.focused_row = Some(id);
                        }
                        if res.clicked()
                            && let Some(point) = res.interact_pointer_pos()
                        {
                            b.focused_row = Some(id);
                            let off_col = if with_health_col { 0.84 } else { 0.81 };
                            if point.x < x(0.045) {
                                if checked {
                                    b.mark.remove(&id);
                                } else {
                                    b.mark.insert(id);
                                }
                            } else if point.x > x(0.93) && !item.dir {
                                action = Some((id, 1))
                            } else if point.x > x(off_col) && item.offset.is_some() {
                                action = Some((id, 2))
                            } else if !b.quick_preview || item.dir {
                                action = Some((id, 0))
                            }
                        }
                        if res.double_clicked() {
                            b.focused_row = Some(id);
                            action = Some((id, 0));
                        }
                        res.context_menu(|ui| {
                            for (code, s) in [
                                (0, "打开 / 预览"),
                                (1, "导出到…"),
                                (2, "定位数据扇区"),
                                (3, "定位元数据扇区"),
                                (4, "查看属性和片段"),
                                (5, "复制完整路径"),
                                (6, "复制到桌面"),
                                (7, "复制到文档"),
                            ] {
                                if ui.button(s).clicked() {
                                    action = Some((id, code));
                                    ui.close_menu()
                                }
                            }
                        });
                        res.on_hover_text(item.details())
                            .on_hover_cursor(CursorIcon::PointingHand);
                    }
                });
        });
        if b.filtered.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(18.);
                t.tip(ui, loc("此范围没有匹配的文件记录。"));
                ui.add_space(17.);
            });
        }
        if let Some((i, code)) = action {
            self.file_action(ui, d, l, i, code);
        }
    }
    fn file_action(&mut self, ui: &mut Ui, d: &Media, l: &Listing, i: usize, code: usize) {
        let v = &l.rows[i];
        match code {
            0 if v.dir => self.nav_folder(v.path.clone()),
            0 => {
                let e = v.clone();
                let disk = d.clone();
                self.job("预览文件", move |m| {
                    let preview = e.preview(&disk, m)?;
                    Ok(Outcome::Preview(preview, Some(e)))
                })
            }
            1 => self.save_item(d, v),
            2 | 3 => {
                let at = if code == 2 {
                    v.offset
                } else if let Record::File(e) = &v.data {
                    e.metadata_offset
                } else {
                    None
                };
                if let Some(at) = at {
                    self.go(Page::Sectors);
                    self.inspect.lba = (at / d.sector as u64).to_string();
                    self.read_sector()
                } else {
                    self.toast("没有可定位的扇区", false)
                }
            }
            4 => {
                let mut s = v.details();
                if let Record::File(e) = &v.data {
                    for f in e.fragments().iter().take(100) {
                        s += &format!(
                            "\n{}   文件 +{}    源 {}    {} B",
                            f.kind,
                            f.file_offset,
                            f.offset
                                .map(|x| x.to_string())
                                .unwrap_or_else(|| "—".into()),
                            f.len
                        )
                    }
                }
                self.dialog = Some(("文件属性".into(), s))
            }
            6 | 7 => {
                let disk = d.clone();
                let listing = l.clone();
                self.job(
                    if code == 6 {
                        "复制到桌面"
                    } else {
                        "复制到文档"
                    },
                    move |m| {
                        let parent = strata::winops::known_folder(code == 6)?;
                        let result = listing.batch(&disk, &[i], &parent, m)?;
                        ensure!(
                            result.failed == 0,
                            "已保存 {} 个文件、{} 个文件夹，另有 {} 项失败。{}\n{}",
                            result.saved,
                            result.directories,
                            result.failed,
                            path_str(&result.root),
                            result.errors.join("\n")
                        );
                        ensure!(
                            !result.cancelled,
                            "已取消，已保存 {} 个文件、{} 个文件夹。{}",
                            result.saved,
                            result.directories,
                            path_str(&result.root)
                        );
                        Ok(Outcome::Written(
                            result.root,
                            format!(
                                "已复制 {} 个文件、{} 个文件夹",
                                result.saved, result.directories
                            ),
                        ))
                    },
                )
            }
            _ => ui.ctx().copy_text(v.path.clone()),
        }
    }
    pub(super) fn save_item(&mut self, d: &Media, item: &Item) {
        if !item.readable() {
            self.toast(
                if item.dir {
                    "勾选目录后请使用批量导出"
                } else {
                    "文件缺少完整的区段映射"
                },
                false,
            );
            return;
        }
        if let Some(p) = save_as(&volumes::safe_filename(&item.name)) {
            let disk = d.clone();
            let e = item.clone();
            self.job("导出文件", move |m| {
                let n = e.export(&disk, &p, m)?;
                Ok(Outcome::Written(p, format!("成功导出 {}", bytes(n))))
            });
        }
    }
}
