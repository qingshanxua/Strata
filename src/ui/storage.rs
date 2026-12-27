use super::*;
pub(super) struct Storage {
    pub tab: usize,
    pub start: String,
    pub length: String,
    pub base: String,
    rescue: String,
    rescue_priority: strata::rescue::ReadPriority,
    rescue_all_phases: bool,
    rescue_retries: u8,
    pub rescue_report: Option<Box<strata::rescue::RescueReport>>,
    pub container_info: Option<vdisk::ContainerInfo>,
    pub chain_notes: Vec<String>,
    pub auto_guesses: Vec<vdisk::RaidAutoGuess>,
    method: usize,
    pub used_only: bool,
    quality: vault::Level,
    reverse: bool,
    skip: bool,
    retries: u8,
    verify: bool,
    block: u32,
    compare: String,
    restore: String,
    len: String,
    unit: u64,
    fmt: Format,
    create_fmt: Format,
    sparse_raw: bool,
    sector: u32,
    scheme: usize,
    parts: String,
    fs: usize,
    raw: u32,
    members: Vec<Option<PathBuf>>,
    pub stripe: String,
    pub offset: String,
    delay: String,
    pub level: RaidLevel,
    pub descriptor: Option<(Stamp, Vec<vdisk::VmdkPart>)>,
    pub links: Vec<Option<PathBuf>>,
    pub chain: Vec<PathBuf>,
    clone_target_mib: String,
    clone_allocated: bool,
    grow: String,
    compress: bool,
    basic_gpt: bool,
    pub guesses: Vec<vdisk::RaidGuess>,
    pub lvs: Vec<vdisk::LvmVolume>,
    pub md: Option<vdisk::MdConfig>,
    pub ldm: Vec<vdisk::LdmVolume>,
    rebuild: bool,
    pub virtual_tab: usize,
}
impl Default for Storage {
    fn default() -> Self {
        Self {
            guesses: vec![],
            descriptor: None,
            links: vec![],
            chain: vec![],
            clone_target_mib: String::new(),
            clone_allocated: true,
            grow: String::new(),
            compress: false,
            basic_gpt: true,
            tab: 0,
            start: String::new(),
            length: String::new(),
            base: String::new(),
            rescue: String::new(),
            rescue_priority: strata::rescue::ReadPriority::Sequential,
            rescue_all_phases: true,
            rescue_retries: 3,
            rescue_report: None,
            container_info: None,
            chain_notes: vec![],
            auto_guesses: vec![],
            method: 0,
            used_only: false,
            quality: vault::Level::Fast,
            reverse: false,
            skip: false,
            retries: 0,
            verify: true,
            block: 1024,
            compare: String::new(),
            restore: String::new(),
            len: "256".into(),
            unit: 1 << 20,
            fmt: Format::Vhdx,
            create_fmt: Format::Raw,
            sparse_raw: false,
            sector: 512,
            scheme: 1,
            parts: "1".into(),
            fs: super::manager::FS.len(),
            raw: 512,
            members: vec![],
            stripe: "64".into(),
            offset: "0".into(),
            delay: "1".into(),
            level: RaidLevel::Raid0,
            lvs: vec![],
            md: None,
            ldm: vec![],
            rebuild: false,
            virtual_tab: 0,
        }
    }
}
impl Storage {
    fn span(&self, s: Span, ss: u32) -> Result<Span> {
        let parse = |v: &str| -> Result<u64> {
            quantity(v)?
                .checked_mul(ss as u64)
                .context("输入的扇区数过大")
        };
        let start = if self.start.is_empty() {
            0
        } else {
            parse(&self.start)?
        };
        ensure!(start < s.len, "起点位于范围之外");
        let len = if self.length.is_empty() {
            s.len - start
        } else {
            parse(&self.length)?
        };
        Span::new(s.start + start, len, s.start + s.len)
    }
    fn stamps(&self, empty: bool) -> Result<Vec<Option<Stamp>>> {
        let mut v = vec![];
        for p in &self.members {
            if let Some(p) = p {
                v.push(Some(Stamp::capture(p)?))
            } else if empty {
                v.push(None)
            }
        }
        ensure!(!v.is_empty(), "请添加成员镜像");
        Ok(v)
    }
    fn files(&self) -> Result<Vec<Stamp>> {
        Ok(self.stamps(false)?.into_iter().flatten().collect())
    }
    fn stripe_bytes(&self) -> Result<u64> {
        if matches!(self.stripe.trim(), "0.5" | ".5") {
            return Ok(512);
        }
        quantity(&self.stripe)?
            .checked_mul(1024)
            .context("条带配置过大")
    }
    fn changed(&mut self) {
        self.guesses.clear();
        self.auto_guesses.clear();
        self.lvs.clear();
        self.ldm.clear();
        self.md = None
    }
}
fn format_ui(ui: &mut Ui, sel: &mut Format) {
    ComboBox::from_id_salt("out_format")
        .width(154.)
        .selected_text(sel.to_string())
        .show_ui(ui, |ui| {
            for f in Format::OUTPUTS {
                ui.selectable_value(sel, f, f.to_string());
            }
        });
}
impl App {
    fn rescue_ui(&mut self, ui: &mut Ui) {
        use strata::rescue::{Action, ReadPriority, RescueOptions, Snapshot};
        let t = self.t;
        t.section(ui, "四阶段专业坏盘抢救与断点续传");
        t.tip(ui,loc("工业级四阶段策略：阶段1 正向大块自适应跳错 → 阶段2 逆向边缘抢救 → 阶段3 坏区二分修剪 → 阶段4 多轮扇区级重试，实时输出坏块分布热力图。"));
        ui.horizontal_wrapped(|ui| {
            ui.label(txt(loc("读取策略"), 13., t.muted));
            combo(
                ui,
                "rescue_prio",
                &mut self.storage.rescue_priority,
                &[
                    (ReadPriority::Sequential, "顺序优先"),
                    (ReadPriority::Reverse, "逆向优先"),
                    (ReadPriority::MetadataFirst, "头尾元数据优先"),
                    (ReadPriority::EdgeFirst, "坏区边缘优先"),
                ],
            );
            ui.checkbox(&mut self.storage.rescue_all_phases, loc("自动连续四阶段"));
            ui.label(txt(loc("扇区重试"), 13., t.muted));
            ui.add(DragValue::new(&mut self.storage.rescue_retries).range(1..=8).suffix(" 轮"));
        });
        ui.horizontal_wrapped(|ui| {
            if t.button(ui, Icon::Play, "新建四阶段救援", true).clicked()
                && let Some(path) = save_as("磁盘救援.srs")
            {
                self.storage.rescue = path.display().to_string();
                self.rescue_advanced(path, Action::New);
            }
            if t.btn(ui, "兼容单轮新建")
                && let Some(path) = save_as("磁盘救援.srs")
            {
                self.storage.rescue = path.display().to_string();
                self.rescue_pass(path, Action::New);
            }
        });
        ui.add_space(4.);
        t.line(ui);
        choose(ui, t, &mut self.storage.rescue, "选择已有的 .srs 救援记录");
        ui.horizontal_wrapped(|ui| {
            if t.btn(ui, "继续未读分段") {
                self.action(|app| {
                    let p = picked(&app.storage.rescue)?;
                    app.rescue_advanced(p, Action::Continue);
                    Ok(())
                })
            }
            if t.btn(ui, "重试缺失区域") {
                self.action(|app| {
                    let p = picked(&app.storage.rescue)?;
                    app.rescue_advanced(p, Action::Retry);
                    Ok(())
                })
            }
            if t.btn(ui, "查看进度与热力图") {
                self.action(|app| {
                    let p = picked(&app.storage.rescue)?;
                    app.job("读取救援热力图", move |m| {
                        let snap = Snapshot::open(&p, m)?;
                        let map = snap.heatmap(1024)?;
                        Ok(Outcome::RescueMap(map))
                    });
                    Ok(())
                })
            }
            if t.btn(ui, "导出坏块 JSON") {
                self.action(|app| {
                    let p = picked(&app.storage.rescue)?;
                    let d = app.require()?;
                    if let Some(out) = save_as("坏块热力图.json") {
                        app.job("导出坏块热力图", move |m| {
                            d.source.protect(&out)?;
                            let s = Snapshot::open(&p, m)?;
                            s.export_report_json(&out, 1024, m)?;
                            Ok(Outcome::Written(out, s.status().describe()))
                        })
                    }
                    Ok(())
                })
            }
            if t.btn(ui, "导出缺失 CSV") {
                self.action(|app| {
                    let p = picked(&app.storage.rescue)?;
                    let d = app.require()?;
                    if let Some(out) = save_as("缺失范围.csv") {
                        app.job("保存缺失范围", move |m| {
                            d.source.protect(&out)?;
                            let s = Snapshot::open(&p, m)?;
                            s.csv(&out, m)?;
                            Ok(Outcome::Written(out, s.status().describe()))
                        })
                    }
                    Ok(())
                })
            }
            if t.btn(ui, "打开救援镜像") {
                self.action(|app| {
                    let p = picked(&app.storage.rescue)?;
                    app.open(p, None, None);
                    Ok(())
                })
            }
        });
        if let Some(ref rep) = self.storage.rescue_report {
            ui.add_space(6.);
            t.line(ui);
            ui.horizontal_wrapped(|ui| {
                t.badge(ui, rep.current_phase.label(), t.accent, t.tint);
                t.pill(ui, format!("平均 {:.1} MiB/s", rep.speed_mib_s), t.green, t.mint);
                t.pill(ui, format!("耗时 {:.2} s", rep.elapsed_secs), t.info, t.info_bg);
            });
            for ph in &rep.phases {
                t.tip(
                    ui,
                    format!(
                        "{} · 处理 {} · 救回 {} · 剩余坏区 {} 处 · {:.1} MiB/s",
                        ph.label,
                        bytes(ph.bytes_processed),
                        bytes(ph.bytes_recovered),
                        ph.bad_regions_after,
                        ph.avg_mib_s
                    ),
                );
            }
        }
        if let Some(map) = self.inspect.rescue_map.clone() {
            ui.add_space(6.);
            self.draw_rescue_heatmap(ui, &map);
        }
        t.tip(ui,loc("请将 .srs 和同目录的 Strata-….parts 文件夹一起保存。续传需选中相同来源与范围。完成首轮后可直接打开 .srs，或克隆为单个 RAW。"));
        t.note(ui,loc("请存到另一块物理磁盘。重试会再次读取故障区域，设备有异响、持续断开或变慢时请停止。缺失区域仍有补零时，文件可能不完整。"));
        let _ = RescueOptions::default();
    }
    fn rescue_advanced(&mut self, path: PathBuf, stage: strata::rescue::Action) {
        self.action(|app| {
            let d = app.require()?;
            let span = app.storage.span(d.range(app.part)?, d.sector)?;
            let opt = strata::rescue::RescueOptions {
                priority: app.storage.rescue_priority,
                sector_retries: app.storage.rescue_retries,
                run_all_phases: app.storage.rescue_all_phases,
                ..Default::default()
            };
            app.job("四阶段坏盘抢救", move |m| {
                let rep = strata::rescue::run_advanced(&d, span, &path, stage, &opt, m)?;
                Ok(Outcome::Rescue(path, Box::new(rep)))
            });
            Ok(())
        })
    }
    fn rescue_pass(&mut self, path: PathBuf, stage: strata::rescue::Action) {
        self.action(|app| {
            let d = app.require()?;
            let span = app.storage.span(d.range(app.part)?, d.sector)?;
            let reverse = app.storage.reverse;
            app.job("断点克隆", move |m| {
                let stats = strata::rescue::run(&d, span, &path, stage, reverse, m)?;
                Ok(Outcome::Written(path, stats.describe()))
            });
            Ok(())
        })
    }
    pub(super) fn backup(&mut self, ui: &mut Ui) {
        let t = self.t;
        card(ui, t, 19, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, name) in [
                    "创建备份",
                    "还原与加载",
                    "克隆与扇区复制",
                    "校验与比对",
                    "断点克隆",
                    "文件时间点",
                ]
                .iter()
                .enumerate()
                {
                    if t.tab(ui, self.storage.tab == i, name) {
                        self.storage.tab = i
                    }
                }
            });
            t.line(ui);
            if self.storage.tab == 5 {
                self.history_ui(ui);
                return;
            }
            let Ok(d) = self.require() else {
                self.empty(ui);
                return;
            };
            let s = &mut self.storage;
            let backup = d
                .range(self.part)
                .ok()
                .and_then(|span| s.span(span, d.sector).ok());
            if s.tab != 1 {
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("相对起始 LBA"));
                    field(ui, &mut s.start, 99., "0");
                    ui.label(loc("扇区数"));
                    field(ui, &mut s.length, 131., "直到范围末尾");
                    if let Some(v) = &backup {
                        t.pill(ui, bytes(v.len), t.accent, t.tint)
                    }
                });
            }
            match s.tab {
                0 => {
                    let w = ui.available_width();
                    let cols = if w < 640. { 2. } else { 4. };
                    let cw = ((w - (cols - 1.) * 10.) / cols).max(138.);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(10., 8.);
                        for (i, (title, sub, tag)) in [
                            ("压缩备份 SDI", "1 MiB 分块压缩 · 跳过零块", "推荐"),
                            ("差异备份 SDI", "仅存变更块 · 依赖基准镜像", "增量"),
                            ("原始镜像 RAW", "逐字节无损副本 · 通用兼容", "兼容"),
                            ("按文件导出", "提取可见目录 · 不含删除项", "文件级"),
                        ]
                        .iter()
                        .enumerate()
                        {
                            let sel = s.method == i;
                            let (r, res) = ui.allocate_exact_size(vec2(cw, 66.), Sense::click());
                            let p = ui.painter();
                            p.rect_filled(r, 10, if sel { t.tint } else { t.low });
                            p.rect_stroke(
                                r,
                                10,
                                Stroke::new(
                                    if sel { 1.5_f32 } else { 0.9_f32 },
                                    if sel || res.hovered() { t.accent } else { t.border },
                                ),
                                StrokeKind::Inside,
                            );
                            clip(
                                p,
                                pos2(r.left() + 12., r.top() + 20.),
                                &loc(*title),
                                14.,
                                true,
                                if sel { t.accent } else { t.text },
                                r.width() - 62.,
                            );
                            let tb = Rect::from_min_size(
                                pos2(r.right() - 48., r.top() + 11.),
                                vec2(38., 18.),
                            );
                            p.rect_filled(tb, 4, if sel { t.card } else { t.surface2 });
                            label(
                                p,
                                tb.center(),
                                Align2::CENTER_CENTER,
                                loc(*tag),
                                bold(10.5),
                                if sel { t.accent } else { t.muted },
                            );
                            clip(
                                p,
                                pos2(r.left() + 12., r.bottom() - 19.),
                                &loc(*sub),
                                11.5,
                                false,
                                t.muted,
                                r.width() - 22.,
                            );
                            if res.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                s.method = i;
                            }
                        }
                    });
                    ui.add_space(4.);
                    match s.method{
                        0=>t.tip(ui,loc("写入盘序 SDI。按 1 MiB 分块压缩，跳过全零块，每块和完整数据均保留 SHA-256。")),
                        1=>{choose(ui,t,&mut s.base,"同容量的完整 SDI 或 RAW 基准镜像");t.tip(ui,loc("只保存发生变化的块。还原时需提供原来的完整备份，加载时会比对全部逻辑字节的摘要。"))}
                        2=>t.tip(ui,loc("逐字节保存所选范围，可使用其他软件直接读取。对读取不稳定的设备，请在克隆页选择错误处理。")),
                        _=>t.tip(ui,loc("按文件目录导出所选分区的当前文件。此模式不使用上方扇区范围，不保留引导结构或删除记录。"))
                    }
                    if s.method <= 1 {
                        use vault::Level;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(loc("压缩等级"));
                            for (lv, title) in [
                                (Level::Store, "不压缩"),
                                (Level::Fast, "快速"),
                                (Level::Balanced, "均衡"),
                                (Level::Dense, "高压缩"),
                            ] {
                                ui.radio_value(&mut s.quality, lv, loc(title));
                            }
                        });
                        let eligible = d.source.physical().is_none()
                            && backup.is_some_and(|zone| {
                                d.areas
                                    .iter()
                                    .any(|a| a.start == zone.start && a.bytes == zone.len)
                                    || (zone.start == 0 && zone.len == d.len && d.areas.is_empty())
                            });
                        if !eligible {
                            s.used_only = false;
                        }
                        ui.add_enabled(
                            eligible,
                            eframe::egui::Checkbox::new(
                                &mut s.used_only,
                                loc("仅备份已用簇与文件系统元数据（支持 FAT/exFAT/NTFS/ext2-4/Btrfs/XFS/HFS+/APFS/ReFS）"),
                            ),
                        );
                        if s.used_only {
                            t.note(ui,loc("已覆盖全 10 组硬盘文件系统（含 APFS/ReFS）智能已用块识别。还原后空闲簇为零；需保留已删除记录时请取消此项，按扇区完整备份。"));
                        }
                    }
                    if d.source.physical().is_some() {
                        t.note(ui,loc("请存到不同物理磁盘。直接读取活动卷可能跨越多次写入，重要备份请使用系统快照或离线镜像。"))
                    }
                    if t.button(ui, Icon::Save, "选择位置并开始", true).clicked() {
                        self.make_backup()
                    }
                }
                1 => {
                    choose(ui, t, &mut s.restore, "选择 SDI、SRS、RAW 或虚拟磁盘镜像");
                    choose(
                        ui,
                        t,
                        &mut s.base,
                        "仅差异备份需要，选择完整 SDI 或 RAW 基准",
                    );
                    ui.horizontal_wrapped(|ui| {
                        if t.primary(ui, "加载为独立来源") {
                            self.action(|app| {
                                let p = picked(&app.storage.restore)?;
                                let base = if app.storage.base.is_empty() {
                                    None
                                } else {
                                    Some(picked(&app.storage.base)?)
                                };
                                app.open(p, None, base);
                                Ok(())
                            })
                        }
                        if t.btn(ui, "解压为 RAW") {
                            self.action(|app| {
                                let p = picked(&app.storage.restore)?;
                                let base = if app.storage.base.is_empty() {
                                    None
                                } else {
                                    Some(picked(&app.storage.base)?)
                                };
                                if let Some(out) = save_as("还原镜像.img") {
                                    app.job("解压并校验", move |m| {
                                        let disk = Media::image(&p, None, base.as_deref(), m)?;
                                        let mut a = disk.source.sdi(m)?;
                                        let len = a.info.len;
                                        let hash = new_file(&out, |w| {
                                            let hash = pump(&mut a, 0, len, w, m, "还原完整数据")?;
                                            ensure!(
                                                hash == a.info.sha256
                                                    && hash == hash_range(w, 0, len, m)?,
                                                "回读校验失败"
                                            );
                                            Ok(hash)
                                        })?;
                                        Ok(Outcome::Written(
                                            out,
                                            format!("已解压并校验\nSHA-256  {hash}"),
                                        ))
                                    })
                                }
                                Ok(())
                            })
                        }
                        if t.btn(ui, "还原到所选范围的副本") {
                            self.action(|app| {
                                let s = d.range(app.part)?;
                                let f = Stamp::capture(picked(&app.storage.restore)?)?;
                                let base = if app.storage.base.trim().is_empty() {
                                    None
                                } else {
                                    Some(Stamp::capture(picked(&app.storage.base)?)?)
                                };
                                app.queue_op(Edit::RestoreImage(s, f, base));
                                Ok(())
                            })
                        }
                    });
                    t.tip(ui,loc("选择与目标逻辑长度一致的镜像，可直接还原到工作副本。SDI 支持压缩和差异备份。SRS 需完整且无缺失，解压为 RAW 适用于 SDI。"));
                }
                2 => {
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut s.reverse, loc("按块逆序"));
                        ui.checkbox(&mut s.skip, loc("跳过读错并补零"));
                        ui.checkbox(&mut s.verify, loc("回读验证"));
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("复制块"));
                        combo(
                            ui,
                            "block",
                            &mut s.block,
                            &[
                                (64, "64 KiB"),
                                (256, "256 KiB"),
                                (1024, "1 MiB"),
                                (4096, "4 MiB"),
                            ],
                        );
                        if s.skip {
                            ui.label(loc("失败后重试"));
                            combo(
                                ui,
                                "retry",
                                &mut s.retries,
                                &[(0, "不重试"), (1, "1 次"), (2, "2 次"), (3, "3 次")],
                            );
                        }
                    });
                    t.tip(ui,loc("逐扇区克隆保留空闲区和潜在删除数据。按分配位图克隆仅限静态卷镜像，会跳过空闲簇。"));
                    if s.skip {
                        t.note(ui,loc("失败块会细分到逻辑扇区后再决定补零。回读校验只确认写入结果，读错内容仍然缺失。"))
                    }
                    ui.horizontal_wrapped(|ui| {
                        if t.primary(ui, "逐扇区克隆到 RAW") {
                            self.clone_data(false)
                        }
                        if t.btn(ui, "按分配位图克隆") {
                            self.clone_data(true)
                        }
                        if t.btn(ui, "转换为虚拟盘") {
                            self.storage.virtual_tab = 1;
                            self.go(Page::Virtual)
                        }
                        if t.btn(ui, "断点克隆") {
                            self.storage.tab = 4
                        }
                    });
                    t.line(ui);
                    t.section(ui, "异容智能整盘克隆（扩容 / 缩容自适应）");
                    t.tip(ui, loc("将整盘静态镜像智能克隆到更大或可容纳的更小目标镜像，自动重算并迁移 GPT 盘尾备份表与 CRC32，逐分区校验 SHA-256。"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("目标总容量 MiB"));
                        field(ui, &mut self.storage.clone_target_mib, 120., "如 512");
                        ui.checkbox(&mut self.storage.clone_allocated, loc("仅复制已用簇"));
                        if t.button(ui, Icon::Copy, "开始异容智能克隆", false).clicked() {
                            self.action(|app| {
                                let disk = app.require()?;
                                let target_bytes = mib(&app.storage.clone_target_mib)?;
                                let opt = strata::smart::SmartCloneOptions {
                                    target_bytes,
                                    allocated_only: app.storage.clone_allocated,
                                    expand_gpt_usable: true,
                                    compact_partitions: true,
                                    verify: true,
                                };
                                if let Some(out) = save_as("异容智能克隆.img") {
                                    app.job("异容智能整盘克隆", move |m| {
                                        let rep = strata::smart::smart_clone_disk(&disk, &out, &opt, m)?;
                                        Ok(Outcome::Written(
                                            out,
                                            format!(
                                                "{} · 源 {} → 目标 {} · 已复制 {} ({} 个分区)",
                                                rep.plan.mode.label(),
                                                bytes(rep.plan.source_bytes),
                                                bytes(rep.plan.target_bytes),
                                                bytes(rep.copied_bytes),
                                                rep.plan.partitions.len()
                                            ),
                                        ))
                                    });
                                }
                                Ok(())
                            });
                        }
                    });
                }
                4 => self.rescue_ui(ui),
                _ => {
                    choose(ui, t, &mut s.compare, "要比对的等长 RAW 文件");
                    ui.horizontal_wrapped(|ui| {
                        if t.primary(ui, "计算 SHA-256") {
                            self.action(|app| {
                                let span = app.storage.span(d.range(app.part)?, d.sector)?;
                                let disk = d.clone();
                                app.job("计算 SHA-256", move |m| {
                                    let mut r = disk.source.open(m)?;
                                    let hash = hash_range(&mut r, span.start, span.len, m)?;
                                    Ok(Outcome::Note(format!(
                                        "{}  ·  SHA-256\n{hash}",
                                        bytes(span.len)
                                    )))
                                });
                                Ok(())
                            })
                        }
                        if t.btn(ui, "逐字节比对") {
                            self.action(|app| {
                                let span = app.storage.span(d.range(app.part)?, d.sector)?;
                                let disk = d.clone();
                                let p = picked(&app.storage.compare)?;
                                app.job("逐字节比对", move |m| {
                                    let mut other = regular(&p)?;
                                    ensure!(
                                        other.metadata()?.len() == span.len,
                                        "对比文件长度与所选数据不匹配"
                                    );
                                    let mut src = disk.source.open(m)?;
                                    let start = Instant::now();
                                    let mut report = scan::compare(&mut src, &mut other, span, m)?;
                                    report.elapsed = start.elapsed().as_secs_f64();
                                    Ok(Outcome::Check(report, disk.sector, None))
                                });
                                Ok(())
                            })
                        }
                        if matches!(d.source, Source::Archive { .. }) && t.btn(ui, "校验整份 SDI")
                        {
                            let disk = d.clone();
                            self.job("校验 SDI", move |m| {
                                Ok(Outcome::Note(format!(
                                    "整卷校验通过\nSHA-256  {}",
                                    disk.source.sdi(m)?.verify(m)?
                                )))
                            })
                        }
                    });
                    t.tip(
                        ui,
                        loc("完整哈希可在任务记录中查看和复制。逐字节比对会列出差异位置。"),
                    )
                }
            }
        });
        if matches!(self.storage.tab, 2 | 3) && self.inspect.report.is_some() {
            ui.add_space(6.);
            self.report_ui(ui)
        }
        if self.storage.tab == 1 {
            self.queue_ui(ui)
        }
    }
    fn make_backup(&mut self) {
        self.action(|app| {
            let disk = app.require()?;
            let method = app.storage.method;
            let area = disk.range(app.part)?;
            if method == 3 {
                if let Some(parent) = rfd::FileDialog::new().pick_folder() {
                    app.job("按文件备份", move |m| {
                        let l = Listing::scan(&disk, area, false, false, 500000, m)?;
                        ensure!(
                            l.warnings.is_empty(),
                            "文件清单存在警告，请在文件浏览页核对此分区"
                        );
                        let set=(0..l.rows.len()).collect::<Vec<_>>();
                        let result = l.batch(&disk, &set, &parent, m)?;
                        ensure!(
                            result.failed == 0 && !result.cancelled,
                            "任务未全部完成。已保存 {} 个文件、{} 个文件夹，失败 {} 项，已保存至 {}\n{}",
                            result.saved,
                            result.directories,
                            result.failed,
                            result.root.display(),
                            result.errors.join("\n")
                        );
                        Ok(Outcome::Written(
                            result.root,
                            format!("共 {} 个文件、{} 个文件夹  ·  {}", result.saved,result.directories, bytes(result.bytes)),
                        ))
                    });
                }
                return Ok(());
            }
            let span = app.storage.span(area, disk.sector)?;
            let base = if method == 1 {
                Some(Stamp::capture(picked(&app.storage.base)?)?)
            } else {
                None
            };
            let Some(p) = save_as(if method == 2 {
                "备份.img"
            } else {
                "备份.sdi"
            }) else {
                return Ok(());
            };
            let opt = vault::Settings {
                base,
                allocated: app.storage.used_only,
                level: app.storage.quality,
            };
            app.job("创建备份", move |m| {
                let text = if method == 2 {
                    disk.source.protect(&p)?;
                    let mut src = disk.source.open(m)?;
                    new_file(&p, |out| {
                        let hash = pump(&mut src, span.start, span.len, out, m, "复制所选范围")?;
                        ensure!(hash == hash_range(out, 0, span.len, m)?, "副本回读不一致");
                        Ok(format!("已回读校验 {}\nSHA-256  {hash}", bytes(span.len)))
                    })?
                } else {
                    let (info, skipped) = vault::create(&disk, &span, &p, &opt, m)?;
                    format!(
                        "备份校验通过  {} → {}\n引用 {} 块  ·  跳过空闲簇 {}\nSHA-256  {}",
                        bytes(info.len),
                        bytes(info.saved),
                        info.inherited,
                        bytes(skipped),
                        info.sha256
                    )
                };
                Ok(Outcome::Written(p, text))
            });
            Ok(())
        })
    }
    fn clone_data(&mut self, smart: bool) {
        self.action(|app| {
            let d = app.require()?;
            let s = &app.storage;
            let span = s.span(d.range(app.part)?, d.sector)?;
            let opt = scan::Options {
                sector: d.sector,
                reverse: s.reverse,
                skip: s.skip,
                retries: s.retries,
                verify: s.verify,
                block: s.block as usize * 1024,
            };
            if let Some(p) = save_as("克隆.img") {
                app.job(
                    if smart {
                        "克隆已分配区间"
                    } else {
                        "逐扇区克隆"
                    },
                    move |m| {
                        if smart {
                            return Ok(Outcome::Written(
                                p.clone(),
                                strata::smart::allocated(&d, &span, &p, opt.verify, m)?,
                            ));
                        }
                        d.source.protect(&p)?;
                        let mut src = d.source.open(m)?;
                        let result =
                            new_file(&p, |out| scan::walk(&mut src, span, Some(out), &opt, m))?;
                        if result.failed > 0 {
                            let map = p.with_extension("img.read-errors.csv");
                            if !map.exists() {
                                let _ = save(&map, result.csv(d.sector).as_bytes());
                            }
                        }
                        Ok(Outcome::Check(result, d.sector, Some(p)))
                    },
                );
            }
            Ok(())
        })
    }
    pub(super) fn virtual_disks(&mut self, ui: &mut Ui) {
        let t = self.t;
        card(ui, t, 18, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, name) in [
                    "新建镜像",
                    "格式转换",
                    "虚拟 RAID",
                    "LVM 与动态卷",
                    "指定扇区",
                    "差分链",
                    "分片 VMDK",
                    "镜像共享",
                    "存储池",
                ]
                .iter()
                .enumerate()
                {
                    if t.tab(ui, self.storage.virtual_tab == i, name) {
                        self.storage.virtual_tab = i
                    }
                }
            });
            t.line(ui);
            match self.storage.virtual_tab {
                0 => {
                    let f = &mut self.storage;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("容器格式"));
                        format_ui(ui, &mut f.create_fmt);
                        ui.label(loc("容量"));
                        field(ui, &mut f.len, 100., "整数");
                        combo(
                            ui,
                            "unit",
                            &mut f.unit,
                            &[(1 << 20, "MiB"), (1 << 30, "GiB"), (1 << 40, "TiB")],
                        );
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("逻辑扇区"));
                        combo(ui, "ss", &mut f.sector, &[(512, "512 B"), (4096, "4096 B")]);
                        if f.create_fmt == Format::Raw {
                            ui.label(loc("分区表"));
                            combo(
                                ui,
                                "scheme",
                                &mut f.scheme,
                                &[(0, "留空"), (1, "GPT"), (2, "MBR")],
                            );
                            ui.checkbox(&mut f.sparse_raw,loc("稀疏镜像"))
                                .on_hover_text(loc("仅用于新建 RAW 文件。写入时才逐步占用空间，普通复制可能占用完整容量。"));
                        }
                    });
                    if f.create_fmt == Format::Raw && f.scheme > 0 {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(loc("分区数"));
                            field(ui, &mut f.parts, 75., "1");
                            ui.label(loc("文件系统"));
                            manager::fs_combo(ui, &mut f.fs, true);
                        });
                        t.tip(
                            ui,
                            loc("自动以 1 MiB 对齐均分。也可以选择仅分区，打开后分别格式化。"),
                        )
                    } else {
                        t.tip(ui,loc("新建空白容器。也可以先创建已分区的 RAW 镜像，再用格式转换保留其中的逻辑数据。"))
                    }
                    if f.create_fmt == Format::Raw && f.sparse_raw {
                        t.tip(ui,loc("按需占用空间。仅限支持稀疏文件的目标卷。不要按当前占用量估算复制或还原所需空间。"));
                    }
                    ui.add_space(5.);
                    ui.horizontal_wrapped(|ui| {
                        if t.button(ui, Icon::Add, "创建并打开", true).clicked() {
                            self.action(|app| {
                                let st = &app.storage;
                                let len = quantity(&st.len)?
                                    .checked_mul(st.unit)
                                    .context("目标容量过大")?;
                                let fmt = st.create_fmt;
                                let sparse = st.sparse_raw;
                                let ss = st.sector;
                                let scheme = match st.scheme {
                                    1 => Scheme::Gpt,
                                    2 => Scheme::Mbr,
                                    _ => Scheme::Raw,
                                };
                                let fs = manager::FS.get(st.fs).copied().unwrap_or("");
                                let n = if scheme == Scheme::Raw || fmt != Format::Raw {
                                    0
                                } else {
                                    num(&st.parts)?
                                };
                                if let Some(p) = save_as(&format!("新建磁盘.{}", fmt.extension()))
                                {
                                    app.job("新建镜像", move |m| {
                                        if fmt == Format::Raw {
                                            edit::create_raw(
                                                &p,
                                                len,
                                                ss,
                                                (scheme, n, fs),
                                                sparse,
                                                m,
                                            )?
                                        } else {
                                            let name = small_name(&p);
                                            m.begin("创建虚拟磁盘", len, true);
                                            new_file(&p, |w| {
                                                vdisk::create_with_sector(
                                                    w,
                                                    len,
                                                    fmt,
                                                    &name,
                                                    ss,
                                                    |a, b| m.progress(a, b),
                                                )?;
                                                m.check()
                                            })?
                                        }
                                        Ok(Outcome::Open(Media::image(
                                            &p,
                                            (fmt == Format::Raw).then_some(ss),
                                            None,
                                            m,
                                        )?))
                                    })
                                }
                                Ok(())
                            })
                        }
                        if t.btn(ui, "创建练习镜像") {
                            self.demo()
                        }
                    });
                }
                1 => {
                    self.common(ui);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("输出格式"));
                        format_ui(ui, &mut self.storage.fmt);
                        if t.primary(ui, "转换到新文件") {
                            self.action(|app| {
                                let d = app.require()?;
                                let fmt = app.storage.fmt;
                                if let Some(p) = save_as(&format!("转换.{}", fmt.extension())) {
                                    app.job("转换并核对数据", move |m| {
                                        media::convert(&d, &p, fmt, m)?;
                                        let media = Media::image(
                                            &p,
                                            (fmt == Format::Raw).then_some(d.sector),
                                            None,
                                            m,
                                        )?;
                                        ensure!(
                                            media.len == d.len,
                                            "输出容量不一致，已保留新文件供检查"
                                        );
                                        if d.source.physical().is_none() {
                                            let expected =
                                                hash_range(&mut d.source.open(m)?, 0, d.len, m)?;
                                            let got = hash_range(
                                                &mut media.source.open(m)?,
                                                0,
                                                d.len,
                                                m,
                                            )?;
                                            ensure!(
                                                expected == got,
                                                "转换前后逻辑内容不同，请检查新文件"
                                            );
                                        }
                                        Ok(Outcome::Open(media))
                                    })
                                }
                                Ok(())
                            })
                        }
                    });
                    t.tip(ui,loc("转换范围是整个选中来源。镜像输入还会校验逻辑内容哈希。4Kn 镜像请选择 VHDX 或 RAW。"));
                    t.tip(
                        ui,
                        loc("原始磁盘转换是逐块复制。迁移操作系统还需要检查引导方式和存储驱动。"),
                    );
                    if self.current().is_some_and(|d| {
                        !matches!(
                            d.source,
                            Source::Physical(_)
                                | Source::Archive { .. }
                                | Source::Recovery { .. }
                                | Source::Shared(_)
                        )
                    }) {
                        t.line(ui);
                        t.section(ui, "回收零块与扩展容量");
                        t.tip(ui,loc("将逻辑内容写入新容器，跳过全零块并回读比对。扩容只在尾部补零，GPT 备份位置和分区大小可随后在分区管理中调整。"));
                        ui.horizontal_wrapped(|ui| {
                            ui.label(loc("目标容量 MiB"));
                            field(ui, &mut self.storage.grow, 142., "留空保持原容量");
                            if self.storage.fmt == Format::Qcow2 {
                                ui.checkbox(
                                    &mut self.storage.compress,
                                    loc("DEFLATE 无损压缩（原容量）"),
                                );
                            }
                            if t.btn(ui, "按上方格式重建") {
                                self.action(|app| {
                                    let d = app.require()?;
                                    let fmt = app.storage.fmt;
                                    let len = opt_mib(&app.storage.grow, d.len)?;
                                    let compress = fmt == Format::Qcow2 && app.storage.compress;
                                    if let Some(p) = save_as(&format!("重建.{}", fmt.extension()))
                                    {
                                        app.job("重建虚拟磁盘", move |m| {
                                            media::grow(&d, &p, fmt, len, compress, m)?;
                                            Ok(Outcome::Open(Media::image(
                                                &p,
                                                (fmt == Format::Raw).then_some(d.sector),
                                                None,
                                                m,
                                            )?))
                                        });
                                    }
                                    Ok(())
                                })
                            }
                        });
                    }
                }
                2 | 3 => self.members(ui, self.storage.virtual_tab == 2),
                5 => self.chain(ui, false),
                6 => self.chain(ui, true),
                7 => self.network_ui(ui),
                8 => self.pool_ui(ui),
                _ => {
                    t.tip(ui,loc("用于没有容器头的 RAW / DD 文件。手动选择会把输入视为原始扇区，不展开容器。"));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("逻辑扇区"));
                        combo(
                            ui,
                            "raw_sector",
                            &mut self.storage.raw,
                            &[(512, "512 B"), (4096, "4096 B")],
                        );
                        if t.primary(ui, "指定 RAW 打开")
                            && let Some(p) = file_pick()
                        {
                            self.open(p, Some(self.storage.raw), None)
                        }
                    });
                }
            }
        });
    }
    fn chain(&mut self, ui: &mut Ui, parts: bool) {
        let t = self.t;
        if parts {
            t.section(ui, "从 VMDK 描述符读取分片顺序");
            t.tip(
                ui,
                loc(
                    "文件名只用作提示，请逐项指定本机文件。ZERO 段不需要文件。多片差分卷暂未接入。",
                ),
            );
            ui.horizontal_wrapped(|ui| {
                if t.btn(ui, "选择 VMDK 描述符")
                    && let Some(p) = file_pick()
                {
                    self.job("解析 VMDK 分片", move |_| {
                        let file = Stamp::capture(p)?;
                        let entries = vdisk::vmdk_parts(file.open()?)?;
                        Ok(Outcome::Parts(file, entries))
                    })
                }
                if let Some((file, _)) = &self.storage.descriptor {
                    ui.label(txt(file.name(), 13., t.muted));
                }
            });
            if let Some((_, entries)) = &self.storage.descriptor {
                let mut i = 0;
                ScrollArea::vertical()
                    .max_height(300.)
                    .id_salt("parts")
                    .show(ui, |ui| {
                        for (n, v) in entries.iter().enumerate() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(strong(
                                    format!("{:02}   {}   {}", n + 1, v.kind, bytes(v.len)),
                                    13.,
                                    t.text,
                                ));
                                if v.needs_file() {
                                    let slot = &mut self.storage.links[i];
                                    if t.btn(ui, "选择分片")
                                        && let Some(p) = rfd::FileDialog::new().pick_file()
                                    {
                                        *slot = Some(p)
                                    }
                                    ui.label(txt(&v.hint, 13., t.muted));
                                    if let Some(p) = slot {
                                        ui.label(txt(small_name(p), 13., t.green))
                                            .on_hover_text(path_str(p));
                                    }
                                    i += 1;
                                }
                            });
                        }
                    });
                if t.primary(ui, "打开组合磁盘") {
                    self.action(|app| {
                        let descriptor = app.storage.descriptor.as_ref().unwrap().0.clone();
                        let list = app
                            .storage
                            .links
                            .iter()
                            .cloned()
                            .collect::<Option<Vec<_>>>()
                            .context("请先选择所有数据分片")?;
                        app.job("加载多片 VMDK", move |m| {
                            let parts = list
                                .iter()
                                .map(Stamp::capture)
                                .collect::<Result<Vec<_>>>()?;
                            Ok(Outcome::Open(Media::load(
                                Source::Parts { descriptor, parts },
                                m,
                            )?))
                        });
                        Ok(())
                    })
                }
            }
        } else {
            t.section(ui, "从基准盘到最新子盘");
            t.tip(ui,loc("第 1 项是完整基准盘，其后按父子关系逐层添加，最后一项是要读取的版本。只读取明确选择的文件。"));
            t.note(ui,loc("QCOW2 不总是记录可核对的父盘身份。请先确认基准盘版本，选错可能得到表面正常但内容错误的卷。"));
            let chain = &mut self.storage.chain;
            ui.horizontal_wrapped(|ui| {
                if t.button(
                    ui,
                    Icon::Add,
                    if chain.is_empty() {
                        "选择基准盘"
                    } else {
                        "添加子盘"
                    },
                    false,
                )
                .clicked()
                    && chain.len() < 16
                    && let Some(p) = file_pick()
                {
                    chain.push(p)
                }
                if t.btn(ui, "清空") {
                    chain.clear();
                    self.storage.container_info = None;
                    self.storage.chain_notes.clear();
                }
            });
            let mut change = None;
            for (i, p) in self.storage.chain.iter().enumerate() {
                ui.horizontal(|ui| {
                    t.pill(ui, format!("{:02}", i + 1), t.accent, t.tint);
                    let name = elide(
                        ui.painter(),
                        &small_name(p),
                        &font(14.),
                        ui.available_width() - 198.,
                    );
                    ui.label(txt(name, 14., t.text)).on_hover_text(path_str(p));
                    right(ui, |ui| {
                        if t.mini(ui, Icon::Close, "移除") {
                            change = Some((i, i))
                        }
                        if i > 0 && t.btn(ui, "上移") {
                            change = Some((i, i - 1))
                        }
                        if i + 1 < self.storage.chain.len() && t.btn(ui, "下移") {
                            change = Some((i, i + 1))
                        }
                    });
                });
            }
            if let Some((i, j)) = change {
                if i == j {
                    self.storage.chain.remove(i);
                } else {
                    self.storage.chain.swap(i, j)
                }
            }
            let chain_len = self.storage.chain.len();
            if chain_len >= 1 {
                ui.horizontal_wrapped(|ui| {
                    if t.btn(ui, "检查首个容器与快照") {
                        let first = self.storage.chain[0].clone();
                        self.job("检查虚拟磁盘元数据", move |_| {
                            let mut f = Stamp::capture(first)?.open()?;
                            Ok(Outcome::ContainerInfo(vdisk::inspect_file(&mut f)?))
                        });
                    }
                    if chain_len >= 2 && t.btn(ui, "自动按 UUID 排序") {
                        let list = self.storage.chain.clone();
                        self.job("自动解析差分链顺序", move |_| {
                            let mut cands = Vec::with_capacity(list.len());
                            for p in &list {
                                cands.push((small_name(p), Stamp::capture(p)?.open()?));
                            }
                            let (resolved, _disk) = vdisk::resolve_chain(cands)?;
                            let ordered: Vec<PathBuf> = resolved
                                .ordered
                                .iter()
                                .map(|n| list[n.input_index].clone())
                                .collect();
                            Ok(Outcome::ChainOrdered(ordered, resolved))
                        });
                    }
                    if chain_len >= 2 && t.btn(ui, "展平为独立镜像")
                        && let Some(out) = save_as(&format!("展平.{}", self.storage.fmt.extension()))
                    {
                        let list = self.storage.chain.clone();
                        let fmt = self.storage.fmt;
                        self.job("展平合并差分链", move |m| {
                            let mut cands = Vec::with_capacity(list.len());
                            for p in &list {
                                cands.push((small_name(p), Stamp::capture(p)?.open()?));
                            }
                            let name = small_name(&out);
                            let rep = new_file(&out, |w| {
                                Ok(vdisk::flatten_chain(cands, w, fmt, &name, |a, b| m.progress(a, b))?)
                            })?;
                            Ok(Outcome::Written(
                                out,
                                format!(
                                    "已合并 {} 层 → {}（逻辑容量 {}）",
                                    rep.source_layers,
                                    rep.output_format,
                                    bytes(rep.virtual_size)
                                ),
                            ))
                        });
                    }
                    if chain_len >= 2 && t.primary(ui, "加载差分链") {
                        let list = self.storage.chain.clone();
                        self.job("加载差分链", move |m| {
                            let files = list
                                .iter()
                                .map(Stamp::capture)
                                .collect::<Result<Vec<_>>>()?;
                            ensure!(
                                files.iter().map(|s| &s.path).collect::<BTreeSet<_>>().len() == files.len(),
                                "同一文件重复出现在差分链中"
                            );
                            Ok(Outcome::Open(Media::load(Source::Chain(files), m)?))
                        })
                    }
                });
            }
            for w in &self.storage.chain_notes {
                t.tip(ui, format!("提示：{w}"));
            }
            if let Some(ref info) = self.storage.container_info {
                ui.add_space(4.);
                Frame::new()
                    .fill(t.low)
                    .corner_radius(8)
                    .stroke(Stroke::new(0.85_f32, t.border))
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            t.badge(ui, info.format.to_string(), t.accent, t.tint);
                            if info.is_differencing {
                                t.badge(ui, "差分盘", t.alert, t.warm);
                            } else {
                                t.badge(ui, "独立基准盘", t.green, t.mint);
                            }
                            t.tip(
                                ui,
                                format!(
                                    "逻辑 {} · 物理 {} · {} B 扇区",
                                    bytes(info.virtual_size),
                                    bytes(info.physical_size),
                                    info.sector_size
                                ),
                            );
                        });
                        if let Some(sid) = &info.self_id {
                            t.tip(ui, format!("自身 ID: {sid}"));
                        }
                        if let Some(pid) = &info.parent_id {
                            t.tip(ui, format!("父盘 ID: {pid}"));
                        }
                        if !info.snapshots.is_empty() {
                            ui.label(strong(format!("内置快照（{} 个）", info.snapshots.len()), 13., t.text));
                            for s in &info.snapshots {
                                t.tip(ui, format!("• [{}] {} · VM 状态 {}", s.id, s.name, bytes(s.vm_state_size)));
                            }
                        }
                    });
            }
        }
    }
    fn raid_analysis(&mut self, guess: bool) {
        self.action(|app| {
            let st = &app.storage;
            let files = st.stamps(true)?;
            ensure!(
                files.iter().all(Option::is_some),
                "请补全所有成员再校验或推测盘序"
            );
            let level = st.level;
            let offset = quantity(&st.offset)?;
            let delay = num(&st.delay)?;
            let stripe = if guess { 0 } else { st.stripe_bytes()? };
            app.job(
                if guess {
                    "采样阵列候选"
                } else {
                    "核对阵列冗余"
                },
                move |m| {
                    let mut disks = files
                        .into_iter()
                        .flatten()
                        .map(|s| Ok(Some(vdisk::Disk::from_file(s.open()?)?)))
                        .collect::<Result<Vec<_>>>()?;
                    if guess {
                        m.begin("按文件系统与校验信息排序", 0, false);
                        Ok(Outcome::Guesses(vdisk::guess_raid(
                            &mut disks,
                            level,
                            offset,
                            delay,
                            |x, y| m.progress(x, y),
                        )?))
                    } else {
                        m.begin("验证镜像或冗余校验", 0, true);
                        let a = vdisk::verify_raid(
                            &mut disks,
                            level,
                            stripe,
                            offset,
                            delay,
                            |x, y| m.progress(x, y),
                        )?;
                        Ok(Outcome::RaidAudit(format!(
                            "{}   ·   已核对 {}\n共 {} 行，差异 {} 行\n{}\n{}",
                            level,
                            bytes(a.checked_bytes),
                            a.rows,
                            a.mismatched_rows,
                            a.first_mismatch
                                .map(|p| format!(
                                    "首个不一致行位于成员偏移 {p} B。此信息无法单独判断故障盘。"
                                ))
                                .unwrap_or_else(|| "所选范围未发现冗余冲突。".to_owned()),
                            a.detail
                        )))
                    }
                },
            );
            Ok(())
        })
    }
    fn members(&mut self, ui: &mut Ui, raid: bool) {
        let t = self.t;
        let st = &mut self.storage;
        ui.horizontal_wrapped(|ui| {
            if t.button(ui, Icon::Add, "选择成员镜像", false).clicked()
                && let Some(paths) = rfd::FileDialog::new().pick_files()
            {
                st.members.extend(paths.into_iter().map(Some));
                st.changed()
            }
            if raid && t.btn(ui, "添加缺盘位") {
                st.members.push(None);
                st.changed()
            }
            if t.btn(ui, "清空") {
                st.members.clear();
                st.changed()
            }
        });
        let mut op = None;
        ScrollArea::vertical()
            .id_salt("raid_members")
            .max_height(204.)
            .show(ui, |ui| {
                for (i, member) in st.members.iter().enumerate() {
                    ui.horizontal(|ui| {
                        t.pill(ui, format!("{:02}", i + 1), t.accent, t.tint);
                        let name = member
                            .as_deref()
                            .map(path_str)
                            .unwrap_or_else(|| "缺失成员".into());
                        ui.label(txt(
                            elide(ui.painter(), &name, &font(13.), ui.available_width() - 170.),
                            13.,
                            if member.is_none() { t.alert } else { t.text },
                        ))
                        .on_hover_text(name);
                        right(ui, |ui| {
                            if t.mini(ui, Icon::Close, "移除") {
                                op = Some((i, 0))
                            }
                            if i + 1 < st.members.len() && t.btn(ui, "下移") {
                                op = Some((i, 1))
                            }
                            if i > 0 && t.btn(ui, "上移") {
                                op = Some((i, -1))
                            }
                        });
                    });
                }
            });
        if let Some((i, move_by)) = op {
            if move_by == 0 {
                st.members.remove(i);
            } else {
                st.members.swap(i, i.checked_add_signed(move_by).unwrap());
            }
            st.changed()
        }
        if raid {
            let old = (st.level, st.offset.clone(), st.delay.clone());
            t.tip(
                ui,
                loc("手动组建请按槽位排列成员，包括缺盘位置。识别 Linux md 时由元数据决定顺序。"),
            );
            ui.horizontal_wrapped(|ui| {
                ComboBox::from_id_salt("raid_level")
                    .width(200.)
                    .selected_text(st.level.to_string())
                    .show_ui(ui, |ui| {
                        for level in RaidLevel::ALL {
                            ui.selectable_value(&mut st.level, level, level.to_string());
                        }
                    });
                ui.label(loc("条带 KiB"));
                field(ui, &mut st.stripe, 72., "64");
                ui.label(loc("偏移 B"));
                field(ui, &mut st.offset, 103., "0");
            });
            ui.horizontal_wrapped(|ui| {
                ui.label(loc("轮转延迟"));
                field(ui, &mut st.delay, 62., "1");
                ui.checkbox(&mut st.rebuild, loc("重构首个缺失成员的数据区"));
            });
            if old != (st.level, st.offset.clone(), st.delay.clone()) {
                st.guesses.clear()
            }
            if let Some(md) = &st.md {
                t.tip(
                    ui,
                    format!(
                        "{}   {}   ·   槽位顺序 {}",
                        md.name,
                        md.level,
                        md.order
                            .iter()
                            .map(|v| v
                                .map(|i| (i + 1).to_string())
                                .unwrap_or_else(|| "缺".into()))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
                if !md.warning.is_empty() {
                    t.note(ui, &md.warning)
                }
            }
            ui.horizontal_wrapped(|ui| {
                if t.primary(ui, "按当前顺序组建") {
                    self.action(|app| {
                        let f = &app.storage;
                        let files = f.stamps(true)?;
                        let rebuild = if f.rebuild {
                            Some(
                                files
                                    .iter()
                                    .position(|v| v.is_none())
                                    .context("请先标出缺失盘")?,
                            )
                        } else {
                            None
                        };
                        let spec = media::Members {
                            files,
                            level: f.level,
                            stripe: f.stripe_bytes()?,
                            offset: quantity(&f.offset)?,
                            delay: num(&f.delay)?,
                            rebuild,
                        };
                        app.job("组建虚拟阵列", move |m| {
                            Ok(Outcome::Open(Media::load(Source::Raid(spec), m)?))
                        });
                        Ok(())
                    })
                }
                if t.btn(ui, "识别 Linux md") {
                    self.action(|app| {
                        let v = app.storage.files()?;
                        app.job("解析 Linux md", move |_| {
                            Ok(Outcome::Md(vdisk::detect_md(&mut media::pvs(&v)?)?))
                        });
                        Ok(())
                    })
                }
                if self.storage.md.is_some() && t.btn(ui, "按元数据打开") {
                    self.action(|app| {
                        let v = app.storage.files()?;
                        app.job("加载 Linux md", move |m| {
                            Ok(Outcome::Open(Media::load(Source::Md(v), m)?))
                        });
                        Ok(())
                    })
                }
            });
            t.line(ui);
            ui.horizontal_wrapped(|ui| {
                if t.btn(ui, "跨级别自动识别 (RAID 0/1/5/6/10)") {
                    self.action(|app| {
                        let st = &app.storage;
                        let files = st.stamps(true)?;
                        let offset = quantity(&st.offset)?;
                        let delay = num(&st.delay)?;
                        app.job("跨级别自动识别 RAID", move |m| {
                            let mut disks = files
                                .into_iter()
                                .map(|opt| {
                                    opt.map(|s| Ok::<_, anyhow::Error>(vdisk::Disk::from_file(s.open()?)?))
                                        .transpose()
                                })
                                .collect::<Result<Vec<_>>>()?;
                            m.begin("扫描 RAID 0/1/5/6/10 盘序与条带", 0, false);
                            Ok(Outcome::AutoRaid(vdisk::auto_detect_raid(
                                &mut disks,
                                offset,
                                delay,
                                |x, y| m.progress(x, y),
                            )?))
                        });
                        Ok(())
                    });
                }
                if t.btn(ui, "推测当前级别盘序与条带") {
                    self.raid_analysis(true)
                }
                if t.btn(ui, "镜像 / 校验一致性") {
                    self.raid_analysis(false)
                }
                t.tip(ui, loc("支持 2–6 盘完整阵列及 3–6 盘单缺盘降级 RAID 5 自动识别。"));
            });
            if !self.storage.auto_guesses.is_empty() {
                let mut pick_auto = None;
                for (i, g) in self.storage.auto_guesses.iter().take(6).enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        t.badge(ui, format!("{} · {} 分", g.level, g.score), t.green, t.mint);
                        ui.label(txt(
                            format!(
                                "盘序 {} · 条带 {} · 校验 {}/{}",
                                g.order
                                    .iter()
                                    .map(|n| n.map(|v| (v + 1).to_string()).unwrap_or_else(|| "缺".into()))
                                    .collect::<Vec<_>>()
                                    .join(" → "),
                                if g.stripe_bytes == 0 {
                                    "镜像".into()
                                } else {
                                    bytes(g.stripe_bytes)
                                },
                                g.parity_matches,
                                g.parity_samples
                            ),
                            13.,
                            t.text,
                        ));
                        if t.btn(ui, "应用此方案") {
                            pick_auto = Some(i);
                        }
                    });
                    t.tip(ui, &g.evidence);
                }
                if let Some(i) = pick_auto {
                    let g = &self.storage.auto_guesses[i];
                    self.storage.level = g.level;
                    if g.stripe_bytes > 0 {
                        self.storage.stripe = if g.stripe_bytes == 512 {
                            "0.5".into()
                        } else {
                            (g.stripe_bytes / 1024).to_string()
                        };
                    }
                    let members = g
                        .order
                        .iter()
                        .map(|opt| opt.and_then(|j| self.storage.members.get(j).cloned().flatten()))
                        .collect();
                    self.storage.members = members;
                    self.storage.changed();
                }
            }
            if !self.storage.guesses.is_empty() {
                t.note(ui,loc("评分用来排序，不表示正确概率。请对照文件内容和分区边界，尤其留意同分结果。"));
                let mut selection = None;
                for (i, g) in self.storage.guesses.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        t.pill(ui, format!("{} 分", g.score), t.accent, t.tint);
                        ui.label(txt(
                            format!(
                                "盘序 {}   ·   {}   ·   同分 {} 组   /   共测 {} 组",
                                g.order
                                    .iter()
                                    .map(|n| (n + 1).to_string())
                                    .collect::<Vec<_>>()
                                    .join(" → "),
                                bytes(g.stripe_bytes),
                                g.tied,
                                g.tested
                            ),
                            13.,
                            t.text,
                        ));
                        if t.btn(ui, "填入参数") {
                            selection = Some(i)
                        }
                    });
                    t.tip(ui, &g.evidence)
                }
                if let Some(i) = selection {
                    let g = &self.storage.guesses[i];
                    let members = g
                        .order
                        .iter()
                        .map(|&j| self.storage.members[j].clone())
                        .collect();
                    self.storage.stripe = if g.stripe_bytes == 512 {
                        "0.5".into()
                    } else {
                        (g.stripe_bytes / 1024).to_string()
                    };
                    self.storage.members = members;
                    self.storage.changed();
                }
            }
        } else {
            t.tip(
                ui,
                loc("LVM 请选择对应物理卷分区镜像，Windows 动态卷请选择完整成员盘。"),
            );
            ui.horizontal_wrapped(|ui| {
                if t.primary(ui, "识别 LVM2") {
                    self.action(|app| {
                        let files = app.storage.files()?;
                        app.job("识别 LVM2", move |_| {
                            Ok(Outcome::Lvm(vdisk::lvm_volumes(&mut media::pvs(&files)?)?))
                        });
                        Ok(())
                    })
                }
                if t.btn(ui, "识别 Windows 动态卷") {
                    self.action(|app| {
                        let files = app.storage.files()?;
                        app.job("解析动态卷", move |_| {
                            Ok(Outcome::Ldm(vdisk::ldm_volumes(&mut media::pvs(&files)?)?))
                        });
                        Ok(())
                    })
                }
            });
            if self.storage.members.len() == 1 {
                t.tip(ui,loc("按顺序拼接同一磁盘的简单卷，保留各卷起点并回读核对。有普通分区时需保持原表类型。若目标重叠、含跨盘、冗余或带区卷则停止。仅保留分区内容，不复制动态数据库或磁盘引导代码。"));
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.storage.basic_gpt, loc("目标采用 GPT"));
                    if t.btn(ui, "将简单卷转为基本磁盘") {
                        self.action(|app| {
                            let files = app.storage.files()?;
                            ensure!(files.len() == 1, "请选择一份完整动态磁盘镜像");
                            let s = if app.storage.basic_gpt {
                                Scheme::Gpt
                            } else {
                                Scheme::Mbr
                            };
                            if let Some(p) = save_as("基本磁盘.img") {
                                app.job("迁移简单卷", move |m| {
                                    edit::basic_copy(&files[0], &p, s, m)?;
                                    Ok(Outcome::Open(Media::image(&p, None, None, m)?))
                                })
                            }
                            Ok(())
                        })
                    }
                });
            }
            let mut open = None;
            for (ldm, name, len, available, detail) in self
                .storage
                .lvs
                .iter()
                .map(|a| (false, &a.name, a.len, a.available, &a.detail))
                .chain(
                    self.storage
                        .ldm
                        .iter()
                        .map(|a| (true, &a.name, a.len, a.available, &a.detail)),
                )
            {
                t.line(ui);
                ui.horizontal_wrapped(|ui| {
                    ui.label(strong(name, 14., t.text));
                    t.tip(ui, bytes(len));
                    if available && t.btn(ui, "打开此卷") {
                        open = Some((ldm, name.clone()))
                    }
                });
                t.tip(ui, detail);
            }
            if let Some((ldm, name)) = open {
                self.action(|app| {
                    let files = app.storage.files()?;
                    let s = if ldm {
                        Source::Ldm { files, name }
                    } else {
                        Source::Lvm { files, name }
                    };
                    app.job("打开逻辑卷", move |m| {
                        Ok(Outcome::Open(Media::load(s, m)?))
                    });
                    Ok(())
                })
            }
        }
    }
}
