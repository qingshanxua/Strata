mod boot;
mod drives;
mod extend;
mod files;
mod find;
mod firmware;
mod frame;
mod history;
mod home;
mod inspect;
mod lang;
mod manager;
mod movie;
mod network;
mod paint;
mod pools;
mod sheets;
mod sizing;
mod speed;
mod storage;
mod system;
mod tree;
mod usb;
mod winpe;
use self::lang::loc;
use self::paint::*;
use self::paint::{Icon, Theme};
use anyhow::{Context as _, Result, bail, ensure};
use eframe::egui::{self as eg, *};
use layout::Scheme;
use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::Ordering,
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};
use strata::{
    browse::{self, Listing},
    carve, device,
    edit::{self, Edit},
    flow::*,
    media::{self, Media, Source, Stamp},
    preview::{self, Preview},
    sample,
    scan::{self, Span},
    vault,
};
use vdisk::{Format, RaidLevel};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Home,
    Partition,
    Files,
    Recovery,
    Backup,
    Virtual,
    Diagnose,
    Sectors,
    System,
    Log,
}
impl Page {
    pub const ALL: [Page; 10] = [
        Self::Home,
        Self::Partition,
        Self::Files,
        Self::Recovery,
        Self::Backup,
        Self::Virtual,
        Self::Diagnose,
        Self::Sectors,
        Self::System,
        Self::Log,
    ];
    fn title(self) -> &'static str {
        match self {
            Self::Home => "磁盘总览",
            Self::Partition => "分区管理",
            Self::Files => "文件浏览",
            Self::Recovery => "数据恢复",
            Self::Backup => "备份与克隆",
            Self::Virtual => "虚拟磁盘",
            Self::Diagnose => "健康检测",
            Self::Sectors => "扇区编辑",
            Self::System => "系统维护",
            Self::Log => "任务记录",
        }
    }
    fn icon(self) -> Icon {
        match self {
            Self::Home => Icon::Grid,
            Self::Partition => Icon::Part,
            Self::Files => Icon::Files,
            Self::Recovery => Icon::Restore,
            Self::Backup => Icon::Copy,
            Self::Virtual => Icon::Stack,
            Self::Diagnose => Icon::Pulse,
            Self::Sectors => Icon::Hex,
            Self::System => Icon::Tool,
            Self::Log => Icon::History,
        }
    }
}
enum Outcome {
    History(Box<history::View>),
    Titles(Listing, usize),
    Speed(PathBuf, Box<strata::bench::Report>),
    Sharing(strata::share::Host, String),
    Hardware(Vec<Media>),
    Open(Media),
    Refresh(Media),
    Written(PathBuf, String),
    Note(String),
    Listing(Listing),
    Preview(Preview, Option<strata::browse::Item>),
    Rendered(u32, preview::Display),
    MediaFrame(preview::Display),
    Analyzed(layout::ScanAnalysis),
    FsCheck(u32, layout::FsCheckReport),
    TableDiag(layout::TableDiagnosis),
    ResizeAssess(u32, layout::ResizeAssessment),
    Check(scan::Report, u32, Option<PathBuf>),
    Rescue(PathBuf, Box<strata::rescue::RescueReport>),
    RescueMap(strata::rescue::Heatmap),
    ContainerInfo(vdisk::ContainerInfo),
    ChainOrdered(Vec<PathBuf>, vdisk::ResolvedChain),
    AutoRaid(Vec<vdisk::RaidAutoGuess>),
    Bytes(u64, Vec<u8>),
    Found(Vec<u64>),
    Info(Vec<(String, String)>),
    Boot(u32, layout::BootReport),
    Guesses(Vec<vdisk::RaidGuess>),
    RaidAudit(String),
    Lvm(Vec<vdisk::LvmVolume>),
    Md(vdisk::MdConfig),
    Pools(strata::pools::Catalog),
    Ldm(Vec<vdisk::LdmVolume>),
    Parts(Stamp, Vec<vdisk::VmdkPart>),
    Allocation(volumes::Allocation),
    SavedEdit(Media, PathBuf),
    Firmware(PathBuf, Box<strata::firmware::Menu>, String),
    BootMenu(PathBuf, Box<strata::bcd::Menu>, bool),
    ImportReady(Box<Edit>),
    UsbBatch(Vec<strata::usb::Prepared>),
    SystemInfo(String),
    DevicePlan(Box<strata::targets::Plan>),
    DeviceDone(String),
}
struct Job {
    title: String,
    m: Meter,
    rx: Receiver<Result<Outcome>>,
    start: Instant,
    source: String,
}
struct Log {
    time: String,
    title: String,
    source: String,
    ok: bool,
    detail: String,
    elapsed: f32,
}
struct Notice {
    msg: String,
    ok: bool,
    at: Instant,
}
struct Viewer {
    v: Preview,
    source_item: Option<strata::browse::Item>,
    texture: Option<TextureHandle>,
    mode: usize,
    zoom: f32,
    jump: String,
    sound: Option<strata::av::Sound>,
    movie: Option<strata::av::Movie>,
    audible: bool,
    prefer_gpu: bool,
    movie_started: bool,
    seek: f64,
}
#[derive(Default)]
struct View {
    no_tree: bool,
    no_map: bool,
    no_path: bool,
    no_tools: bool,
    no_status: bool,
}
struct Shot {
    path: PathBuf,
    frame: usize,
    requested: bool,
    page: Page,
    started: Instant,
    preview: Option<String>,
    search: Option<String>,
    panel: Option<usize>,
    history_root: Option<PathBuf>,
}
pub struct App {
    page: Page,
    t: Theme,
    disks: Vec<Media>,
    idx: usize,
    part: Option<usize>,
    jobs: Option<Job>,
    history: VecDeque<Log>,
    notice: Option<Notice>,
    dialog: Option<(String, String)>,
    viewer: Option<Viewer>,
    shot: Option<Shot>,
    just_files: bool,
    initial: Option<PathBuf>,
    edit: manager::Editor,
    browse: files::Browser,
    storage: storage::Storage,
    timeline: history::History,
    inspect: inspect::Inspector,
    pools: pools::PoolPanel,
    net: network::Network,
    pe_form: winpe::PeForm,
    boot: boot::BootForm,
    firm: firmware::Firmware,
    batch: usb::Batch,
    drives: drives::Drives,
    sys: system::System,
    help: bool,
    help_tab: usize,
    license_query: String,
    pending_path: Option<PathBuf>,
    compact: bool,
    decimal: bool,
    view: View,
    find: find::Find,
    log_filter: usize,
    log_search: String,
    restore_browse_ctx: Option<(String, String, bool, bool, usize, usize, usize, bool)>,
}
pub fn file_pick() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("打开磁盘、分区或虚拟磁盘文件")
        .add_filter(
            "磁盘与备份镜像",
            &[
                "img", "dd", "raw", "bin", "iso", "ima", "vhd", "vhdx", "vdi", "vmdk", "qcow",
                "qcow2", "hdd", "hds", "sdi", "srs", "dsk",
            ],
        )
        .add_filter("所有文件", &["*"])
        .pick_file()
}
pub fn save_as(name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("另存到新文件")
        .set_file_name(name)
        .save_file()
}
fn choose(ui: &mut Ui, t: Theme, s: &mut String, hint: &str) {
    ui.horizontal(|ui| {
        let w = ui.available_width();
        field(ui, s, (w - 100.).max(130.), hint);
        if t.btn(ui, "浏览")
            && let Some(p) = rfd::FileDialog::new().pick_file()
        {
            *s = p.display().to_string()
        }
    });
}
fn path_str(p: &Path) -> String {
    p.display()
        .to_string()
        .trim_start_matches(r"\\?\")
        .to_owned()
}
fn status_now() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}
fn picked(s: &str) -> Result<PathBuf> {
    let s = s.trim().trim_matches('"');
    ensure!(!s.is_empty(), "请先选择文件");
    Ok(PathBuf::from(s))
}
fn num(s: &str) -> Result<u32> {
    quantity(s)?.try_into().context("数值超出允许范围")
}
fn mib(s: &str) -> Result<u64> {
    quantity(s)?
        .checked_mul(1 << 20)
        .context("容量超出允许范围")
}
fn opt_mib(s: &str, otherwise: u64) -> Result<u64> {
    if s.trim().is_empty() {
        Ok(otherwise)
    } else {
        mib(s)
    }
}
fn small_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, args: Vec<String>) -> Self {
        let ctx = &cc.egui_ctx;
        lang::set_traditional(args.iter().any(|s| s == "--zh-hant"));
        setup_fonts(ctx);
        let t = Theme::new(args.iter().any(|s| s == "--dark"));
        t.apply(ctx);
        let value = |name: &str| {
            args.iter()
                .position(|v| v == name)
                .and_then(|i| args.get(i + 1))
        };
        let shot = value("--snapshot").map(|s| Shot {
            path: PathBuf::from(s),
            frame: 0,
            requested: false,
            page: value("--page")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|i| Page::ALL.get(i).copied())
                .unwrap_or(Page::Home),
            started: Instant::now(),
            preview: value("--preview").cloned(),
            search: value("--search").cloned(),
            history_root: value("--history-root").map(PathBuf::from),
            panel: value("--panel").and_then(|v| v.parse().ok()),
        });
        let practice = args.iter().any(|a| a == "--practice");
        let just_files = practice || shot.is_some() || args.iter().any(|s| s == "--images-only");
        let initial = value("--open")
            .or_else(|| args.first().filter(|s| !s.starts_with("--")))
            .map(PathBuf::from)
            .or_else(|| {
                if practice {
                    std::env::current_exe()
                        .ok()
                        .map(|p| p.with_file_name("practice.sdi"))
                } else {
                    None
                }
            });
        let mut app = Self {
            page: Page::Home,
            t,
            disks: vec![],
            idx: 0,
            part: None,
            jobs: None,
            history: VecDeque::new(),
            notice: None,
            dialog: None,
            viewer: None,
            shot,
            just_files,
            initial,
            edit: Default::default(),
            browse: Default::default(),
            storage: Default::default(),
            timeline: Default::default(),
            inspect: Default::default(),
            pools: Default::default(),
            net: Default::default(),
            pe_form: Default::default(),
            boot: Default::default(),
            firm: Default::default(),
            batch: Default::default(),
            drives: Default::default(),
            sys: Default::default(),
            help: false,
            help_tab: 0,
            license_query: String::new(),
            pending_path: None,
            compact: false,
            decimal: false,
            view: View::default(),
            find: Default::default(),
            log_filter: 0,
            log_search: String::new(),
            restore_browse_ctx: None,
        };
        if !just_files {
            app.refresh_hw()
        } else if let Some(p) = app.initial.take() {
            app.open(p, None, None)
        }
        app
    }
    fn job(&mut self, title: &str, op: impl FnOnce(&Meter) -> Result<Outcome> + Send + 'static) {
        if self.jobs.is_some() {
            self.toast("当前任务尚未结束", false);
            return;
        }
        let m = Meter::default();
        m.begin(title, 0, false);
        let (tx, rx) = mpsc::sync_channel(1);
        let source = self.current().map(|d| d.name.clone()).unwrap_or_default();
        self.jobs = Some(Job {
            title: title.into(),
            m: m.clone(),
            rx,
            start: Instant::now(),
            source,
        });
        self.notice = None;
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&m)))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("当前输入触发了异常，任务已中止")));
            let _ = tx.send(result);
        });
    }
    fn current(&self) -> Option<&Media> {
        self.disks.get(self.idx)
    }
    fn require(&self) -> Result<Media> {
        self.current().cloned().context("请先打开镜像或选择设备")
    }
    fn toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.notice = Some(Notice {
            msg: msg.into(),
            ok,
            at: Instant::now(),
        })
    }
    fn error(&mut self, e: anyhow::Error) {
        self.dialog = Some(("请检查操作".into(), format!("{e:#}")))
    }
    fn action(&mut self, run: impl FnOnce(&mut Self) -> Result<()>) {
        if let Err(e) = run(self) {
            self.error(e)
        }
    }
    fn go(&mut self, page: Page) {
        if self.jobs.is_some() {
            return;
        }
        if self.page != page {
            let files = matches!(page, Page::Files | Page::Recovery);
            if files && self.page != page {
                self.browse.reset_view()
            }
            self.drives = Default::default();
            self.page = page;
            if files
                && self.part.is_none()
                && page == Page::Files
                && self.current().is_some_and(|m| !m.areas.is_empty())
            {
                let i = self
                    .current()
                    .unwrap()
                    .areas
                    .iter()
                    .enumerate()
                    .max_by_key(|e| (!e.1.letter.is_empty(), e.1.bytes))
                    .map(|t| t.0);
                self.choose_part(i)
            }
        }
    }
    fn reset_views(&mut self) {
        self.timeline.full = false;
        self.edit = manager::Editor::default();
        self.browse = Default::default();
        self.inspect = Default::default();
        self.storage.start.clear();
        self.storage.length.clear();
        self.storage.base.clear();
        self.storage.used_only = false;
        self.drives = Default::default();
        self.sys.result.clear();
        self.sys.consent = false;
        self.viewer = None;
    }
    fn select(&mut self, i: usize) {
        if i >= self.disks.len() || self.jobs.is_some() || i == self.idx {
            return;
        }
        if self.idx != i && !self.edit.queue.is_empty() {
            self.toast("请先保存或撤销已安排的变更", false);
            return;
        }
        self.idx = i;
        self.part = None;
        self.reset_views();
    }
    fn choose_part(&mut self, index: Option<usize>) {
        if self.part == index {
            return;
        }
        self.timeline.full = false;
        self.part = index;
        self.edit.boot = None;
        self.edit.fsck = None;
        self.edit.resize_assess = None;
        self.browse.reset_view();
        self.inspect.reset_data();
        // Preserve the active sizing tool while picking a target, including Ctrl+F11
        // from the whole disk view. Never carry over the previous target's edits.
        let op = self.edit.form.op;
        self.edit.form = Default::default();
        if self.edit.tab == 0 && matches!(op, 1 | 3 | 6 | 12 | 13) {
            self.edit.form.op = op;
        }
        self.storage.start.clear();
        self.storage.length.clear();
        if let Some(d) = self.current()
            && let Ok(s) = d.range(self.part)
        {
            self.inspect.lba = (s.start / d.sector as u64).to_string()
        }
    }
    fn refresh_hw(&mut self) {
        if !self.edit.queue.is_empty() {
            self.toast("请先提交或撤销变更", false);
            return;
        }
        self.job("读取设备清单", |_| {
            Ok(Outcome::Hardware(
                device::inventory()
                    .into_iter()
                    .map(Media::physical)
                    .collect(),
            ))
        })
    }
    fn open(&mut self, p: PathBuf, force: Option<u32>, base: Option<PathBuf>) {
        if !self.edit.queue.is_empty() {
            self.toast("请先提交或撤销变更", false);
            return;
        }
        self.job("打开镜像", move |m| {
            Ok(Outcome::Open(Media::image(&p, force, base.as_deref(), m)?))
        })
    }
    fn add(&mut self, d: Media) {
        if !self.edit.queue.is_empty() {
            if !self.disks.iter().any(|v| v.key() == d.key()) {
                self.disks.push(d)
            }
            self.toast("新来源已加入列表，请先提交或撤销已有变更", false);
            return;
        }
        let key = d.key();
        if let Some(i) = self.disks.iter().position(|v| v.key() == key) {
            self.disks[i] = d;
            self.idx = i
        } else {
            self.idx = self.disks.len();
            self.disks.push(d)
        }
        self.part = None;
        self.reset_views();
        self.page = Page::Home;
    }
    pub(super) fn reload_current_partition_files(&mut self, recovery: bool) {
        self.restore_browse_ctx = Some(self.browse.preserve_context());
        self.do_files(recovery);
    }
    fn reload(&mut self, d: &Media) {
        if !self.edit.queue.is_empty() {
            self.toast("请先提交或撤销变更", false);
            return;
        }
        let src = d.source.clone();
        self.job("加载分区与卷参数", move |m| {
            Ok(Outcome::Refresh(match src {
                Source::Recovery { file, .. } => Media::image(&file.path, None, None, m)?,
                _ => Media::load(src, m)?,
            }))
        })
    }
    fn result(&mut self, out: Outcome) -> String {
        match out {
            Outcome::History(v) => self.timeline.loaded(v),
            Outcome::Sharing(host, key) => {
                self.net.hosting = Some(key);
                self.net.host = Some(host);
                "已生成一次性邀请，等待对方连接和本机确认".into()
            }
            Outcome::Hardware(mut v) => {
                self.batch.chosen.clear();
                let old = self.current().map(|d| d.key());
                let n = v.len();
                v.extend(
                    self.disks
                        .drain(..)
                        .filter(|d| d.source.physical().is_none()),
                );
                self.disks = v;
                self.idx = self
                    .disks
                    .iter()
                    .position(|d| Some(d.key()) == old)
                    .unwrap_or(0);
                self.reset_views();
                self.part = None;
                format!("已读取 {n} 块物理磁盘")
            }
            Outcome::Open(d) => {
                let msg = format!("已打开 {}  ·  {} 个分区", d.name, d.areas.len());
                self.add(d);
                msg
            }
            Outcome::Refresh(d) => {
                let old = self
                    .part
                    .and_then(|i| self.current()?.areas.get(i))
                    .map(|a| a.start);
                let rev = d.areas.iter().position(|p| Some(p.start) == old);
                let msg = if d.warnings.is_empty() {
                    format!("分区表已读取，共 {} 个分区", d.areas.len())
                } else {
                    format!("发现 {} 条提示", d.warnings.len())
                };
                self.disks[self.idx] = d;
                self.part = rev;
                self.reset_views();
                msg
            }
            Outcome::SavedEdit(d, p) => {
                self.edit.queue.clear();
                self.add(d);
                format!("已回读工作副本\n{}", path_str(&p))
            }
            Outcome::Written(p, note) => format!("{note}\n{}", path_str(&p)),
            Outcome::Note(s) => s,
            Outcome::Titles(v, n) => {
                self.browse.set_titles(v);
                format!("已为 {n} 个文档生成建议名称")
            }
            Outcome::Listing(v) => {
                let n = v.rows.len();
                let failed = v.rows.iter().filter(|e| !e.dir && !e.readable()).count();
                let deleted = v.rows.iter().filter(|e| e.deleted).count();
                let paused = v.session.as_ref().is_some_and(|s| !s.complete())
                    || v.checkpoint.as_ref().is_some_and(|s| s.paused());
                self.browse.receive(v);
                if let Some(ctx) = self.restore_browse_ctx.take() {
                    self.browse.restore_context(ctx);
                }
                if self
                    .shot
                    .as_ref()
                    .is_some_and(|s| s.page == Page::Files && s.panel == Some(1))
                {
                    self.browse.snapshot_grid();
                }
                format!(
                    "{} {n} 项  ·  已删除 {deleted}  ·  数据映射不全 {failed}",
                    if paused {
                        "已暂停，保留"
                    } else {
                        "已读取"
                    }
                )
            }
            Outcome::MediaFrame(picture) => {
                if let Some(v) = &mut self.viewer {
                    v.v.display = picture;
                    v.texture = None;
                }
                "已解码定位帧".into()
            }
            Outcome::Rendered(index, picture) => {
                if let Some(v) = &mut self.viewer {
                    v.v.display = picture;
                    v.texture = None;
                    v.jump = (index + 1).to_string();
                    if let Some(doc) = &mut v.v.pages {
                        doc.current = index
                    }
                }
                format!("已显示第 {} 页", index + 1)
            }
            Outcome::Preview(v, source_item) => {
                let title = v.title.clone();
                self.viewer = Some(Viewer {
                    v,
                    source_item,
                    texture: None,
                    mode: 0,
                    zoom: 1.,
                    jump: "1".to_owned(),
                    sound: None,
                    movie: None,
                    audible: false,
                    prefer_gpu: false,
                    movie_started: false,
                    seek: 0.,
                });
                format!("已读取 {title}")
            }
            Outcome::Analyzed(a) => {
                let n = a.candidates.len();
                let rec = a.recommended_numbers.len();
                let conf = a.conflicts.len();
                self.edit.found = a.candidates.iter().map(|c| c.partition.clone()).collect();
                self.edit.checked = a
                    .candidates
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| c.recommended.then_some(i))
                    .collect();
                self.edit.analysis = Some(a);
                format!("找到 {n} 个候选卷 · 推荐 {rec} 项 · 重叠冲突组 {conf}")
            }
            Outcome::FsCheck(n, report) => {
                let msg = if report.healthy {
                    format!(
                        "分区 {n} ({}) 一致性体检通过 · 核查 {} 文件 / {} 目录",
                        report.fs, report.summary.files_checked, report.summary.directories_checked
                    )
                } else {
                    format!(
                        "分区 {n} ({}) 发现 {} 严重 / {} 警告",
                        report.fs, report.summary.critical, report.summary.warnings
                    )
                };
                self.edit.fsck = Some((n, report));
                msg
            }
            Outcome::TableDiag(diag) => {
                let msg = if diag.issues.is_empty() {
                    format!("{} 分区表深度诊断通过", diag.scheme)
                } else {
                    format!("{} 分区表发现 {} 条异常", diag.scheme, diag.issues.len())
                };
                self.edit.table_diag = Some(diag);
                msg
            }
            Outcome::ResizeAssess(n, assess) => {
                let msg = if assess.feasible {
                    format!(
                        "分区 {n} 调整可行 · 最小安全容量 {} · 需搬移 {}",
                        bytes(assess.min_sectors * self.current().map_or(512, |d| d.sector as u64)),
                        bytes(assess.relocation_bytes)
                    )
                } else {
                    format!("分区 {n} 存在 {} 项调整阻塞", assess.blockers.len())
                };
                self.edit.resize_assess = Some((n, assess));
                msg
            }
            Outcome::Speed(dir, report) => {
                let msg = format!(
                    "完成 {} 组读写，回读 {} 一致，已清理临时文件。",
                    report.rows.len(),
                    bytes(report.verified_bytes)
                );
                self.inspect.speed.results = Some((dir, report));
                msg
            }
            Outcome::Check(r, ss, out) => {
                let mut s = format!(
                    "{}  ·  读错或差异 {}  ·  {:.1} MiB/s",
                    bytes(r.bytes),
                    bytes(r.failed),
                    r.mib()
                );
                if !r.sha256.is_empty() {
                    s += &format!("\nSHA-256  {}", r.sha256)
                }
                if !r.warning.is_empty() {
                    s += &format!("\n{}", r.warning)
                }
                if let Some(p) = out {
                    s += &format!("\n{}", path_str(&p))
                }
                self.inspect.report = Some((r, ss));
                s
            }
            Outcome::Rescue(path, rep) => {
                let msg = format!(
                    "{}\n平均 {:.1} MiB/s  ·  错误区段 {} 处\n{}",
                    rep.stats.describe(),
                    rep.speed_mib_s,
                    rep.heatmap.regions.len(),
                    path_str(&path)
                );
                self.inspect.rescue_map = Some(rep.heatmap.clone());
                self.storage.rescue_report = Some(rep);
                msg
            }
            Outcome::RescueMap(map) => {
                let msg = format!(
                    "坏块图已加载 · 完好 {} · 缺失 {} · 错误区段 {} 处",
                    bytes(map.good_bytes),
                    bytes(map.bad_bytes),
                    map.regions.len()
                );
                self.inspect.rescue_map = Some(map);
                msg
            }
            Outcome::ContainerInfo(info) => {
                let msg = format!(
                    "{} · 逻辑容量 {} · 快照 {} 个",
                    info.description,
                    bytes(info.virtual_size),
                    info.snapshots.len()
                );
                self.storage.container_info = Some(info);
                msg
            }
            Outcome::ChainOrdered(ordered, chain) => {
                let msg = format!(
                    "已按 UUID 自动排序 {} 层 {} 差分链（逻辑容量 {}）",
                    ordered.len(),
                    chain.format,
                    bytes(chain.virtual_size)
                );
                self.storage.chain = ordered;
                self.storage.chain_notes = chain.warnings;
                msg
            }
            Outcome::AutoRaid(items) => {
                let n = items.len();
                self.storage.auto_guesses = items;
                if n == 0 {
                    "未识别出有效阵列参数，请核对偏移和成员顺序".into()
                } else {
                    format!("跨级别自动识别完成，发现 {n} 组阵列候选")
                }
            }
            Outcome::Bytes(at, v) => {
                let n = v.len();
                self.inspect.raw = Some((at, v));
                format!("已读取 {n} 字节")
            }
            Outcome::Found(v) => {
                let n = v.len();
                self.inspect.matches = v;
                format!("找到 {n} 处匹配，最多保留 10,000 条")
            }
            Outcome::Info(v) => {
                self.inspect.health = v;
                "已读取设备健康信息".into()
            }
            Outcome::Boot(n, b) => {
                let note = format!(
                    "分区 {n}  ·  {}  ·  主引导 LBA {}  /  备份 LBA {}\n{}",
                    b.fs,
                    b.primary_lba,
                    b.backup_lba,
                    b.issues.join("\n")
                );
                self.edit.boot = Some((n, b));
                note
            }
            Outcome::Guesses(items) => {
                let n = items.len();
                self.storage.guesses = items;
                if n == 0 {
                    "没有足够的文件系统证据，未推测盘序".into()
                } else {
                    format!("找到 {n} 个阵列候选，待人工核对")
                }
            }
            Outcome::RaidAudit(detail) => {
                self.dialog = Some(("阵列校验结果".into(), detail.clone()));
                detail
            }
            Outcome::Lvm(v) => {
                let n = v.len();
                self.storage.lvs = v;
                format!("发现 {n} 个逻辑卷")
            }
            Outcome::Pools(v) => {
                let n = v.volumes.len();
                self.pools.parsed = Some(v);
                format!("读取到 {n} 个存储空间")
            }
            Outcome::Ldm(v) => {
                let n = v.len();
                self.storage.ldm = v;
                format!("发现 {n} 个动态卷")
            }
            Outcome::Md(c) => {
                self.storage.level = c.level;
                self.storage.stripe = (c.stripe_bytes / 1024).to_string();
                self.storage.offset = c.offset_bytes.to_string();
                let msg = format!(
                    "已识别 {} · {}，共 {} 个槽位\n{}",
                    c.name,
                    c.level,
                    c.order.len(),
                    c.warning
                );
                self.storage.md = Some(c);
                msg
            }
            Outcome::Allocation(a) => {
                let note = format!(
                    "分配信息 · {} 个区间  需保留 {}",
                    a.ranges.len(),
                    bytes(a.used_bytes)
                );
                self.inspect.alloc = Some(a);
                note
            }
            Outcome::Parts(file, parts) => {
                let n = parts.iter().filter(|p| p.needs_file()).count();
                self.storage.descriptor = Some((file, parts));
                self.storage.links = vec![None; n];
                format!("已读取描述符，请按顺序选择 {n} 个分片")
            }
            Outcome::Firmware(p, menu, message) => {
                self.firm.receive(p, *menu);
                message
            }
            Outcome::BootMenu(p, menu, saved) => {
                let msg = if saved {
                    format!("副本已回读核对\n{}", path_str(&p))
                } else {
                    format!("已加载 {} 个启动项", menu.order.len())
                };
                self.boot.receive(p, *menu);
                msg
            }
            Outcome::ImportReady(op) => {
                let label = op.describe();
                self.queue_op(*op);
                format!("已加入变更  ·  {label}")
            }
            Outcome::UsbBatch(rows) => {
                let n = rows.len();
                self.batch.ready = rows;
                format!("已生成并检验 {n} 份镜像")
            }
            Outcome::DevicePlan(p) => {
                self.drives.plan = Some(p);
                self.drives.clear_text();
                "已核对目标，等待手动确认".into()
            }
            Outcome::DeviceDone(s) => {
                self.drives = Default::default();
                self.dialog = Some(("设备操作结果".into(), s.clone()));
                s
            }
            Outcome::SystemInfo(s) => {
                self.sys.result = s;
                "已读取系统维护信息".into()
            }
        }
    }
    fn poll(&mut self, ctx: &eg::Context) {
        if let Some(job) = &self.jobs {
            ctx.request_repaint_after(Duration::from_millis(52));
            if let Ok(done) = job.rx.try_recv() {
                let j = self.jobs.take().unwrap();
                let (ok, detail) = match done {
                    Ok(v) => (true, self.result(v)),
                    Err(e) => (false, format!("{e:#}")),
                };
                let quiet = matches!(
                    j.title.as_str(),
                    "读取设备清单"
                        | "预览文件"
                        | "切换预览页"
                        | "定位视频帧"
                        | "打开镜像"
                        | "读取扇区"
                        | "浏览文件夹"
                );
                if !ok && !j.m.stop.load(Ordering::Relaxed) {
                    self.dialog = Some((format!("{}未完成", j.title), detail.clone()))
                } else if !quiet && self.shot.is_none() {
                    self.toast(detail.clone(), ok)
                }
                self.history.push_front(Log {
                    time: status_now(),
                    title: j.title,
                    source: j.source,
                    ok,
                    detail,
                    elapsed: j.start.elapsed().as_secs_f32(),
                });
                self.history.truncate(150);
                if let Some(p) = self.initial.take() {
                    self.open(p, None, None)
                }
                if ok
                    && self.jobs.is_none()
                    && self.current().is_some()
                    && let Some(shot) = &mut self.shot
                    && shot.frame == 0
                {
                    let page = shot.page;
                    shot.frame = 1;
                    let panel = shot.panel;
                    let search = shot.search.take();
                    self.go(page);
                    if let Some(query) = search {
                        self.find.query(query)
                    }
                    if let Some(tab) = panel {
                        match page {
                            Page::System if tab <= 12 => self.sys.tab = tab,
                            Page::Backup if tab <= 5 => self.storage.tab = tab,
                            Page::Virtual if tab <= 8 => self.storage.virtual_tab = tab,
                            Page::Partition if tab <= 5 => self.edit.tab = tab,
                            Page::Partition if (10..=23).contains(&tab) => {
                                self.edit.tab = 0;
                                self.edit.form.op = tab - 10;
                            }
                            Page::Diagnose if tab <= 4 => self.inspect.tab = tab,
                            _ => {}
                        }
                    }
                    let n = self.current().map_or(0, |d| d.areas.len());
                    match page {
                        Page::Files | Page::Recovery => {
                            self.choose_part(if n == 0 {
                                None
                            } else {
                                Some(usize::from(page == Page::Recovery && n > 1))
                            });
                            if page == Page::Recovery && panel == Some(3) {
                                self.browse.mode = 3;
                                self.smart_files();
                            } else {
                                self.do_files(page == Page::Recovery);
                            }
                        }
                        Page::Backup if panel == Some(5) => {
                            if n > 0 {
                                self.choose_part(Some(0));
                            }
                            if let Some(root) =
                                self.shot.as_ref().and_then(|s| s.history_root.clone())
                            {
                                self.open_history(root, None);
                            }
                        }
                        Page::Sectors => self.read_sector(),
                        Page::Partition if n > 0 => self.choose_part(Some(0)),
                        _ => {}
                    }
                }
                if ok
                    && self.jobs.is_none()
                    && self.browse.listing.is_some()
                    && let Some(name) = self.shot.as_mut().and_then(|shot| shot.preview.take())
                {
                    if let (Some(item), Some(disk)) = (
                        self.browse
                            .listing
                            .as_ref()
                            .and_then(|l| l.rows.iter().find(|v| !v.dir && v.name == name))
                            .cloned(),
                        self.current().cloned(),
                    ) {
                        self.job("预览文件", move |m| {
                            let preview = item.preview(&disk, m)?;
                            Ok(Outcome::Preview(preview, Some(item)))
                        })
                    } else {
                        self.dialog = Some(("检查预览输入".into(), name))
                    }
                }
                ctx.request_repaint()
            }
        }
    }
    fn common(&mut self, ui: &mut Ui) {
        let t = self.t;
        let Some(d) = self.current().cloned() else {
            return;
        };
        card(ui, t, 12, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(30., 30.), Sense::hover());
                icon(
                    ui.painter(),
                    if d.source.physical().is_some() {
                        Icon::Drive
                    } else {
                        Icon::Stack
                    },
                    r.center(),
                    21.,
                    t.accent,
                );
                let mut idx = self.idx;
                ComboBox::from_id_salt("active_media")
                    .width((ui.available_width() * 0.36).clamp(175., 325.))
                    .truncate()
                    .selected_text(format!("{}   ·   {}", d.name, size(d.len, self.decimal)))
                    .show_ui(ui, |ui| {
                        for (i, m) in self.disks.iter().enumerate() {
                            ui.selectable_value(
                                &mut idx,
                                i,
                                format!(
                                    "{}   ·   {}   {}",
                                    m.name,
                                    m.bus,
                                    size(m.len, self.decimal)
                                ),
                            );
                        }
                    });
                let mut part = self.part;
                ComboBox::from_id_salt("active_part")
                    .width((ui.available_width() * 0.62).clamp(160., 320.))
                    .truncate()
                    .selected_text(d.scope(part))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut part,
                            None,
                            format!("整盘   ·   {}", bytes(d.len)),
                        );
                        for (i, a) in d.areas.iter().enumerate() {
                            ui.selectable_value(
                                &mut part,
                                Some(i),
                                format!("{}  ·  {}  {}", a.title(), a.fs, bytes(a.bytes)),
                            );
                        }
                    });
                if idx != self.idx {
                    self.select(idx)
                } else if self.part != part {
                    self.choose_part(part)
                }
                right(ui, |ui| {
                    if t.mini(ui, Icon::Refresh, "重新读取分区表与文件系统参数") {
                        self.reload(&d)
                    }
                    if ui.available_width() > 80. {
                        t.pill(ui, &d.scheme, t.muted, t.low)
                    }
                });
            });
            // 分区快速切换芯片条（单盘多分区时一键切换）
            if !d.areas.is_empty() && !self.view.no_tree {
                ui.add_space(4.);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6., 4.);
                    if t.chip(ui, self.part.is_none(), format!("整盘 ({})", size(d.len, self.decimal))) {
                        self.choose_part(None);
                    }
                    for (i, a) in d.areas.iter().enumerate() {
                        let fs = if a.fs.is_empty() { "RAW" } else { &a.fs };
                        let caption = format!("#{} {} · {} · {}", a.number, a.title(), fs, size(a.bytes, self.decimal));
                        if t.chip(ui, self.part == Some(i), caption) {
                            self.choose_part(Some(i));
                        }
                    }
                });
            }
        });
        ui.add_space(8.);
    }
    fn nav(&mut self, ctx: &eg::Context) {
        let compact = self.compact;
        let width = if compact { 76. } else { 197. };
        let t = self.t;
        SidePanel::left("nav")
            .resizable(false)
            .exact_width(width)
            .frame(
                Frame::new()
                    .fill(NAVY)
                    .inner_margin(Margin::symmetric(12, 14)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 3.;
                let (logo, rs) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 55.), Sense::click());
                if rs.clicked() {
                    self.go(Page::Home)
                }
                mark(ui.painter(), pos2(logo.left() + 24., logo.center().y), 38.);
                if !compact {
                    label(
                        ui.painter(),
                        pos2(logo.left() + 51., logo.center().y - 1.),
                        Align2::LEFT_CENTER,
                        loc("盘序"),
                        bold(21.),
                        Color32::WHITE,
                    );
                    label(
                        ui.painter(),
                        pos2(logo.left() + 103., logo.center().y + 1.),
                        Align2::LEFT_CENTER,
                        "Strata",
                        bold(17.),
                        rgb(0xa2b6d1),
                    );
                }
                let short = ctx.screen_rect().height() < 730.;
                ui.add_space(if short { 5. } else { 14. });
                for (i, page) in Page::ALL.iter().copied().enumerate() {
                    if i == 4 || i == 8 {
                        let (r, _) = ui.allocate_exact_size(
                            vec2(ui.available_width(), if short { 14. } else { 26. }),
                            Sense::hover(),
                        );
                        ui.painter().hline(
                            r.left() + 9. ..=r.right() - 9.,
                            r.center().y,
                            Stroke::new(1_f32, rgb(0x2a3a54)),
                        );
                    }
                    let (r, resp) = ui.allocate_exact_size(
                        vec2(ui.available_width(), if short { 36. } else { 41. }),
                        Sense::click(),
                    );
                    let active = self.page == page;
                    let fg = if active {
                        Color32::WHITE
                    } else {
                        rgb(0xb7c7dc)
                    };
                    if active || resp.hovered() {
                        ui.painter().rect_filled(
                            r,
                            9,
                            if active { rgb(0x2a405f) } else { rgb(0x20334f) },
                        );
                    }
                    if active {
                        ui.painter().rect_filled(
                            Rect::from_center_size(
                                pos2(r.left() + 2., r.center().y),
                                vec2(3., 17.),
                            ),
                            2,
                            SEA,
                        );
                    }
                    icon(
                        ui.painter(),
                        page.icon(),
                        pos2(r.left() + 25., r.center().y),
                        19.,
                        if active { SEA } else { fg },
                    );
                    if !compact {
                        label(
                            ui.painter(),
                            pos2(r.left() + 48., r.center().y),
                            Align2::LEFT_CENTER,
                            loc(page.title()),
                            if active { bold(15.) } else { font(15.) },
                            fg,
                        );
                        if page == Page::Partition && !self.edit.queue.is_empty() {
                            label(
                                ui.painter(),
                                pos2(r.right() - 17., r.center().y),
                                Align2::CENTER_CENTER,
                                self.edit.queue.len(),
                                bold(13.),
                                SEA,
                            )
                        }
                    }
                    if resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(loc(page.title()))
                        .clicked()
                    {
                        self.go(page)
                    }
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    if ui.available_height() < 36. {
                        return;
                    }
                    let (r, res) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 39.), Sense::click());
                    let color = rgb(0xb7c7dc);
                    if res.hovered() {
                        ui.painter().rect_filled(r, 8, rgb(0x223552));
                    }
                    icon(
                        ui.painter(),
                        Icon::Book,
                        pos2(r.left() + 25., r.center().y),
                        18.,
                        color,
                    );
                    if !compact {
                        label(
                            ui.painter(),
                            pos2(r.left() + 48., r.center().y),
                            Align2::LEFT_CENTER,
                            loc("使用帮助"),
                            font(14.),
                            color,
                        );
                        label(
                            ui.painter(),
                            pos2(r.right() - 10., r.center().y),
                            Align2::RIGHT_CENTER,
                            "0.4.0",
                            font(12.),
                            rgb(0x8093ad),
                        );
                    }
                    if res
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(loc("帮助 · F1"))
                        .clicked()
                    {
                        self.help = true
                    }
                    if !compact
                        && ui.available_height() > 66.
                        && (!self.view.no_status || self.page == Page::System)
                    {
                        ui.add_space(8.);
                        let (r, _) =
                            ui.allocate_exact_size(vec2(ui.available_width(), 53.), Sense::hover());
                        let direct = self.page == Page::System && matches!(self.sys.tab, 4..=6);
                        ui.painter().rect_filled(
                            r,
                            10,
                            if direct { rgb(0x4b3530) } else { rgb(0x1b3646) },
                        );
                        icon(
                            ui.painter(),
                            Icon::Shield,
                            pos2(r.left() + 25., r.center().y),
                            20.,
                            SEA,
                        );
                        label(
                            ui.painter(),
                            pos2(r.left() + 46., r.center().y - 9.),
                            Align2::LEFT_CENTER,
                            if direct {
                                "系统操作"
                            } else if self.just_files {
                                "仅浏览镜像"
                            } else {
                                "源盘只读"
                            },
                            bold(13.),
                            if direct { rgb(0xffc38b) } else { SEA },
                        );
                        label(
                            ui.painter(),
                            pos2(r.left() + 46., r.center().y + 10.),
                            Align2::LEFT_CENTER,
                            if direct {
                                "请核对实际目标"
                            } else {
                                "变更另存为镜像"
                            },
                            font(12.),
                            rgb(0xb0c9d0),
                        );
                    }
                    let _ = t;
                });
            });
    }
    fn top(&mut self, ui: &mut Ui) {
        let t = self.t;
        ui.horizontal(|ui| {
            ui.label(strong(loc(self.page.title()), 25., t.text));
            if self.page == Page::Home && ui.available_width() > 595. {
                ui.add_space(4.);
                t.pill(ui, format!("{} 个来源", self.disks.len()), t.muted, t.card)
            }
            right(ui, |ui| {
                if !self.view.no_tools {
                    if t.button(ui, Icon::Open, "打开镜像", true)
                        .on_hover_text(loc("Ctrl + O  ·  也可拖入文件"))
                        .clicked()
                        && let Some(p) = file_pick()
                    {
                        self.open(p, None, None)
                    }
                    if t.button(ui, Icon::Add, "新建镜像", false).clicked() {
                        self.storage.virtual_tab = 0;
                        self.go(Page::Virtual)
                    }
                }
                if t.mini(ui, Icon::Search, "查找功能 · Ctrl + K") {
                    self.find.begin()
                }
                ui.menu_button(loc("视图"), |ui| {
                    ui.set_min_width(168.);
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(!lang::use_traditional(), "简体中文")
                            .clicked()
                        {
                            lang::set_traditional(false)
                        }
                        if ui
                            .selectable_label(lang::use_traditional(), "繁體中文")
                            .clicked()
                        {
                            lang::set_traditional(true)
                        }
                    });
                    ui.separator();
                    for (hidden, name) in [
                        (&mut self.view.no_tools, "镜像工具栏"),
                        (&mut self.view.no_status, "来源状态栏"),
                        (&mut self.view.no_map, "磁盘分区图"),
                        (&mut self.view.no_tree, "文件目录树"),
                        (&mut self.view.no_path, "当前路径"),
                    ] {
                        let mut shown = !*hidden;
                        if ui.checkbox(&mut shown, loc(name)).changed() {
                            *hidden = !shown
                        }
                    }
                    ui.checkbox(&mut self.decimal, loc("十进制容量"));
                    ui.separator();
                    if ui.button(loc("还原视图")).clicked() {
                        self.view = View::default();
                        self.decimal = false;
                        ui.close_menu()
                    }
                    if ui.button(loc("退出盘序")).clicked() {
                        ui.ctx().send_viewport_cmd(ViewportCommand::Close)
                    }
                });
                if t.mini(
                    ui,
                    if t.dark { Icon::Sun } else { Icon::Moon },
                    "切换明暗主题",
                ) {
                    self.t = Theme::new(!t.dark);
                    self.t.apply(ui.ctx())
                }
                if t.mini(ui, Icon::Refresh, "刷新全部设备 · F5") {
                    if self.just_files {
                        if let Some(d) = self.current().cloned() {
                            self.reload(&d)
                        }
                    } else {
                        self.refresh_hw()
                    }
                }
            });
        });
        ui.add_space(12.);
    }
    fn empty(&mut self, ui: &mut Ui) {
        let t = self.t;
        card(ui, t, 25, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(44.);
                let (r, _) = ui.allocate_exact_size(vec2(80., 80.), Sense::hover());
                ui.painter().circle_filled(r.center(), 39., t.tint);
                icon(ui.painter(), Icon::Drive, r.center(), 39., t.accent);
                ui.label(strong(
                    if self.jobs.is_some() {
                        "正在读取磁盘清单"
                    } else {
                        "打开磁盘或镜像开始工作"
                    },
                    21.,
                    t.text,
                ));
                t.tip(
                    ui,
                    loc("将镜像拖入窗口，或创建一份带有多个文件系统和删除记录的练习盘。"),
                );
                ui.add_space(8.);
                if let Some(p) = std::env::current_exe()
                    .ok()
                    .map(|p| p.with_file_name("practice.sdi"))
                    .filter(|p| p.is_file())
                {
                    if t.primary(ui, "打开随包练习盘") {
                        self.open(p, None, None)
                    }
                    ui.add_space(4.);
                    t.tip(
                        ui,
                        loc("练习盘包含三个分区和一份已删除的文本，打开时无需管理员权限。"),
                    );
                    if t.btn(ui, "另建练习镜像") {
                        self.demo()
                    }
                } else if t.primary(ui, "创建练习镜像") {
                    self.demo()
                }
                ui.add_space(58.);
            });
        });
    }
    fn demo(&mut self) {
        if let Some(p) = save_as("盘序练习盘.sdi") {
            self.job("生成练习镜像", move |m| {
                sample::create(&p, true, m)?;
                Ok(Outcome::Open(Media::image(&p, None, None, m)?))
            })
        }
    }
}
