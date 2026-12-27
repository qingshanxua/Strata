use super::*;
fn color(i: usize) -> Color32 {
    COLORS[i % COLORS.len()]
}
pub(super) fn plot(ui: &mut Ui, t: Theme, values: &[f32], height: f32, suffix: &str) {
    let total_w = ui.available_width();
    let (r, response) = ui.allocate_exact_size(vec2(total_w, height), Sense::hover());
    let p = ui.painter();
    let max = values.iter().copied().fold(0., f32::max).max(1.);
    let min = values.iter().copied().fold(f32::MAX, f32::min);
    let min = if min.is_finite() { min } else { 0. };
    let avg = if values.is_empty() {
        0.
    } else {
        values.iter().sum::<f32>() / values.len() as f32
    };
    p.rect_filled(r, 8, t.low);
    p.rect_stroke(r, 8, Stroke::new(0.8_f32, t.border), StrokeKind::Inside);
    let left_pad = if total_w > 260. { 54. } else { 10. };
    let inner = Rect::from_min_max(
        r.min + vec2(left_pad, 14.),
        r.max - vec2(12., 14.),
    );
    for i in 0..=4 {
        let frac = i as f32 / 4.;
        let y = inner.top() + inner.height() * frac;
        if i > 0 && i < 4 {
            p.hline(inner.x_range(), y, Stroke::new(0.75_f32, t.border));
        }
        if left_pad > 20. && (i == 0 || i == 2 || i == 4) {
            let val = max * (1. - frac);
            let txt_v = if val >= 100. {
                format!("{val:.0}")
            } else {
                format!("{val:.1}")
            };
            label(
                p,
                pos2(inner.left() - 7., y),
                Align2::RIGHT_CENTER,
                txt_v,
                font(10.5),
                t.muted,
            );
        }
    }
    if left_pad > 20. && height >= 76. {
        label(
            p,
            pos2(r.right() - 12., r.top() + 9.),
            Align2::RIGHT_CENTER,
            format!("峰值 {max:.1}  ·  均值 {avg:.1}  ·  最低 {min:.1} {suffix}"),
            font(10.5),
            t.muted,
        );
    }
    let points: Vec<_> = values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            pos2(
                inner.left()
                    + inner.width() * i as f32 / (values.len().saturating_sub(1).max(1)) as f32,
                inner.bottom() - inner.height() * (v / max).clamp(0., 1.),
            )
        })
        .collect();
    for pair in points.windows(2) {
        p.add(Shape::convex_polygon(
            vec![
                pos2(pair[0].x, inner.bottom()),
                pair[0],
                pair[1],
                pos2(pair[1].x, inner.bottom()),
            ],
            BLUE.gamma_multiply(if t.dark { 0.18 } else { 0.12 }),
            Stroke::NONE,
        ));
    }
    if points.len() == 1 {
        p.hline(inner.x_range(), points[0].y, Stroke::new(2.0_f32, BLUE));
    } else if points.len() > 1 {
        p.add(Shape::line(points.clone(), Stroke::new(2.0_f32, t.accent)));
    }
    if let Some(at) = response.hover_pos()
        && let Some((i, v)) = points
            .iter()
            .enumerate()
            .min_by(|(_, x), (_, y)| (x.x - at.x).abs().total_cmp(&(y.x - at.x).abs()))
    {
        p.vline(v.x, inner.y_range(), Stroke::new(1_f32, t.accent.gamma_multiply(0.7)));
        p.circle_filled(*v, 5.5, t.card);
        p.circle_filled(*v, 3.8, t.accent);
        response.on_hover_text(format!(
            "采样 {} / {}\n当前  {:.2} {}\n峰值 {:.1} · 均值 {:.1} {}",
            i + 1,
            points.len(),
            values[i],
            suffix,
            max,
            avg,
            suffix
        ));
    }
}
impl App {
    fn source_tile(&mut self, ui: &mut Ui, t: Theme, i: usize, width: f32) {
        let d = &self.disks[i];
        let active = self.idx == i;
        let (r, response) = ui.allocate_exact_size(vec2(width, 72.), Sense::click());
        let p = ui.painter();
        let hover = response.hovered();
        let edge = if active || hover { t.accent } else { t.border };
        p.rect_filled(r, 11, if active { t.tint } else { t.card });
        p.rect_stroke(
            r,
            11,
            Stroke::new(if active { 1.6_f32 } else { 1. }, edge),
            StrokeKind::Inside,
        );
        let ctr = pos2(r.left() + 26., r.center().y);
        let dev = d.source.physical();
        icon(
            p,
            if dev.is_none() {
                Icon::Stack
            } else if d.bus == "USB" {
                Icon::Usb
            } else {
                Icon::Drive
            },
            ctr,
            22.,
            if active { t.accent } else { t.muted },
        );
        let title = dev
            .map(|o| format!("磁盘 {}  ·  {}", o.n, d.bus))
            .unwrap_or_else(|| d.name.clone());
        clip(
            p,
            pos2(r.left() + 47., r.top() + 24.),
            &title,
            14.,
            true,
            if active { t.accent } else { t.text },
            width - 64.,
        );
        clip(
            p,
            pos2(r.left() + 47., r.bottom() - 22.),
            &format!("{}  /  {}", size(d.len, self.decimal), d.scheme),
            12.,
            false,
            t.muted,
            width - 54.,
        );
        if active {
            p.circle_filled(pos2(r.right() - 13., r.top() + 13.), 3.3, t.accent);
        }
        if response
            .on_hover_text(format!("{}\n{}", d.name, d.desc))
            .on_hover_cursor(CursorIcon::PointingHand)
            .clicked()
            && !active
        {
            self.select(i)
        }
    }
    pub(super) fn map(&mut self, ui: &mut Ui, d: &Media, t: Theme, height: f32) {
        let (r, res) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let p = ui.painter().clone();
        let bg = if t.dark { rgb(0x29374c) } else { rgb(0xe7edf5) };
        p.rect_filled(r, 8, bg);
        let point =
            |x: u64| r.left() + r.width() * (x.min(d.len) as f64 / d.len.max(1) as f64) as f32;
        let mut prev = r.left();
        let mut gaps = vec![];
        let free = d
            .table
            .as_ref()
            .map(|tbl| tbl.free_ranges())
            .unwrap_or_default();
        let ss = d.sector as u64;
        let mut ctx_action: Option<(usize, usize)> = None;
        let mut gap_action: Option<(u64, u64, usize)> = None;
        for (i, a) in d.areas.iter().enumerate() {
            let x = point(a.start);
            let end = point(a.end());
            if x > prev + 3. {
                gaps.push((prev, x))
            }
            prev = prev.max(end);
            if end - x < 0.75 {
                continue;
            }
            let item = Rect::from_min_max(pos2(x, r.top()), pos2(end.max(x + 1.), r.bottom()))
                .shrink2(vec2(if end - x > 5. { 1.6 } else { 0.1 }, 0.));
            let handle = ui.interact(item, ui.id().with(("map", i)), Sense::click());
            let c = color(i);
            let round = if item.width() > 14. { 8 } else { 1 };
            let mut tint = c;
            if handle.hovered() {
                tint = tint.gamma_multiply(0.90)
            }
            p.rect_filled(item, round, tint);
            // 双层已用/未用占比底纹与底边进度指示
            if let Some(free_b) = a.free {
                let fraction = (a.bytes.saturating_sub(free_b) as f64 / a.bytes.max(1) as f64)
                    .clamp(0., 1.) as f32;
                if item.width() > 18. && fraction > 0. {
                    let used_w = (item.width() * fraction).clamp(3., item.width());
                    let used_rect = Rect::from_min_size(item.min, vec2(used_w, item.height()));
                    p.rect_filled(used_rect, round, Color32::from_black_alpha(32));
                }
                if item.width() > 48. {
                    let width = item.width() - 18.;
                    let at = pos2(item.left() + 9., item.bottom() - 7.);
                    p.rect_filled(
                        Rect::from_min_size(at, vec2(width, 3.0)),
                        2,
                        Color32::from_white_alpha(64),
                    );
                    if fraction > 0. {
                        p.rect_filled(
                            Rect::from_min_size(at, vec2((width * fraction).max(3.), 3.0)),
                            2,
                            Color32::WHITE,
                        );
                    }
                }
            }
            // 顶部细腻高光与 4K 对齐微标记
            if item.width() > 24. {
                p.hline(
                    item.left() + 6. ..=item.right() - 6.,
                    item.top() + 1.,
                    Stroke::new(1.0_f32, Color32::from_white_alpha(48)),
                );
            }
            let aligned_4k = a.start % 4096 == 0;
            if item.width() > 125. && height >= 52. {
                let tag = if aligned_4k { "4K" } else { "未对齐" };
                let badge_w = if aligned_4k { 26. } else { 44. };
                let br = Rect::from_min_size(
                    pos2(item.right() - badge_w - 8., item.top() + 7.),
                    vec2(badge_w, 17.),
                );
                p.rect_filled(
                    br,
                    4,
                    if aligned_4k {
                        Color32::from_black_alpha(58)
                    } else {
                        rgb(0xc42b1c)
                    },
                );
                label(
                    &p,
                    br.center(),
                    Align2::CENTER_CENTER,
                    tag,
                    bold(10.5),
                    Color32::WHITE,
                );
            }
            if self.part == Some(i) {
                p.rect_stroke(
                    item.shrink(1.5),
                    round,
                    Stroke::new(2.0_f32, Color32::WHITE),
                    StrokeKind::Inside,
                );
            }
            let pad = if item.width() < 95. { 8. } else { 14. };
            if item.width() > 61. && height > 48. {
                let right_reserve = if item.width() > 125. && height >= 52. {
                    if aligned_4k { 38. } else { 56. }
                } else {
                    pad
                };
                clip(
                    &p,
                    pos2(item.left() + pad, item.center().y - 11.),
                    &a.title(),
                    14.,
                    true,
                    Color32::WHITE,
                    (item.width() - pad - right_reserve).max(16.),
                );
                let caption = if item.width() > 162. && !a.fs.is_empty() {
                    if let Some(fb) = a.free {
                        let used = a.bytes.saturating_sub(fb);
                        let pct = (used as f64 * 100. / a.bytes.max(1) as f64) as u32;
                        format!(
                            "{} · {} ({}%)",
                            a.fs,
                            size(a.bytes, self.decimal),
                            if used > 0 && pct == 0 {
                                "<1".into()
                            } else {
                                pct.to_string()
                            }
                        )
                    } else {
                        format!("{}  ·  {}", a.fs, size(a.bytes, self.decimal))
                    }
                } else {
                    size(a.bytes, self.decimal)
                };
                clip(
                    &p,
                    pos2(item.left() + pad, item.center().y + 8.),
                    &caption,
                    12.,
                    false,
                    Color32::from_white_alpha(232),
                    item.width() - pad * 2.,
                );
            }
            let clicked = handle.clicked();
            let twice = handle.double_clicked();
            handle.context_menu(|ui| {
                ui.label(strong(format!("#{}  {}", a.number, a.title()), 13., t.text));
                ui.separator();
                for (code, caption) in [
                    (0, "浏览文件"),
                    (1, "扫描删除记录"),
                    (2, "按类型恢复"),
                    (3, "调整分区大小"),
                    (4, "扩容此分区"),
                    (5, "拆分分区"),
                    (6, "格式化分区"),
                    (7, "检查引导区与结构"),
                    (10, "文件系统一致性体检"),
                    (8, "定位首扇区（十六进制）"),
                    (9, "查看分区属性"),
                ] {
                    if ui.button(loc(caption)).clicked() {
                        ctx_action = Some((i, code));
                        ui.close_menu();
                    }
                }
            });
            handle
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    ui.set_min_width(220.);
                    ui.horizontal(|ui| {
                        ui.label(strong(format!("#{}  {}", a.number, a.title()), 14., t.text));
                        if !a.fs.is_empty() {
                            t.badge(ui, &a.fs, t.accent, t.tint);
                        }
                        t.badge(
                            ui,
                            if aligned_4k { "4K 对齐" } else { "未对齐" },
                            if aligned_4k { t.green } else { t.danger },
                            if aligned_4k { t.mint } else { t.danger_bg },
                        );
                    });
                    ui.add_space(3.);
                    ui.label(txt(
                        format!("总容量  {}（{} 扇区）", size(a.bytes, self.decimal), a.bytes / ss),
                        12.5,
                        t.text,
                    ));
                    if let Some(fb) = a.free {
                        let used = a.bytes.saturating_sub(fb);
                        let pct = used as f64 * 100. / a.bytes.max(1) as f64;
                        ui.label(txt(
                            format!(
                                "已用 {} ({:.1}%)  ·  空闲 {}",
                                size(used, self.decimal),
                                pct,
                                size(fb, self.decimal)
                            ),
                            12.5,
                            t.muted,
                        ));
                    }
                    ui.label(txt(
                        format!(
                            "LBA {} – {}",
                            a.start / ss,
                            a.end().saturating_sub(1) / ss
                        ),
                        12.,
                        t.muted,
                    ));
                    t.tip(ui, loc("单击选择 · 双击浏览 · 右键更多操作"));
                });
            if clicked {
                self.choose_part(Some(i))
            }
            if twice {
                self.choose_part(Some(i));
                self.go(Page::Files);
                self.do_files(false);
            }
        }
        if prev < r.right() - 2. {
            gaps.push((prev, r.right()))
        }
        for (a, b) in gaps {
            let g = Rect::from_min_max(pos2(a, r.top()), pos2(b, r.bottom())).shrink(1.);
            let clipped = p.with_clip_rect(g.intersect(ui.clip_rect()));
            for x in 0..((g.width() + height) / 10.) as i32 + 1 {
                let at = g.left() + x as f32 * 10.;
                clipped.line_segment(
                    [pos2(at, g.top()), pos2(at - height, g.bottom())],
                    Stroke::new(1.1_f32, t.muted.gamma_multiply(0.14)),
                );
            }
            let range = free.iter().find(|(start, n)| {
                let middle = point((start.saturating_add(n / 2)).saturating_mul(ss));
                middle >= a && middle <= b
            });
            if let Some(&(start, n)) = range
                && g.width() > 5.
                && n * ss >= 1 << 20
            {
                let resp = ui.interact(g, ui.id().with(("gap", start)), Sense::click());
                let clicked = resp.clicked();
                resp.context_menu(|ui| {
                    ui.label(strong(format!("未分配  {}", size(n * ss, self.decimal)), 13., t.text));
                    ui.separator();
                    if ui.button(loc("在此新建分区")).clicked() {
                        gap_action = Some((start, n, 0));
                        ui.close_menu();
                    }
                    if ui.button(loc("在此区域搜索丢失分区")).clicked() {
                        gap_action = Some((start, n, 1));
                        ui.close_menu();
                    }
                });
                resp.on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "未分配 {}   ·   LBA {} – {}\n单击准备新分区 · 右键搜索丢失分区",
                        bytes(n * ss),
                        start,
                        start + n - 1
                    ));
                if clicked {
                    self.choose_part(None);
                    self.go(Page::Partition);
                    self.edit.select_gap(start, n, ss)
                }
            }
            if g.width() > 86. && height > 48. {
                let text = if d.scheme == "RAW" || d.scheme == "未知" {
                    "未识别布局"
                } else {
                    "未分配"
                };
                label(
                    &clipped,
                    g.center() + vec2(0., -10.),
                    Align2::CENTER_CENTER,
                    text,
                    bold(13.),
                    t.muted,
                );
                let cap = range.map(|v| v.1 * ss).unwrap_or_else(|| {
                    (d.len as f64 * (b - a) as f64 / r.width() as f64).round() as u64
                });
                label(
                    &clipped,
                    g.center() + vec2(0., 10.),
                    Align2::CENTER_CENTER,
                    size(cap, self.decimal),
                    font(12.),
                    t.muted,
                );
            }
        }
        if let Some((i, code)) = ctx_action {
            self.part_context_action(d, i, code);
        }
        if let Some((start, n, code)) = gap_action {
            self.choose_part(None);
            self.go(Page::Partition);
            if code == 0 {
                self.edit.select_gap(start, n, ss);
            } else {
                self.edit.tab = 3;
                self.edit.set_scan_range(start, n);
            }
        }
        let _ = res;
    }
    pub(super) fn part_context_action(&mut self, d: &Media, i: usize, code: usize) {
        self.choose_part(Some(i));
        match code {
            0 => {
                self.go(Page::Files);
                self.do_files(false);
            }
            1 => {
                self.go(Page::Recovery);
                self.browse.mode = 0;
                self.do_files(true);
            }
            2 => {
                self.go(Page::Recovery);
                self.browse.mode = 1;
            }
            3 => self.jump_op(1),
            4 => self.jump_op(12),
            5 => self.jump_op(3),
            6 => self.jump_op(4),
            7 => {
                self.go(Page::Partition);
                self.edit.tab = 2;
            }
            10 => {
                self.go(Page::Partition);
                self.edit.tab = 5;
                self.run_fsck_selected(d);
            }
            8 => {
                if let Some(a) = d.areas.get(i) {
                    self.go(Page::Sectors);
                    self.inspect.lba = (a.start / d.sector as u64).to_string();
                    self.read_sector();
                }
            }
            9 => {
                if let Some(a) = d.areas.get(i) {
                    let ss = d.sector as u64;
                    let aligned = if a.start % 4096 == 0 { "是（4K 对齐）" } else { "否（未对齐）" };
                    let info = format!(
                        "分区编号    {}\n卷标 / 名称    {}\n文件系统    {}\n总容量    {} ({} 字节)\n起始 LBA    {}（字节 {}）\n扇区数    {}\n4K 对齐    {}\n分区类型    {}（{}）\n标识    {}\n属性位    0x{:X}  ·  活动: {}  ·  逻辑: {}",
                        a.number,
                        a.title(),
                        if a.fs.is_empty() { "未识别" } else { &a.fs },
                        size(a.bytes, self.decimal),
                        a.bytes,
                        a.start / ss,
                        a.start,
                        a.bytes / ss,
                        aligned,
                        media::type_name(&a.kind),
                        a.kind,
                        a.id,
                        a.attrs,
                        if a.active { "是" } else { "否" },
                        if a.logical { "是" } else { "否" }
                    );
                    self.dialog = Some(("分区详细属性".into(), info));
                }
            }
            _ => {}
        }
    }
    pub(super) fn home(&mut self, ui: &mut Ui) {
        let t = self.t;
        let Some(d) = self.current().cloned() else {
            self.empty(ui);
            return;
        };
        let count = self.disks.len();
        let w = ui.available_width();
        if count > 1 {
            let n = if w < 840. {
                3.
            } else if w < 1100. {
                4.
            } else {
                5.
            };
            let each = ((w - (n - 1.) * 10.) / n).min(245.);
            ScrollArea::horizontal()
                .id_salt("sources")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 10.;
                    ui.horizontal(|ui| {
                        for i in 0..count {
                            self.source_tile(ui, t, i, each)
                        }
                    })
                });
            ui.add_space(8.);
        }
        let hw = d.source.physical();
        card(ui, t, 20, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(48., 48.), Sense::hover());
                ui.painter().rect_filled(r, 12, t.tint);
                icon(
                    ui.painter(),
                    if d.bus == "NVMe" {
                        Icon::Chip
                    } else if hw.is_some() {
                        Icon::Drive
                    } else {
                        Icon::Stack
                    },
                    r.center(),
                    28.,
                    t.accent,
                );
                ui.add_space(2.);
                let (head, _) = ui.allocate_exact_size(
                    vec2((ui.available_width() - 210.).max(100.), 52.),
                    Sense::hover(),
                );
                clip(
                    ui.painter(),
                    head.left_center() + vec2(0., -12.),
                    &d.name,
                    20.,
                    true,
                    t.text,
                    head.width(),
                );
                let source = hw
                    .map(|v| format!("物理磁盘 {}", v.n))
                    .unwrap_or_else(|| "镜像文件".into());
                clip(
                    ui.painter(),
                    head.left_center() + vec2(0., 13.),
                    &format!(
                        "{source}    /    {}    /    {}    /    {} B 扇区",
                        d.bus, d.scheme, d.sector
                    ),
                    13.,
                    false,
                    t.muted,
                    head.width(),
                );
                right(ui, |ui| {
                    if hw.is_none() && t.mini(ui, Icon::Close, "关闭此镜像") {
                        if self.edit.queue.is_empty() {
                            let current = &self.disks[self.idx];
                            if self.net.hosting.as_ref() == Some(&current.key()) {
                                self.net.stop()
                            }
                            if let Source::Shared(remote) = &current.source {
                                remote.disconnect()
                            }
                            self.disks.remove(self.idx);
                            self.idx = self.idx.min(self.disks.len().saturating_sub(1));
                            self.part = None;
                            self.reset_views();
                        } else {
                            self.toast("请先提交或撤销变更", false)
                        }
                    }
                    let (cap, _) = ui.allocate_exact_size(vec2(150., 52.), Sense::hover());
                    label(
                        ui.painter(),
                        cap.right_center() + vec2(0., -11.),
                        Align2::RIGHT_CENTER,
                        size(d.len, self.decimal),
                        bold(22.),
                        t.text,
                    );
                    label(
                        ui.painter(),
                        cap.right_center() + vec2(0., 13.),
                        Align2::RIGHT_CENTER,
                        loc("总容量"),
                        font(12.5),
                        t.muted,
                    );
                });
            });
            ui.add_space(10.);
            if !self.view.no_map {
                self.map(ui, &d, t, 70.);
            }
            ui.add_space(5.);
            ui.horizontal(|ui| {
                let summary = if let Some(used) = d.used() {
                    format!("已识别卷占用 {}", size(used, self.decimal))
                } else {
                    format!(
                        "已分区 {}",
                        size(d.len.saturating_sub(d.unallocated()), self.decimal)
                    )
                };
                let any_unaligned = d.areas.iter().any(|a| a.start % 4096 != 0);
                for (i, (text, c)) in [
                    (format!("{} 个分区", d.areas.len()), t.accent),
                    (summary, rgb(0x27ac9c)),
                    (
                        format!(
                            "{} {}",
                            if d.table.is_none() {
                                "分区外合计"
                            } else {
                                "未分配合计"
                            },
                            size(d.unallocated(), self.decimal)
                        ),
                        t.muted,
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    if i > 0 {
                        ui.add_space(7.)
                    }
                    let (r, _) = ui.allocate_exact_size(vec2(9., 12.), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4., c);
                    ui.label(txt(text, 13., t.muted));
                }
                right(ui, |ui| {
                    if d.areas.is_empty() {
                        t.pill(ui, "未识别分区", t.alert, t.warm)
                    } else if any_unaligned {
                        t.pill(ui, "存在未对齐分区", t.alert, t.warm)
                    } else {
                        t.pill(ui, "4K 起点已对齐", t.green, t.mint)
                    }
                });
            });
            if !d.warnings.is_empty() {
                t.note(
                    ui,
                    d.warnings
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("    "),
                );
                if d.warnings.len() > 3
                    && ui
                        .link(format!("查看全部 {} 条提示", d.warnings.len()))
                        .clicked()
                {
                    self.dialog = Some(("磁盘提示".into(), d.warnings.join("\n")))
                }
            }
            ui.add_space(3.);
            t.line(ui);
            ui.add_space(2.);
            ui.horizontal(|ui|{
                if t.button(ui,Icon::Part,"管理分区",true).clicked(){self.go(Page::Partition)}
                if t.button(ui,Icon::Files,"浏览文件",false).clicked(){self.go(Page::Files);self.do_files(false)}
                if t.button(ui,Icon::Restore,"恢复数据",false).clicked(){self.go(Page::Recovery)}
                if t.button(ui,Icon::Copy,"备份镜像",false).clicked(){self.storage.tab=0;self.go(Page::Backup)}
                right(ui,|ui|{
                    if t.button(ui,Icon::Info,"详细参数",false).clicked(){
                        let mut info=format!("设备    {}\n容量    {} 字节\n逻辑扇区    {} B\n总扇区数    {}\n类型    {}  {}\n磁盘标识    {}\n{}",d.name,d.len,d.sector,d.len/d.sector as u64,d.bus,d.scheme,d.id,d.desc);
                        if let Some(p)=hw{info+=&format!("\n固件    {}\n可移除介质    {}\nTRIM    {}",p.firmware,if p.removable{"是"}else{"否"},match p.trim{Some(true)=>"支持",Some(false)=>"未支持",_=>"未报告"})}
                        if let Some(p)=d.source.file(){info+=&format!("\n文件    {}",path_str(p))}
                        self.dialog=Some(("磁盘参数".into(),info))
                    }
                });
            });
        });
        ui.add_space(9.);
        card(ui, t, 18, |ui| {
            ui.horizontal(|ui| {
                t.section(ui, "分区列表");
                if self.part.is_some() && ui.link(txt(loc("取消选择"), 13., t.accent)).clicked()
                {
                    self.choose_part(None)
                }
                right(ui, |ui| {
                    if t.mini(ui, Icon::Hex, "打开扇区编辑器") {
                        self.go(Page::Sectors);
                        self.read_sector()
                    }
                    if t.mini(ui, Icon::Pulse, "打开健康检测") {
                        self.go(Page::Diagnose)
                    }
                    let text = if self.decimal {
                        "十进制  GB"
                    } else {
                        "二进制  GiB"
                    };
                    if ui
                        .link(txt(text, 12., t.muted))
                        .on_hover_text(loc("切换容量单位"))
                        .clicked()
                    {
                        self.decimal = !self.decimal
                    }
                });
            });
            self.rows(ui, &d, t, true);
            if !d.desc.is_empty() {
                ui.add_space(4.);
                ui.add(eg::Label::new(txt(&d.desc, 12., t.muted)).truncate())
                    .on_hover_text(&d.desc);
            }
        });
    }
    pub(super) fn rows(&mut self, ui: &mut Ui, d: &Media, t: Theme, actions: bool) {
        let w = ui.available_width();
        let compact = w < 745.;
        let cols = if compact {
            [0.02, 0.30, 0.48, 0.66, 0.84, 1.]
        } else {
            [0.018, 0.28, 0.43, 0.58, 0.73, 0.96]
        };
        let (r, _) = ui.allocate_exact_size(vec2(w, 32.), Sense::hover());
        let p = ui.painter();
        p.rect_filled(r, 6, t.low);
        for (i, s) in ["分区 / 卷标", "文件系统", "起始 LBA", "容量", "空间使用"]
            .iter()
            .enumerate()
        {
            label(
                p,
                pos2(r.left() + w * cols[i], r.center().y),
                Align2::LEFT_CENTER,
                *s,
                font(12.5),
                t.muted,
            );
        }
        let mut row_ctx: Option<(usize, usize)> = None;
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.;
            for (i, a) in d.areas.iter().enumerate() {
                let (r, res) = ui
                    .allocate_exact_size(vec2(w, if actions { 49. } else { 38. }), Sense::click());
                let p = ui.painter();
                let selected = self.part == Some(i);
                let hot = res.hovered();
                if selected || hot {
                    p.rect_filled(
                        r.shrink2(vec2(0., 1.)),
                        6,
                        if selected { t.tint } else { t.low },
                    );
                }
                let pos = |j: usize| pos2(r.left() + cols[j] * w, r.center().y);
                p.rect_filled(
                    Rect::from_center_size(pos(0) + vec2(5., 0.), vec2(10., 10.)),
                    3,
                    color(i),
                );
                let name = if a.name.is_empty() && a.letter.is_empty() && a.label.is_empty() {
                    format!(
                        "{} {}  ·  {}",
                        if a.logical { "逻辑分区" } else { "分区" },
                        a.number,
                        media::type_name(&a.kind)
                    )
                } else {
                    a.title()
                };
                clip(
                    p,
                    pos(0) + vec2(21., 0.),
                    &name,
                    14.,
                    true,
                    t.text,
                    w * (cols[1] - cols[0]) - 32.,
                );
                clip(
                    p,
                    pos(1),
                    if a.fs.is_empty() {
                        if a.kind == layout::MSR {
                            "保留空间"
                        } else {
                            "未识别"
                        }
                    } else {
                        &a.fs
                    },
                    13.,
                    false,
                    t.muted,
                    w * (cols[2] - cols[1]) - 8.,
                );
                let aligned_4k = a.start % 4096 == 0;
                let lba_text = if aligned_4k {
                    format!("{}", a.start / d.sector as u64)
                } else {
                    format!("{}  (!4K)", a.start / d.sector as u64)
                };
                clip(
                    p,
                    pos(2),
                    &lba_text,
                    13.,
                    false,
                    if aligned_4k { t.text } else { t.danger },
                    w * (cols[3] - cols[2]) - 10.,
                );
                clip(
                    p,
                    pos(3),
                    &size(a.bytes, self.decimal),
                    13.5,
                    true,
                    t.text,
                    w * (cols[4] - cols[3]) - 9.,
                );
                if let Some(f) = a.free {
                    let pct = (a.bytes.saturating_sub(f) as f64 / a.bytes.max(1) as f64) as f32;
                    let len = (w * (cols[5] - cols[4]) - 64.).clamp(12., 108.);
                    let rr = Rect::from_min_size(pos(4) - vec2(0., 3.5), vec2(len, 7.));
                    p.rect_filled(rr, 3.5, t.border);
                    p.rect_filled(
                        Rect::from_min_size(
                            rr.min,
                            vec2((rr.width() * pct).max(if pct > 0. { 2.5 } else { 0. }), 7.),
                        ),
                        3.5,
                        color(i),
                    );
                    label(
                        p,
                        pos(4) + vec2(len + 9., 0.),
                        Align2::LEFT_CENTER,
                        if pct > 0. && pct < 0.01 {
                            "<1%".to_owned()
                        } else {
                            format!("{:.0}%", 100. * pct)
                        },
                        font(12.),
                        t.muted,
                    );
                } else {
                    clip(
                        p,
                        pos(4),
                        if !aligned_4k {
                            "未对齐"
                        } else if selected {
                            "已选择"
                        } else {
                            "—"
                        },
                        13.,
                        false,
                        if !aligned_4k { t.danger } else { t.muted },
                        w * (cols[5] - cols[4]) - 8.,
                    )
                }
                if actions && !compact {
                    icon(p, Icon::Right, pos(5) + vec2(8., 0.), 14., t.muted)
                }
                if i + 1 < d.areas.len() {
                    p.hline(r.x_range(), r.bottom(), Stroke::new(0.65_f32, t.border));
                }
                let clicked = res.clicked();
                let dbl = res.double_clicked();
                res.context_menu(|ui| {
                    ui.label(strong(format!("#{}  {}", a.number, a.title()), 13., t.text));
                    ui.separator();
                    for (code, caption) in [
                        (0, "浏览文件"),
                        (1, "扫描删除记录"),
                        (2, "按类型恢复"),
                        (3, "调整分区大小"),
                        (4, "扩容此分区"),
                        (5, "拆分分区"),
                        (6, "格式化分区"),
                        (7, "检查引导区与结构"),
                        (8, "定位首扇区（十六进制）"),
                        (9, "查看分区属性"),
                    ] {
                        if ui.button(loc(caption)).clicked() {
                            row_ctx = Some((i, code));
                            ui.close_menu();
                        }
                    }
                });
                res.on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "编号 {}    {}  ({})\n起始字节 {}   共 {} 扇区\n类型 {}   {}\n{}",
                        a.number,
                        a.title(),
                        if aligned_4k { "4K 已对齐" } else { "未 4K 对齐" },
                        a.start,
                        a.bytes / d.sector as u64,
                        a.kind,
                        a.id,
                        a.free
                            .map(|f| format!("剩余 {} · 右键更多操作", bytes(f)))
                            .unwrap_or_else(|| "双击打开文件 · 右键更多操作".into())
                    ));
                if clicked {
                    self.choose_part(Some(i))
                }
                if dbl && actions {
                    self.choose_part(Some(i));
                    self.go(Page::Files);
                    self.do_files(false)
                }
            }
        });
        if let Some((i, code)) = row_ctx {
            self.part_context_action(d, i, code);
        }
        if d.areas.is_empty() {
            ui.add_space(16.);
            ui.vertical_centered(|ui| {
                t.tip(ui, loc("此来源尚无可见分区，可按整盘扫描或搜索丢失分区。"));
                if t.btn(ui, "搜索丢失分区") {
                    self.edit.tab = 3;
                    self.go(Page::Partition)
                }
            });
            ui.add_space(12.)
        }
    }
}
