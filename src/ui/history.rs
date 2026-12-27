use super::*;
use std::sync::Arc;
use strata::history::{self, Changes, Snapshot, Summary};

pub(super) struct View {
    root: PathBuf,
    all: Vec<Summary>,
    broken: Vec<String>,
    point: Option<Arc<Snapshot>>,
    changes: Option<Changes>,
}
impl View {
    fn read(root: PathBuf, which: Option<String>, m: &Meter) -> Result<Self> {
        let history::Index {
            valid: all,
            errors: broken,
        } = history::index(&root, m)?;
        let mut point = None;
        let mut changes = None;
        if let Some(index) = which
            .and_then(|id| all.iter().position(|e| e.id == id))
            .or_else(|| (!all.is_empty()).then_some(0))
        {
            m.check()?;
            let p = Snapshot::open(&root, &all[index].id)?;
            if let Some(prev) = all.get(index + 1) {
                let older = Snapshot::open(&root, &prev.id)?;
                changes = Some(p.compare(&older));
            }
            point = Some(Arc::new(p));
        }
        Ok(Self {
            root,
            all,
            broken,
            point,
            changes,
        })
    }
}
pub(super) struct History {
    path: String,
    title: String,
    filter: String,
    view: Option<Box<View>>,
    mode: usize,
    fs: &'static str,
    length: String,
    pub(super) full: bool,
}
impl Default for History {
    fn default() -> Self {
        Self {
            path: String::new(),
            title: String::new(),
            filter: String::new(),
            view: None,
            mode: 0,
            fs: "NTFS",
            length: "128".into(),
            full: false,
        }
    }
}
impl History {
    pub fn loaded(&mut self, view: Box<View>) -> String {
        let msg = if let Some(ref p) = view.point {
            self.length = (((p.summary.bytes >> 20) + 32)
                .max(64)
                .max(p.summary.capacity.div_ceil(1 << 20) + 2))
            .to_string();
            p.summary.describe()
        } else if !view.broken.is_empty() {
            "备份清单损坏，请查看已跳过的版本".into()
        } else {
            "备份库中还没有时间点".into()
        };
        self.path = path_str(&view.root);
        self.filter.clear();
        self.full = false;
        self.view = Some(view);
        msg
    }
}
const FILESYSTEMS: [(&str, &str); 6] = [
    ("NTFS", "NTFS"),
    ("exFAT", "exFAT"),
    ("FAT", "自动 FAT"),
    ("FAT16", "FAT16"),
    ("FAT32", "FAT32"),
    ("FAT12", "FAT12"),
];
enum Action {
    Reload(Option<String>),
    Capture,
    Verify,
    Prune,
    Export,
    One(usize),
    Image,
    Copy,
}
impl App {
    pub(super) fn open_history(&mut self, root: PathBuf, which: Option<String>) {
        self.job("读取文件时间点", move |m| {
            Ok(Outcome::History(Box::new(View::read(root, which, m)?)))
        })
    }
    fn point_action(&mut self, act: Action) -> Result<()> {
        let root = picked(&self.timeline.path).context("请先选择一个备份库位置")?;
        match act {
            Action::Reload(which) => {
                self.open_history(root, which);
                return Ok(());
            }
            Action::Capture => {
                let d = self.require()?;
                ensure!(
                    self.part.is_some() || d.areas.is_empty(),
                    "请先在上方选择一个数据分区"
                );
                let area = d.range(self.part)?;
                let title = if self.timeline.title.trim().is_empty() {
                    format!("数据备份 · {}", chrono::Local::now().format("%m-%d %H:%M"))
                } else {
                    self.timeline.title.trim().to_owned()
                };
                self.job("创建文件时间点", move |m| {
                    let info = history::capture(&d, area, &root, &title, m)?;
                    Ok(Outcome::History(Box::new(View::read(
                        root,
                        Some(info.id),
                        m,
                    )?)))
                });
                return Ok(());
            }
            _ => (),
        }
        let point = self
            .timeline
            .view
            .as_ref()
            .and_then(|v| v.point.clone())
            .context("请先加载一个时间点")?;
        let fs = self.timeline.fs;
        match act {
            Action::One(i) => {
                let name = point.rows().get(i).context("文件清单已更换")?.path.clone();
                if let Some(out) = save_as(name.rsplit('/').next().unwrap_or("file.bin")) {
                    self.job("提取文件", move |m| {
                        point.extract(&name, &out, m)?;
                        Ok(Outcome::Written(out, "已核对文件摘要".into()))
                    });
                }
            }
            Action::Verify => self.job("验证时间点", move |m| {
                let rep = point.verify_detailed(m)?;
                if rep.healthy {
                    Ok(Outcome::Note(format!(
                        "全部数据核对通过 · {} 文件 / {} 唯一块 · {}",
                        rep.total_files,
                        rep.unique_blocks_checked,
                        point.summary.describe()
                    )))
                } else {
                    Ok(Outcome::Note(format!(
                        "发现损坏：{} 个受损文件 / {} 个损坏块（正常 {}/{} 文件）",
                        rep.damaged_files,
                        rep.corrupted_blocks.len(),
                        rep.ok_files,
                        rep.total_files
                    )))
                }
            }),
            Action::Prune => {
                let policy = history::RetentionPolicy {
                    keep_latest: Some(5),
                    max_age_days: None,
                    protect_ids: vec![point.summary.id.clone()],
                    gc_blocks: true,
                    force_gc_on_damaged_manifests: false,
                };
                self.job("清理历史版本并回收块", move |m| {
                    let rep = history::prune(&root, &policy, m)?;
                    Ok(Outcome::Note(format!(
                        "清理完成 · 移除 {} 个旧版本 · 保留 {} 个 · 回收 {} 个未引用块 ({})",
                        rep.removed_points.len(),
                        rep.kept_points.len(),
                        rep.removed_blocks,
                        bytes(rep.reclaimed_bytes)
                    )))
                });
            }
            Action::Export => {
                if let Some(parent) = rfd::FileDialog::new()
                    .set_title("在所选位置创建新的还原文件夹")
                    .pick_folder()
                {
                    let out = parent.join(format!(
                        "还原-{}-{}",
                        &point.summary.id[..17],
                        &point.summary.id[18..24]
                    ));
                    self.job("展开时间点", move |m| {
                        point.export(&out, m)?;
                        Ok(Outcome::Written(out, "文件已导出并逐个回读".into()))
                    });
                }
            }
            Action::Image => {
                let len = mib(&self.timeline.length)?;
                if let Some(out) = save_as("历史数据.img") {
                    self.job("还原至新磁盘镜像", move |m| {
                        point.new_image(&out, len, fs, m)?;
                        Ok(Outcome::Written(out, "已生成并校验新 GPT 数据盘".into()))
                    });
                }
            }
            Action::Copy => {
                let d = self.require()?;
                let number = d
                    .areas
                    .get(self.part.context("请先选择要替换的目标分区")?)
                    .context("分区不存在")?
                    .number;
                ensure!(self.timeline.full, "请先确认副本中的分区替换");
                self.timeline.full = false;
                if let Some(out) = save_as("还原副本.img") {
                    self.job("还原至目标镜像的工作副本", move |m| {
                        point.restore_copy(&d, number, fs, &out, m)?;
                        Ok(Outcome::Written(out, "已写入并校验目标数据分区".into()))
                    });
                }
            }
            _ => (),
        }
        Ok(())
    }
    pub(super) fn history_ui(&mut self, ui: &mut Ui) {
        let t = self.t;
        let current = self.current();
        let available = current.is_some_and(|d| {
            matches!(d.source, Source::Image { .. } | Source::Archive { .. })
                && (self.part.is_some() || d.areas.is_empty())
        });
        let target = current.and_then(|d| {
            self.part
                .and_then(|i| d.areas.get(i))
                .map(|a| format!("{}  ·  分区 {}  {} ", d.name, a.number, bytes(a.bytes)))
        });
        let mut command = None;
        let state = &mut self.timeline;
        ui.horizontal_wrapped(|ui| {
            ui.label(strong(loc("备份库"), 14., t.text));
            let w = (ui.available_width() - 185.).clamp(160., 540.);
            if field(ui, &mut state.path, w, "选择存放 StrataHistory 的上级目录").changed()
            {
                state.view = None;
            }
            if t.btn(ui, "选目录")
                && let Some(p) = rfd::FileDialog::new()
                    .set_title("存放 StrataHistory 的文件夹")
                    .pick_folder()
            {
                state.path = path_str(&p);
                state.view = None;
                if p.join("StrataHistory").exists() {
                    command = Some(Action::Reload(None));
                }
            }
            if t.button(ui, Icon::Refresh, "加载", false).clicked() {
                command = Some(Action::Reload(None));
            }
        });
        if available {
            ui.horizontal_wrapped(|ui| {
                ui.label(strong(loc("新版本"), 14., t.text));
                field(ui, &mut state.title, 232., "选填 · 为这次备份起名");
                if t.button(ui, Icon::Add, "创建时间点", true).clicked() {
                    command = Some(Action::Capture);
                }
                t.pill(ui, "文件级增量", t.green, t.mint);
            });
        } else {
            t.tip(ui,loc("选取静态镜像中的 FAT、exFAT、NTFS 或 ext2/3/4 数据分区，即可创建时间点。已有备份库可单独加载。"));
        }
        t.tip(ui,loc("仅保存名称、目录与内容，不加密。时间、权限和引导信息请用整盘备份保留。请保管整个 StrataHistory。"));
        if let Some(v) = &state.view
            && !v.broken.is_empty()
        {
            ui.collapsing(
                strong(
                    format!("已跳过 {} 份异常清单，展开查看", v.broken.len()),
                    14.,
                    t.alert,
                ),
                |ui| {
                    for e in v.broken.iter().take(8) {
                        ui.label(txt(e, 13., t.muted));
                    }
                },
            );
        }
        if let Some(v) = &state.view
            && let Some(p) = &v.point
        {
            let info = &p.summary;
            t.line(ui);
            ui.horizontal_wrapped(|ui| {
                t.pill(ui, format!("{} 个版本", v.all.len()), t.accent, t.tint);
                ComboBox::from_id_salt("history_which")
                    .width(308.)
                    .selected_text(format!("{}    {}", info.when, info.title))
                    .show_ui(ui, |ui| {
                        for row in &v.all {
                            if ui
                                .selectable_label(
                                    row.id == info.id,
                                    format!(
                                        "{}  ·  {}    {}",
                                        row.when,
                                        row.title,
                                        bytes(row.bytes)
                                    ),
                                )
                                .clicked()
                            {
                                command = Some(Action::Reload(Some(row.id.clone())));
                            }
                        }
                    });
                if t.button(ui, Icon::Check, "深度验证", false).clicked() {
                    command = Some(Action::Verify);
                }
                if v.all.len() > 5 && t.btn(ui, "保留最新 5 版并回收块") {
                    command = Some(Action::Prune);
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(strong(
                    format!("{}  ·  {}", info.fs, bytes(info.bytes)),
                    16.,
                    t.text,
                ));
                ui.label(txt(
                    format!("{} 个文件，{} 个目录", info.files, info.dirs),
                    13.,
                    t.muted,
                ));
                t.pill(
                    ui,
                    format!("复用 {}", bytes(info.bytes - info.added)),
                    t.green,
                    t.mint,
                );
                t.pill(
                    ui,
                    format!("新增块占用 {}", bytes(info.packed)),
                    t.accent,
                    t.tint,
                );
            });
            ui.horizontal_wrapped(|ui| {
                for (i, name) in ["文件", "与上次比较", "还原"].iter().enumerate() {
                    if t.tab(ui, state.mode == i, name) {
                        state.mode = i;
                        state.full = false;
                    }
                }
                if state.mode == 0 {
                    field(ui, &mut state.filter, 160., "筛选路径");
                }
            });
            match state.mode {
                0 => {
                    let filter = state.filter.to_lowercase();
                    let rows: Vec<_> = p
                        .rows()
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| {
                            filter.is_empty() || e.path.to_lowercase().contains(&filter)
                        })
                        .collect();
                    if rows.is_empty() {
                        t.tip(ui, loc("没有匹配的文件或目录"));
                    }
                    ScrollArea::vertical()
                        .max_height(304.)
                        .id_salt("h_rows")
                        .show_rows(ui, 30., rows.len(), |ui, range| {
                            for pos in range {
                                let (i, e) = rows[pos];
                                ui.push_id(i, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.allocate_ui_with_layout(
                                            vec2(60., 28.),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                if e.dir {
                                                    t.pill(ui, "目录", t.muted, t.low);
                                                } else if t.btn(ui, "提取") {
                                                    command = Some(Action::One(i));
                                                }
                                            },
                                        );
                                        ui.add_sized(
                                            [86., 23.],
                                            Label::new(txt(
                                                if e.dir { "—".into() } else { bytes(e.size) },
                                                13.,
                                                t.muted,
                                            )),
                                        );
                                        ui.add(Label::new(txt(&e.path, 14., t.text)).truncate())
                                            .on_hover_text(format!("{}\n{}", e.path, e.hash));
                                    })
                                });
                            }
                        });
                }
                1 => {
                    if let Some(diff) = &v.changes {
                        t.tip(
                            ui,
                            loc("与库中上一个可读取的版本比较。重命名显示为新增和移除。"),
                        );
                        let groups = [
                            ("新增", &diff.added, t.green),
                            ("内容变化", &diff.changed, t.accent),
                            ("移除", &diff.removed, t.alert),
                        ];
                        let total = groups.iter().map(|(_, rows, _)| rows.len()).sum::<usize>();
                        if total == 0 {
                            t.pill(ui, "目录和内容相同", t.green, t.mint);
                        }
                        ScrollArea::vertical()
                            .max_height(280.)
                            .id_salt("h_diff")
                            .show_rows(ui, 26., total, |ui, range| {
                                for mut i in range {
                                    for (name, rows, c) in groups {
                                        if let Some(path) = rows.get(i) {
                                            ui.horizontal(|ui| {
                                                ui.label(strong(name, 13., c));
                                                ui.add(
                                                    Label::new(txt(path, 14., t.text)).truncate(),
                                                )
                                                .on_hover_text(path);
                                            });
                                            break;
                                        }
                                        i -= rows.len();
                                    }
                                }
                            });
                    } else {
                        t.tip(ui, loc("这是最早的时间点。创建更多版本即可查看变更。"));
                    }
                }
                _ => {
                    if t.button(ui, Icon::Open, "全部导出到新文件夹", false)
                        .clicked()
                    {
                        command = Some(Action::Export);
                    }
                    t.line(ui);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("新容量"));
                        field(ui, &mut state.length, 90., "MiB");
                        ui.label("MiB");
                        let before = state.fs;
                        combo(ui, "past_fs", &mut state.fs, &FILESYSTEMS);
                        if before != state.fs {
                            state.full = false;
                        }
                        if t.button(ui, Icon::Drive, "建立新 GPT 镜像", true).clicked() {
                            command = Some(Action::Image);
                        }
                    });
                    t.tip(
                        ui,
                        loc("可指定不同容量与文件系统，需留出元数据空间。新磁盘仅承载数据。"),
                    );
                    if let Some(what) = target.filter(|_| available) {
                        t.line(ui);
                        ui.label(strong(format!("工作副本目标    {what}"), 14., t.text));
                        ui.checkbox(
                            &mut state.full,
                            format!(
                                "在副本中将此分区重新格式化为 {} 并用时间点替换现有内容",
                                state.fs
                            ),
                        );
                        ui.add_enabled_ui(state.full, |ui| {
                            if t.button(ui, Icon::Restore, "另存还原副本", false).clicked() {
                                command = Some(Action::Copy);
                            }
                        });
                    }
                }
            }
        }
        if let Some(cmd) = command {
            self.action(|app| app.point_action(cmd));
        }
    }
}
