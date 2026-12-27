use super::*;
const THIRD_PARTY: &str = include_str!("../../docs/THIRD_PARTY.txt");
fn format_eta(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.5 {
        return "即将完成".into();
    }
    let s = secs.round() as u64;
    if s < 60 {
        format!("剩余约 {s} 秒")
    } else if s < 3600 {
        format!("剩余约 {} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("剩余约 {} 时 {} 分", s / 3600, (s % 3600) / 60)
    }
}
impl App {
    fn log_ui(&mut self, ui: &mut Ui) {
        let t = self.t;
        let total = self.history.len();
        let ok_count = self.history.iter().filter(|h| h.ok).count();
        let fail_count = total - ok_count;
        let total_secs: f32 = self.history.iter().map(|h| h.elapsed).sum();
        card(ui, t, 18, |ui| {
            ui.horizontal(|ui| {
                t.section(ui, "任务监控与记录");
                t.pill(ui, format!("{total} 项"), t.accent, t.tint);
                right(ui, |ui| {
                    if t.btn(ui, "清空列表") {
                        self.history.clear()
                    }
                    if t.button(ui, Icon::Save, "另存记录", false).clicked()
                        && let Some(path) = save_as("盘序任务记录.txt")
                    {
                        let text = self
                            .history
                            .iter()
                            .rev()
                            .map(|item| {
                                format!(
                                    "[{}] {}  {}  {:.2}s  {}\r\n{}\r\n\r\n",
                                    item.time,
                                    item.title,
                                    if item.ok { "已结束" } else { "未完成" },
                                    item.elapsed,
                                    item.source,
                                    item.detail
                                )
                            })
                            .collect::<String>();
                        self.action(|app| {
                            save(&path, text.as_bytes())?;
                            app.toast("任务记录已另存", true);
                            Ok(())
                        });
                    }
                });
            });
            ui.add_space(6.);
            let w = ui.available_width();
            let cols = if w < 620. { 2. } else { 4. };
            let mw = ((w - (cols - 1.) * 10.) / cols).max(120.);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(10., 8.);
                t.metric_card(ui, mw, "会话任务总数", &total.to_string(), "最近保留 150 条", t.accent);
                t.metric_card(ui, mw, "执行成功", &ok_count.to_string(), "校验与回读通过", t.green);
                t.metric_card(
                    ui,
                    mw,
                    "未完成 / 异常",
                    &fail_count.to_string(),
                    if fail_count == 0 { "无异常记录" } else { "点击下方核查详情" },
                    if fail_count == 0 { t.muted } else { t.danger },
                );
                t.metric_card(
                    ui,
                    mw,
                    "累计执行耗时",
                    &format!("{total_secs:.2} s"),
                    if self.jobs.is_some() { "存在运行中任务" } else { "引擎空闲就绪" },
                    t.info,
                );
            });
            ui.add_space(6.);
            ui.horizontal_wrapped(|ui| {
                for (i, cap) in [(0, "全部"), (1, "已完成"), (2, "未完成")] {
                    if t.chip(ui, self.log_filter == i, cap) {
                        self.log_filter = i;
                    }
                }
                right(ui, |ui| {
                    field(ui, &mut self.log_search, 210., "筛选任务标题、来源或详情");
                });
            });
            let q = self.log_search.to_lowercase();
            let items: Vec<_> = self
                .history
                .iter()
                .filter(|h| {
                    match self.log_filter {
                        1 if !h.ok => return false,
                        2 if h.ok => return false,
                        _ => {}
                    }
                    if q.is_empty() {
                        true
                    } else {
                        h.title.to_lowercase().contains(&q)
                            || h.source.to_lowercase().contains(&q)
                            || h.detail.to_lowercase().contains(&q)
                    }
                })
                .collect();
            if items.is_empty() {
                ui.add_space(36.);
                ui.vertical_centered(|ui| {
                    t.tip(
                        ui,
                        loc(if self.history.is_empty() {
                            "还没有任务记录"
                        } else {
                            "当前筛选条件下没有匹配记录"
                        }),
                    )
                });
                ui.add_space(36.)
            }
            for h in items {
                t.line(ui);
                ui.horizontal(|ui| {
                    ui.label(txt(&h.time, 12.5, t.muted));
                    t.badge(
                        ui,
                        if h.ok { "完成" } else { "未完成" },
                        if h.ok { t.green } else { t.danger },
                        if h.ok { t.mint } else { t.danger_bg },
                    );
                    ui.label(strong(&h.title, 14.5, t.text));
                    let source = elide(
                        ui.painter(),
                        &h.source,
                        &font(13.),
                        (ui.available_width() - 128.).max(5.),
                    );
                    ui.label(txt(source, 13., t.muted));
                    right(ui, |ui| {
                        if t.mini(ui, Icon::Copy, "复制此条详情") {
                            ui.ctx().copy_text(format!("[{}] {} ({:.2}s)\n{}", h.time, h.title, h.elapsed, h.detail));
                        }
                        ui.label(txt(format!("{:.2} s", h.elapsed), 12.5, t.muted));
                    });
                });
                ui.label(txt(&h.detail, 13., t.muted));
            }
        });
    }
    fn progress(&mut self, ctx: &eg::Context) {
        let t = self.t;
        let Some(j) = &self.jobs else { return };
        let s = j.m.now();
        let secs = s
            .started
            .map(|d| d.elapsed().as_secs_f64())
            .unwrap_or_default()
            .max(0.001);
        let fraction = if s.total > 0 {
            (s.done as f64 / s.total as f64).min(1.)
        } else {
            0.
        };
        let cancel = j.m.stop.load(Ordering::Relaxed);
        Modal::new(Id::new("running"))
            .frame(t.frame(24))
            .backdrop_color(Color32::from_black_alpha(64))
            .show(ctx, |ui| {
                ui.set_width(445.);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(strong(&j.title, 18., t.text));
                    right(ui, |ui| {
                        ui.label(txt(
                            format!("{:.1} s", j.start.elapsed().as_secs_f32()),
                            13.,
                            t.muted,
                        ));
                    });
                });
                if !j.source.is_empty() {
                    t.tip(ui, &j.source)
                }
                ui.add_space(5.);
                if s.step != j.title {
                    ui.label(txt(&s.step, 14., t.text));
                }
                if s.total > 0 {
                    ui.add(
                        ProgressBar::new(fraction as f32)
                            .fill(BLUE)
                            .corner_radius(4)
                            .desired_height(9.),
                    );
                }
                if s.ticks.len() > 2 {
                    home::plot(ui, t, &s.ticks, 86., "MiB/s")
                }
                ui.horizontal_wrapped(|ui| {
                    let done = if s.bytes {
                        bytes(s.done)
                    } else {
                        s.done.to_string()
                    };
                    let total = if s.bytes {
                        bytes(s.total)
                    } else {
                        s.total.to_string()
                    };
                    if s.total > 0 {
                        t.tip(ui, format!("{done} / {total}"));
                        if s.bytes && secs > 0.25 {
                            let speed_mib = s.done as f64 / secs / 1048576.;
                            t.badge(ui, format!("{speed_mib:.1} MiB/s"), t.green, t.mint);
                        }
                        if s.done > 0 && fraction > 0.005 && fraction < 0.999 && secs > 0.4 {
                            let eta = secs * (1.0 - fraction) / fraction;
                            t.badge(ui, format_eta(eta), t.info, t.info_bg);
                        }
                        right(ui, |ui| {
                            ui.label(strong(format!("{:.1} %", fraction * 100.), 14., t.accent));
                        });
                    } else {
                        t.tip(
                            ui,
                            if s.done == 0 {
                                "正在处理中".to_string()
                            } else {
                                format!("已处理 {done}")
                            },
                        )
                    }
                });
                ui.add_space(10.);
                right(ui, |ui| {
                    if cancel {
                        ui.label(txt(loc("正在等待当前读写返回…"), 13., t.alert));
                    } else if t.btn(
                        ui,
                        if matches!(j.title.as_str(), "按类型恢复" | "扫描残留 NTFS 记录")
                        {
                            "暂停扫描"
                        } else {
                            "取消任务"
                        },
                    ) {
                        j.m.stop.store(true, Ordering::Relaxed)
                    }
                });
            });
    }
    fn modals(&mut self, ctx: &eg::Context) {
        let t = self.t;
        if self.jobs.is_some() {
            self.progress(ctx);
            return;
        }
        if let Some((title, info)) = self.dialog.clone() {
            let mut close = false;
            let res = Modal::new(Id::new("message"))
                .frame(t.frame(23))
                .show(ctx, |ui| {
                    ui.set_width(480.);
                    ui.horizontal(|ui| {
                        t.section(ui, &title);
                        right(ui, |ui| close |= t.mini(ui, Icon::Close, "关闭"));
                    });
                    t.line(ui);
                    ScrollArea::vertical().max_height(360.).show(ui, |ui| {
                        ui.label(txt(&info, 14., t.text));
                    });
                    ui.add_space(6.);
                    right(ui, |ui| {
                        close |= t.primary(ui, "确定");
                        if t.btn(ui, "复制内容") {
                            ui.ctx().copy_text(info.clone());
                        }
                    });
                });
            if close || res.should_close() {
                self.dialog = None
            }
        } else if let Some(v) = &mut self.viewer {
            let mut close = false;
            let mut turn = None;
            let mut seek = None;
            let mut sound_issue = None;
            let mut export_item: Option<strata::browse::Item> = None;
            let mut goto_offset: Option<u64> = None;
            let res = Modal::new(Id::new("file_preview"))
                .frame(t.frame(20))
                .show(ctx, |ui| {
                    let bounds = ctx.screen_rect();
                    let width = (bounds.width() - 106.).min(860.);
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        ui.label(strong(
                            elide(ui.painter(), &v.v.title, &bold(17.), width - 420.),
                            17.,
                            t.text,
                        ));
                        right(ui, |ui| {
                            close |= t.mini(ui, Icon::Close, "关闭预览");
                            if let Some(src) = &v.source_item {
                                if src.readable() && t.button(ui, Icon::Down, "导出", true).clicked() {
                                    export_item = Some(src.clone());
                                }
                                if let Some(off) = src.offset
                                    && t.mini(ui, Icon::Hex, "定位数据扇区")
                                {
                                    goto_offset = Some(off);
                                }
                            }
                            if t.tab(ui, v.mode == 2, "属性") {
                                v.mode = 2
                            }
                            if t.tab(ui, v.mode == 1, "十六进制") {
                                v.mode = 1
                            }
                            if t.tab(ui, v.mode == 0, "预览") {
                                v.mode = 0
                            }
                        });
                    });
                    if v.mode != 0 {
                        v.stop_movie()
                    }
                    if v.mode == 2 {
                        t.line(ui);
                        ScrollArea::vertical()
                            .max_height((bounds.height() - 207.).clamp(125., 595.))
                            .show(ui, |ui| {
                                ui.set_width(width - 16.);
                                ui.label(
                                    eg::RichText::new(&v.v.details)
                                        .font(font(15.))
                                        .color(t.text),
                                );
                            });
                        t.line(ui);
                        right(ui, |ui| {
                            if t.button(ui, Icon::Copy, "复制属性", false).clicked() {
                                ui.ctx().copy_text(v.v.details.clone())
                            }
                        });
                        return;
                    }
                    let info = v.v.details.lines().next().unwrap_or("");
                    ui.label(txt(
                        elide(ui.painter(), info, &font(13.), width - 12.),
                        13.,
                        t.muted,
                    ))
                    .on_hover_text(&v.v.details);
                    t.line(ui);
                    let picture =
                        v.mode == 0 && matches!(v.v.display, preview::Display::Image { .. });
                    if picture {
                        ui.horizontal_wrapped(|ui| {
                            match v.controls(ui, ctx, t) {
                                Ok(target) => seek = target,
                                Err(e) => {
                                    v.stop_movie();
                                    sound_issue = Some(format!("播放失败　{e}"));
                                }
                            }
                            if let Some(doc) = &v.v.pages {
                                if t.mini(ui, Icon::Left, "上一页") && doc.current > 0 {
                                    turn = Some(doc.current - 1)
                                }
                                let enter = field(ui, &mut v.jump, 55., "页码");
                                if enter.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                    if let Ok(n) = v.jump.trim().parse::<u32>()
                                        && n >= 1
                                        && n <= doc.count
                                    {
                                        turn = Some(n - 1)
                                    } else {
                                        v.jump = (doc.current + 1).to_string()
                                    }
                                }
                                ui.label(format!("/ {}", doc.count));
                                if t.mini(ui, Icon::Right, "下一页") && doc.current + 1 < doc.count
                                {
                                    turn = Some(doc.current + 1)
                                }
                            }
                            right(ui, |ui| {
                                if t.btn(ui, "适应窗口") {
                                    v.zoom = 1.
                                }
                                if t.btn(ui, "＋") {
                                    v.zoom = (v.zoom * 1.25).min(5.)
                                }
                                t.tip(ui, format!("{:.0} %", v.zoom * 100.));
                                if t.btn(ui, "−") {
                                    v.zoom = (v.zoom / 1.25).max(0.3)
                                }
                            });
                        });
                    }
                    let height =
                        (bounds.height() - if picture { 253. } else { 210. }).clamp(135., 710.);
                    if v.mode == 0
                        && let preview::Display::Sheet(book) = &mut v.v.display
                    {
                        super::sheets::draw(ui, t, book, width, height)
                    } else {
                        ScrollArea::both()
                            .auto_shrink([false, true])
                            .max_height(height)
                            .show(ui, |ui| {
                                if v.mode == 1 || matches!(v.v.display, preview::Display::Binary) {
                                    ui.add(
                                        eg::Label::new(
                                            RichText::new(preview::lines(&v.v.data, 0))
                                                .monospace()
                                                .size(13.),
                                        )
                                        .extend(),
                                    );
                                } else {
                                    match &v.v.display {
                                        preview::Display::Image {
                                            rgba,
                                            width: w,
                                            height: h,
                                            caption,
                                        } => {
                                            let tex = v.texture.get_or_insert_with(|| {
                                                ctx.load_texture(
                                                    "preview",
                                                    ColorImage::from_rgba_unmultiplied(
                                                        [*w, *h],
                                                        rgba,
                                                    ),
                                                    TextureOptions::LINEAR,
                                                )
                                            });
                                            let scale = (width / (*w as f32))
                                                .min((height - 34.) / (*h as f32))
                                                .min(1.)
                                                * v.zoom;
                                            ui.set_width(width.max(*w as f32 * scale));
                                            ui.vertical_centered(|ui| {
                                                ui.image((
                                                    tex.id(),
                                                    vec2(*w as f32, *h as f32) * scale,
                                                ));
                                                t.tip(ui, caption);
                                            });
                                        }
                                        preview::Display::Text(value) => {
                                            ui.set_width(width - 14.);
                                            ui.add(
                                                eg::Label::new(txt(value, 15., t.text))
                                                    .wrap()
                                                    .selectable(true),
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            });
                    }
                    if v.v.size > v.v.data.len() as u64
                        && (v.mode == 1 || matches!(v.v.display, preview::Display::Binary))
                    {
                        t.tip(ui, loc("十六进制视图仅显示前 64 KiB，完整内容请导出。"))
                    } else if v.v.size > v.v.data.len() as u64
                        && matches!(
                            v.v.display,
                            preview::Display::Text(_) | preview::Display::Sheet(_)
                        )
                    {
                        t.tip(ui, loc("此处仅显示部分内容，完整文件请另行导出。"))
                    }
                    if matches!(v.v.display, preview::Display::Binary) && v.mode == 0 {
                        t.tip(ui, loc("暂时没有适合此内容的解码器，显示原始字节。"))
                    }
                });
            if let Some(item) = export_item {
                self.viewer = None;
                if let Some(d) = self.current().cloned() {
                    self.save_item(&d, &item);
                }
            } else if let Some(off) = goto_offset {
                self.viewer = None;
                if let Some(d) = self.current() {
                    let lba = off / d.sector as u64;
                    self.go(Page::Sectors);
                    self.inspect.lba = lba.to_string();
                    self.read_sector();
                }
            } else if close || res.should_close() {
                self.viewer = None
            } else if let Some(msg) = sound_issue {
                self.dialog = Some(("媒体播放".into(), msg))
            } else if let Some((clip, position)) = seek {
                self.job("定位视频帧", move |m| {
                    m.check()?;
                    Ok(Outcome::MediaFrame(clip.render(position)?))
                })
            } else if let Some(index) = turn
                && let Some(doc) = v.v.pages.clone()
            {
                self.job("切换预览页", move |m| {
                    m.check()?;
                    let picture = doc.render(index)?;
                    Ok(Outcome::Rendered(index, picture))
                });
            }
        } else if self.find.open {
            self.find_ui(ctx)
        } else if self.help {
            let mut close = false;
            let res=Modal::new(Id::new("help")).frame(t.frame(22)).show(ctx,|ui|{
                ui.set_width(590.);
                ui.horizontal(|ui|{
                    t.section(ui,"盘序  0.4.0  ·  使用帮助");
                    right(ui,|ui|{
                        close|=t.mini(ui,Icon::Close,"关闭");
                        if t.tab(ui, self.help_tab == 1, "开源许可") { self.help_tab = 1 }
                        if t.tab(ui, self.help_tab == 0, "使用指南") { self.help_tab = 0 }
                    });
                });
                t.line(ui);
                if self.help_tab == 0 {
                    ScrollArea::vertical().max_height((ctx.screen_rect().height()-220.).max(280.)).show(ui,|ui|{
                        for (title,note) in [("第一次使用","用下方练习镜像体验分区、浏览、预览与恢复。第二个分区 NOTES 中有一份删除过的中文文本。"),
                        ("选择数据来源","Ctrl + O 打开镜像，也可直接拖入。F5 刷新设备或在文件/恢复页定向重载当前分区。分区图支持悬停详情与右键菜单。"),
                        ("文件恢复","先在备份页把不稳定的介质克隆到另一块物理磁盘。恢复请优先针对副本，现已支持全 9 大文件系统（含 Btrfs/XFS/HFS+/APFS/ReFS）删除恢复、可信度分级、按分类筛选与断点续扫。"),
                        ("权限与操作范围","普通账户可以打开镜像和浏览已挂载目录。物理扇区原始读取通常需要管理员权限。分区改动、格式化和扇区编辑另存为 RAW 镜像，原文件保留。"),
                        ("校验数据","磁盘自监测日志与一次读取测试均有局限。系统正在使用的卷可能在读取中变化，重要数据请在静态副本上验证。"),
                        ("快捷键","F1 帮助    Ctrl + K 查找    Ctrl + O 打开    Ctrl + N 新建    Ctrl + G 扇区    F5 刷新    Esc 关闭\nF2 表备份    F3 表还原    F6 快速分区    F8 另存变更    F12 校验分区表\nF4 隐藏设置    F7 活动标记    F11 参数    Ctrl + F11 大小    Ctrl + F12 扩容"),
                        ("本地工作台","应用纯离线运行，没有后台账号服务。任务记录随窗口关闭而清空。")]{ui.label(strong(loc(title),14.,t.text));t.tip(ui,loc(note));ui.add_space(2.);}
                    });
                } else {
                    ui.horizontal(|ui| {
                        field(ui, &mut self.license_query, 360., "搜索开源组件名或协议（如 MIT、Apache、egui）");
                        right(ui, |ui| {
                            if t.btn(ui, "复制全部许可") {
                                ui.ctx().copy_text(THIRD_PARTY.to_owned());
                            }
                        });
                    });
                    let q = self.license_query.trim().to_lowercase();
                    let lines: Vec<&str> = if q.is_empty() {
                        THIRD_PARTY.lines().collect()
                    } else {
                        THIRD_PARTY
                            .lines()
                            .filter(|l| l.to_lowercase().contains(&q))
                            .collect()
                    };
                    t.tip(ui, format!("匹配 {} 行（总计 {} 行开源声明）", lines.len(), THIRD_PARTY.lines().count()));
                    ScrollArea::vertical()
                        .id_salt("third_party_scroll")
                        .max_height((ctx.screen_rect().height()-265.).max(240.))
                        .show_rows(ui, 18., lines.len(), |ui, range| {
                            for line in &lines[range] {
                                ui.add(eg::Label::new(RichText::new(*line).monospace().size(12.)).truncate());
                            }
                        });
                }
                right(ui, |ui| {
                    if t.btn(ui, "查找功能   Ctrl + K") {
                        self.find.begin();
                        close = true;
                    }
                    if t.btn(ui, "创建练习镜像") {
                        close = true;
                        self.demo();
                    }
                    if let Some(p) = std::env::current_exe().ok()
                        .map(|p| p.with_file_name("practice.sdi"))
                        .filter(|p| p.is_file())
                        && t.primary(ui, "打开随包练习盘")
                    {
                        close = true;
                        self.open(p, None, None)
                    }
                });
            });
            if close || res.should_close() {
                self.help = false
            }
        } else if self.pending_path.is_some() {
            self.review(ctx)
        } else if let Some(n) = &self.notice {
            let mut close = false;
            let mut log = false;
            if n.at.elapsed().as_secs_f32() < 5.2 {
                eg::Area::new(Id::new("notice"))
                    .anchor(Align2::RIGHT_BOTTOM, vec2(-24., -20.))
                    .order(Order::Foreground)
                    .show(ctx, |ui| {
                        Frame::new()
                            .inner_margin(Margin::symmetric(14, 10))
                            .fill(rgb(0x192d49))
                            .corner_radius(11)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (r, _) =
                                        ui.allocate_exact_size(vec2(23., 24.), Sense::hover());
                                    icon(
                                        ui.painter(),
                                        if n.ok { Icon::Check } else { Icon::Info },
                                        r.center(),
                                        18.,
                                        if n.ok { SEA } else { rgb(0xffc091) },
                                    );
                                    let first = n.msg.lines().next().unwrap_or("");
                                    ui.label(txt(
                                        elide(ui.painter(), first, &font(14.), 365.),
                                        14.,
                                        Color32::WHITE,
                                    ));
                                    if ui.link(txt(loc("详情"), 13., SEA)).clicked() {
                                        log = true;
                                        close = true
                                    }
                                    if ui.link(txt("×", 18., rgb(0xb4c6df))).clicked() {
                                        close = true
                                    }
                                });
                            });
                    });
                ctx.request_repaint_after(Duration::from_millis(200));
            } else {
                close = true
            }
            if close {
                self.notice = None
            }
            if log {
                self.go(Page::Log)
            }
        }
    }
    fn key_events(&mut self, ctx: &eg::Context) {
        if self.jobs.is_some()
            || self.dialog.is_some()
            || self.pending_path.is_some()
            || self.help
            || self.find.open
            || self.viewer.is_some()
        {
            return;
        }
        let key = |k: Key| ctx.input(|i| i.key_pressed(k));
        let ctrl = ctx.input(|i| i.modifiers.command);
        if ctrl && key(Key::K) {
            self.find.begin();
            return;
        }
        if key(Key::F1) {
            self.help = true
        }
        if key(Key::F2) || key(Key::F3) {
            if let Some(d) = self.current().cloned() {
                self.go(Page::Partition);
                self.edit.tab = 2;
                self.table_action(&d, key(Key::F3))
            }
            return;
        }
        if key(Key::F8) {
            self.start_review();
            return;
        }
        if self.current().is_some() {
            if key(Key::F6) {
                self.go(Page::Partition);
                self.edit.tab = 1;
                self.edit.form = Default::default()
            }
            if key(Key::F4) {
                self.jump_op(7)
            }
            if key(Key::F7) {
                self.jump_op(8)
            }
            if key(Key::F11) {
                self.jump_op(if ctrl { 1 } else { 6 })
            }
            if ctrl && key(Key::F12) {
                self.jump_op(12)
            }
            if !ctrl && key(Key::F12) {
                self.go(Page::Partition);
                self.edit.tab = 2;
                if let Some(d) = self.current().cloned() {
                    self.reload(&d)
                }
            }
            if ctrl
                && key(Key::L)
                && let Some(d) = self.current().cloned()
            {
                self.reload(&d)
            }
            if !ctx.wants_keyboard_input() {
                if ctrl
                    && matches!(self.page, Page::Files | Page::Recovery)
                    && (key(Key::A) || key(Key::U))
                {
                    self.mark_view(key(Key::A))
                }
                if self.page == Page::Partition && key(Key::Delete) {
                    self.jump_op(10)
                }
            }
        }
        if key(Key::F5) {
            if matches!(self.page, Page::Files | Page::Recovery)
                && self.current().is_some()
                && self.browse.listing.is_some()
                && self.browse.mode == 0
            {
                self.reload_current_partition_files(self.page == Page::Recovery);
            } else if self.just_files {
                if let Some(d) = self.current().cloned() {
                    self.reload(&d)
                }
            } else {
                self.refresh_hw()
            }
        }
        if ctrl
            && key(Key::O)
            && let Some(p) = file_pick()
        {
            self.open(p, None, None)
        }
        if ctrl && key(Key::N) {
            self.go(Page::Virtual);
            self.storage.virtual_tab = 0
        }
        if ctrl && key(Key::G) {
            self.go(Page::Sectors);
            self.read_sector()
        }
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone())) {
            self.open(p, None, None)
        }
    }
    fn snapshot(&mut self, ctx: &eg::Context) {
        let Some(shot) = self.shot.as_mut() else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(50));
        if self.jobs.is_none() && !self.browse.preparing_tiles() {
            shot.frame += 1
        }
        if shot.frame >= 10 && !shot.requested {
            ctx.send_viewport_cmd(ViewportCommand::Screenshot(Default::default()));
            shot.requested = true;
        }
        let image = ctx.input(|i| {
            i.events.iter().find_map(|e| {
                if let Event::Screenshot { image, .. } = e {
                    Some(image.clone())
                } else {
                    None
                }
            })
        });
        if let Some(im) = image {
            let data: Vec<u8> = im.pixels.iter().flat_map(|c| c.to_array()).collect();
            let _ = new_file(&shot.path, |w| {
                Ok(image::write_buffer_with_format(
                    w,
                    &data,
                    im.size[0] as u32,
                    im.size[1] as u32,
                    image::ExtendedColorType::Rgba8,
                    image::ImageFormat::Png,
                )?)
            });
            ctx.send_viewport_cmd(ViewportCommand::Close)
        }
        if shot.started.elapsed().as_secs() > 75 {
            ctx.send_viewport_cmd(ViewportCommand::Close)
        }
    }
}
impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &eg::Context, raw: &mut eg::RawInput) {
        // Snapshots are deterministic and never accept interactive commands.
        if self.shot.is_some() {
            raw.events.retain(|e| matches!(e, Event::Screenshot { .. }));
            raw.dropped_files.clear();
            raw.hovered_files.clear();
            raw.events.push(Event::PointerGone);
        }
    }
    fn update(&mut self, ctx: &eg::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        self.key_events(ctx);
        if ctx.input(|i| i.viewport().close_requested()) {
            self.net.stop()
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.jobs.is_some() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if let Some(j) = &self.jobs {
                j.m.stop.store(true, Ordering::Relaxed)
            }
        }
        self.compact = ctx.screen_rect().width() < 1060.;
        self.nav(ctx);
        let t = self.t;
        let margin = if self.compact { 17 } else { 25 };
        CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(t.bg)
                    .inner_margin(Margin::symmetric(margin, 20)),
            )
            .show(ctx, |ui| {
                self.top(ui);
                self.share_bar(ui);
                let page = self.page;
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt(("body", page as u8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width() - 2.);
                        if !matches!(
                            page,
                            Page::Home | Page::Log | Page::System | Page::Virtual | Page::Diagnose
                        ) {
                            if self.current().is_some() {
                                self.common(ui);
                            } else if page != Page::Backup {
                                self.empty(ui);
                                return;
                            }
                        }
                        match page {
                            Page::Home => self.home(ui),
                            Page::Partition => self.manager(ui),
                            Page::Files => self.files(ui, false),
                            Page::Recovery => self.files(ui, true),
                            Page::Backup => self.backup(ui),
                            Page::Virtual => self.virtual_disks(ui),
                            Page::Diagnose => self.diagnose(ui),
                            Page::Sectors => self.sectors(ui),
                            Page::System => self.system(ui),
                            Page::Log => self.log_ui(ui),
                        }
                        ui.add_space(9.);
                    });
            });
        self.modals(ctx);
        self.snapshot(ctx);
    }
}
