use super::*;
#[derive(Default)]
pub(super) struct Editor {
    pub boot: Option<(u32, layout::BootReport)>,
    pub fsck: Option<(u32, layout::FsCheckReport)>,
    pub table_diag: Option<layout::TableDiagnosis>,
    pub resize_assess: Option<(u32, layout::ResizeAssessment)>,
    pub analysis: Option<layout::ScanAnalysis>,
    pub tab: usize,
    pub form: Form,
    pub queue: Vec<Edit>,
    pub redo: Vec<Edit>,
    pub found: Vec<layout::Partition>,
    pub checked: BTreeSet<usize>,
    save_boot: bool,
    preserving: bool,
    scan_start: String,
    scan_len: String,
    deep: bool,
    plan_gpt: bool,
    wipe_mode: usize,
    split_fs: usize,
    gb_input: String,
}
#[derive(Default)]
pub(super) struct Form {
    pub op: usize,
    sizing_init: bool,
    transfer: extend::Transfer,
    start: String,
    length: String,
    kind: String,
    name: String,
    attr: String,
    label: String,
    cluster: String,
    fs: usize,
    scheme: usize,
    count: String,
    logical: bool,
    value: bool,
    part_ref: Option<u32>,
    path: String,
    to: String,
    source: String,
}
impl Editor {
    pub(super) fn select_gap(&mut self, start: u64, n: u64, sector: u64) {
        self.tab = 0;
        let align = (1 << 20) / sector;
        let at = start.div_ceil(align) * align;
        self.form = Form {
            start: at.to_string(),
            length: (start + n).saturating_sub(at).to_string(),
            ..Default::default()
        };
    }
    pub(super) fn set_scan_range(&mut self, start: u64, n: u64) {
        self.scan_start = start.to_string();
        self.scan_len = n.to_string();
    }
}
pub(super) const FS: [&str; 13] = [
    "FAT", "FAT12", "FAT16", "FAT32", "exFAT", "NTFS", "ext2", "ext3", "ext4", "Btrfs", "XFS",
    "HFS+", "HFSX",
];
pub(super) fn fs_combo(ui: &mut Ui, i: &mut usize, allow_none: bool) {
    let desc = FS.get(*i).copied().unwrap_or("仅分区");
    ComboBox::from_id_salt("fs")
        .selected_text(desc)
        .show_ui(ui, |ui| {
            if allow_none {
                ui.selectable_value(i, FS.len(), "仅分区");
            }
            for (n, v) in FS.iter().enumerate() {
                ui.selectable_value(i, n, *v);
            }
        });
}
fn selected(d: &Media, a: Option<usize>) -> Result<u32> {
    Ok(d.areas
        .get(a.context("请先选择一个分区")?)
        .context("所选分区不存在")?
        .number)
}
impl App {
    pub(super) fn queue_op(&mut self, op: Edit) {
        if self.edit.queue.len() >= 256 {
            self.toast("队列已满，请先另存", false);
            return;
        }
        self.edit.redo.clear();
        self.edit.queue.push(op);
        self.toast(
            format!("已添加变更，共 {} 项。源盘保持只读", self.edit.queue.len()),
            true,
        );
    }
    pub(super) fn start_review(&mut self) {
        if self.edit.queue.is_empty() {
            self.toast("尚未安排任何变更", false);
            return;
        }
        if let Some(p) = save_as("工作副本.img") {
            self.pending_path = Some(p)
        }
    }
    pub(super) fn review(&mut self, ctx: &eg::Context) {
        let t = self.t;
        let Some(d) = self.current().cloned() else {
            return;
        };
        let Some(path) = self.pending_path.clone() else {
            return;
        };
        let mut close = false;
        let mut do_it = false;
        let res=Modal::new(Id::new("confirm_edits")).frame(t.frame(23)).show(ctx,|ui|{
            ui.set_width(552.);
            ui.horizontal(|ui|{t.section(ui,"核对变更并另存");right(ui,|ui|{close|=t.mini(ui,Icon::Close,"取消")});});t.line(ui);
            t.tip(ui,format!("只读来源    {}   ·   {}  ·  {}",d.name,d.scheme,bytes(d.len)));
            ui.label(txt(format!("新建文件    {}",path_str(&path)),14.,t.accent));ui.add_space(3.);
            ScrollArea::vertical().max_height(225.).show(ui,|ui|{for (i,edit) in self.edit.queue.iter().enumerate(){ui.label(txt(format!("{}.   {}",i+1,edit.describe()),14.,t.text));}});
            if let Some(tbl) = &d.table
                && let Ok(prev) = edit::preview(tbl, &self.edit.queue)
            {
                t.line(ui);
                ui.horizontal_wrapped(|ui| {
                    t.badge(
                        ui,
                        format!("方案 {} → {}", prev.scheme_before, prev.scheme_after),
                        t.accent,
                        t.tint,
                    );
                    t.badge(ui, format!("预计影响 {}", bytes(prev.affected_bytes)), t.info, t.info_bg);
                    t.badge(
                        ui,
                        format!(
                            "未分配 {} → {}",
                            bytes(prev.free_bytes_before),
                            bytes(prev.free_bytes_after)
                        ),
                        t.green,
                        t.mint,
                    );
                });
                for w in prev.warnings.iter().take(4) {
                    t.tip(ui, format!("提示：{w}"));
                }
            }
            t.note(ui,format!("将按顺序在一份新的 RAW 镜像上执行。需预留约 {} 空间。删除、格式化和填充会影响副本中的数据，源盘保持不变。",bytes(d.len)));
            if d.source.physical().is_some(){t.note(ui,loc("正在使用的卷可能在克隆过程中发生变化。系统迁移或需要一致性的备份请使用静态数据源。"))}
            ui.add_space(6.);
            right(ui,|ui|{do_it=t.primary(ui,"生成并校验副本");close|=t.btn(ui,"返回修改");});
        });
        if do_it {
            self.pending_path = None;
            let q = self.edit.queue.clone();
            self.job("生成工作副本", move |m| {
                edit::apply(&d, &path, &q, m)?;
                let media = Media::image(&path, Some(d.sector), None, m)?;
                Ok(Outcome::SavedEdit(media, path))
            })
        } else if close || res.should_close() {
            self.pending_path = None
        }
    }
    pub(super) fn queue_ui(&mut self, ui: &mut Ui) {
        let t = self.t;
        if self.edit.queue.is_empty() && self.edit.redo.is_empty() {
            return;
        }
        ui.add_space(6.);
        card(ui, t, 16, |ui| {
            ui.horizontal_wrapped(|ui| {
                t.section(ui, "待提交变更队列");
                t.pill(
                    ui,
                    format!("{} 项待执行", self.edit.queue.len()),
                    t.accent,
                    t.tint,
                );
                if !self.edit.redo.is_empty() {
                    t.pill(
                        ui,
                        format!("可重做 {}", self.edit.redo.len()),
                        t.muted,
                        t.low,
                    );
                }
                right(ui, |ui| {
                    if !self.edit.queue.is_empty()
                        && t.button(ui, Icon::Save, "预览并另存副本", true).clicked()
                    {
                        self.start_review()
                    }
                    if !self.edit.redo.is_empty()
                        && t.button(ui, Icon::Redo, "重做", false).clicked()
                        && let Some(op) = self.edit.redo.pop()
                    {
                        self.edit.queue.push(op);
                    }
                    if !self.edit.queue.is_empty()
                        && t.button(ui, Icon::Undo, "撤销", false).clicked()
                        && let Some(op) = self.edit.queue.pop()
                    {
                        self.edit.redo.push(op);
                    }
                    if !self.edit.queue.is_empty() && t.btn(ui, "清空") {
                        self.edit.queue.clear();
                        self.edit.redo.clear();
                    }
                });
            });
            if !self.edit.queue.is_empty() {
                ui.add_space(4.);
                let mut remove_idx = None;
                for (i, op) in self.edit.queue.iter().enumerate() {
                    let desc = op.describe();
                    let destructive = matches!(
                        op,
                        Edit::Init(..)
                            | Edit::Format(..)
                            | Edit::Remove(..)
                            | Edit::Delete(..)
                            | Edit::EraseFile(..)
                            | Edit::ClearFree(..)
                            | Edit::Fill(..)
                    );
                    let layout_change = matches!(
                        op,
                        Edit::Add(..)
                            | Edit::Resize(..)
                            | Edit::Move(..)
                            | Edit::Split(..)
                            | Edit::Extend(..)
                            | Edit::Merge(..)
                            | Edit::Convert(..)
                            | Edit::RestoreTable(..)
                            | Edit::Recover(..)
                            | Edit::Repair
                    );
                    ui.horizontal(|ui| {
                        ui.label(strong(format!("{:02}", i + 1), 12.5, t.muted));
                        if destructive {
                            t.badge(ui, "数据变更", t.danger, t.danger_bg);
                        } else if layout_change {
                            t.badge(ui, "布局变更", t.alert, t.warm);
                        } else {
                            t.badge(ui, "元信息", t.info, t.info_bg);
                        }
                        ui.label(txt(&desc, 13.5, t.text));
                        right(ui, |ui| {
                            if t.mini(ui, Icon::Close, "移除此项变更") {
                                remove_idx = Some(i);
                            }
                        });
                    });
                }
                if let Some(idx) = remove_idx {
                    let removed = self.edit.queue.remove(idx);
                    self.edit.redo.push(removed);
                }
                // 变更前/后布局差异对比预览（调用 edit::preview）
                if let Some(d) = self.current()
                    && let Some(tbl) = &d.table
                    && let Ok(prev) = edit::preview(tbl, &self.edit.queue)
                {
                    let changed: Vec<_> = prev
                        .partitions
                        .iter()
                        .filter(|p| p.status != "不变")
                        .collect();
                    if !changed.is_empty() || !prev.warnings.is_empty() {
                        ui.add_space(4.);
                        t.line(ui);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(strong(loc("提交前影响对比预览"), 13.5, t.text));
                            t.badge(
                                ui,
                                format!("表型 {} → {}", prev.scheme_before, prev.scheme_after),
                                t.accent,
                                t.tint,
                            );
                            t.badge(
                                ui,
                                format!("受影响空间 {}", bytes(prev.affected_bytes)),
                                t.info,
                                t.info_bg,
                            );
                            t.badge(
                                ui,
                                format!(
                                    "空闲 {} → {}",
                                    bytes(prev.free_bytes_before),
                                    bytes(prev.free_bytes_after)
                                ),
                                t.green,
                                t.mint,
                            );
                        });
                        for p in changed.iter().take(8) {
                            ui.horizontal_wrapped(|ui| {
                                let (fg, bg) = match p.status.as_str() {
                                    "删除" => (t.danger, t.danger_bg),
                                    "新增" => (t.green, t.mint),
                                    _ => (t.alert, t.warm),
                                };
                                t.badge(ui, format!("#{} {}", p.number, p.status), fg, bg);
                                let before_s = p
                                    .before_bytes
                                    .map(bytes)
                                    .unwrap_or_else(|| "—".into());
                                let after_s = p
                                    .after_bytes
                                    .map(bytes)
                                    .unwrap_or_else(|| "—".into());
                                ui.label(txt(format!("{before_s}  →  {after_s}"), 12.5, t.text));
                                if let Some(aligned) = p.after_aligned_4k {
                                    t.badge(
                                        ui,
                                        if aligned { "4K 对齐" } else { "未对齐" },
                                        if aligned { t.green } else { t.danger },
                                        if aligned { t.mint } else { t.danger_bg },
                                    );
                                }
                                if !p.notes.is_empty() {
                                    t.tip(ui, p.notes.join(" · "));
                                }
                            });
                        }
                        for w in prev.warnings.iter().take(3) {
                            t.note(ui, w);
                        }
                    }
                }
            }
            t.tip(ui,loc("上方分区图显示只读源盘。提交时将在新 RAW 副本上按顺序原子执行并回读核验，任一步失败自动清理临时文件。"));
        });
    }
    pub(super) fn manager(&mut self, ui: &mut Ui) {
        let d = self.require().unwrap();
        let t = self.t;
        card(ui, t, 16, |ui| {
            if !self.view.no_map {
                self.map(ui, &d, t, 54.);
            }
            self.rows(ui, &d, t, false);
        });
        ui.add_space(6.);
        card(ui, t, 17, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, s) in [
                    "调整与编辑",
                    "快速分区",
                    "分区表与校验",
                    "搜索丢失分区",
                    "写入文件",
                    "一致性体检",
                ]
                .iter()
                .enumerate()
                {
                    if t.tab(ui, self.edit.tab == i, s) {
                        self.edit.tab = i;
                        self.edit.form = Default::default()
                    }
                }
            });
            t.line(ui);
            let mut stage = None;
            let mut folder = None;
            let mut run_assess: Option<(u32, u64)> = None;
            let idx = self.part;
            let a = idx.and_then(|i| d.areas.get(i));
            let form = &mut self.edit.form;
            if form.part_ref != a.map(|v| v.number) {
                form.part_ref = a.map(|x| x.number);
                form.sizing_init = false;
                if let Some(p) = a {
                    if form.op == 6 {
                        form.name.clone_from(&p.name);
                        form.kind.clone_from(&p.kind);
                    }
                    form.label.clone_from(&p.label);
                    form.attr = format!("0x{:X}", p.attrs);
                    form.logical = false;
                    form.value = p.active;
                }
            }
            match self.edit.tab {
                0 => {
                    let mut add_change = false;
                    const OPS: [&str; 14] = [
                        "新建分区",
                        "调整大小",
                        "移动分区",
                        "拆分分区",
                        "格式化",
                        "卷标与序列号",
                        "分区参数",
                        "隐藏或显示",
                        "活动标记",
                        "主 / 逻辑互转",
                        "删除分区",
                        "建立 ESP / MSR",
                        "扩容分区",
                        "合并两个数据分区",
                    ];
                    // 高频分区操作快捷芯片栏 + 完整操作下拉
                    let mut picked_op = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6., 5.);
                        for &(oi, short_name) in &[
                            (0usize, "新建"),
                            (1, "调整大小"),
                            (12, "扩容"),
                            (3, "拆分"),
                            (2, "移动"),
                            (4, "格式化"),
                            (13, "合并"),
                            (10, "删除"),
                        ] {
                            if t.chip(ui, form.op == oi, short_name) && form.op != oi {
                                picked_op = Some(oi);
                            }
                        }
                        ui.label(txt(loc("全部操作"), 12.5, t.muted));
                        let prev_op = form.op;
                        ComboBox::from_id_salt("op")
                            .width(156.)
                            .selected_text(OPS[form.op])
                            .show_ui(ui, |ui| {
                                for (i, s) in OPS.iter().enumerate() {
                                    ui.selectable_value(&mut form.op, i, *s);
                                }
                            });
                        if form.op != prev_op {
                            picked_op = Some(form.op);
                        }
                        if matches!(form.op, 1 | 3 | 12 | 13) && a.is_some() {
                            right(ui, |ui| {
                                add_change = t.primary(ui, "加入变更");
                            });
                        }
                    });
                    if let Some(i) = picked_op {
                        form.op = i;
                        form.start.clear();
                        form.length.clear();
                        form.sizing_init = false;
                        form.source.clear();
                        form.path.clear();
                        form.logical = false;
                        if i == 0 {
                            form.kind.clear();
                            form.name.clear();
                        }
                        if i == 6 {
                            form.kind = a.map(|p| p.kind.clone()).unwrap_or_default();
                            form.name = a.map(|p| p.name.clone()).unwrap_or_default();
                        }
                    }
                    if let Some(a) = a {
                        ui.horizontal_wrapped(|ui| {
                            t.badge(ui, format!("目标 #{} {}", a.number, a.title()), t.accent, t.tint);
                            if !a.fs.is_empty() {
                                t.badge(ui, &a.fs, t.green, t.mint);
                            }
                            t.tip(
                                ui,
                                format!(
                                    "起点 LBA {}   ·   {} 扇区 ({})",
                                    a.start / d.sector as u64,
                                    a.bytes / d.sector as u64,
                                    size(a.bytes, self.decimal)
                                ),
                            );
                        });
                    }
                    let ss = d.sector as u64;
                    if form.op != 0 && form.op != 11 && a.is_none() {
                        t.tip(ui, loc("请点击上方分区图或列表选中目标。"));
                        return;
                    }
                    if form.op == 0 || form.op == 11 {
                        if let Some(table) = &d.table {
                            let ranges = table.free_ranges();
                            ui.horizontal_wrapped(|ui| {
                                t.tip(ui, loc("可用范围"));
                                for (start, count) in
                                    ranges.iter().filter(|v| v.1 * ss >= 1 << 20).take(12)
                                {
                                    if ui
                                        .link(format!("{}  ·  LBA {}", bytes(*count * ss), start))
                                        .clicked()
                                    {
                                        let step = (1 << 20) / ss;
                                        let at = start.div_ceil(step) * step;
                                        form.start = at.to_string();
                                        form.length = if form.op == 11 {
                                            ((260 << 20) / ss).to_string()
                                        } else {
                                            (start + count - at).to_string()
                                        };
                                    }
                                }
                            });
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.label(loc("起始 LBA"));
                            field(ui, &mut form.start, 123., "点选可用范围");
                            ui.label(if form.op == 0 {
                                "扇区数"
                            } else {
                                "ESP 扇区数"
                            });
                            field(ui, &mut form.length, 142., "正整数");
                        });
                        if form.op == 0 {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(loc("名称"));
                                field(ui, &mut form.name, 132., "GPT 名称");
                                ui.label(loc("类型"));
                                field(ui, &mut form.kind, 230., "留空使用基本数据分区");
                                if d.scheme == "MBR" {
                                    ui.checkbox(&mut form.logical, loc("逻辑分区"));
                                }
                            });
                        } else {
                            t.tip(
                                ui,
                                loc("仅 GPT。EFI 分区按 FAT32 格式化，紧随其后建立 16 MiB MSR。"),
                            )
                        }
                    } else {
                        let a = a.unwrap();
                        match form.op {
                            1 | 3 => {
                                sizing::draw(
                                    ui,
                                    t,
                                    &d,
                                    a,
                                    form.op == 3,
                                    &mut form.length,
                                    &mut form.sizing_init,
                                );
                                ui.add_space(4.);
                                ui.horizontal_wrapped(|ui| {
                                    if form.op == 1 {
                                        if t.button(ui, Icon::Shield, "安全可行性评估", false).clicked()
                                            && let Ok(target_s) = sizing::sectors(&form.length, d.sector as u64)
                                        {
                                            run_assess = Some((a.number, target_s));
                                        }
                                        ui.label(txt(loc("整数 GiB 换算"), 12.5, t.muted));
                                        field(ui, &mut self.edit.gb_input, 56., "GB");
                                        if t.btn(ui, "套用")
                                            && let Ok(gb) = quantity(&self.edit.gb_input)
                                            && gb > 0
                                        {
                                            let sec = layout::windows_integer_gb_sectors(gb, d.sector, &a.fs);
                                            form.length = sec.to_string();
                                        }
                                    } else {
                                        ui.label(txt(loc("右侧新分区格式"), 13., t.muted));
                                        let split_choices: [(usize, &str); 10] = [
                                            (0, "保持未格式化"),
                                            (1, "NTFS"),
                                            (2, "exFAT"),
                                            (3, "FAT32"),
                                            (4, "FAT16"),
                                            (5, "ext4"),
                                            (6, "ext3"),
                                            (7, "XFS"),
                                            (8, "HFS+"),
                                            (9, "HFSX"),
                                        ];
                                        combo(ui, "split_fs", &mut self.edit.split_fs, &split_choices);
                                    }
                                });
                                if form.op == 1
                                    && let Some((pn, ref assess)) = self.edit.resize_assess
                                    && pn == a.number
                                {
                                    ui.add_space(4.);
                                    Frame::new()
                                        .fill(t.low)
                                        .corner_radius(8)
                                        .stroke(Stroke::new(0.85_f32, t.border))
                                        .inner_margin(10)
                                        .show(ui, |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                t.badge(
                                                    ui,
                                                    if assess.feasible { "可安全调整" } else { "存在阻塞" },
                                                    if assess.feasible { t.green } else { t.danger },
                                                    if assess.feasible { t.mint } else { t.danger_bg },
                                                );
                                                t.pill(
                                                    ui,
                                                    format!("最小安全容量 {}", bytes(assess.min_sectors * ss)),
                                                    t.accent,
                                                    t.tint,
                                                );
                                                t.pill(
                                                    ui,
                                                    format!("预计搬移 {}", bytes(assess.relocation_bytes)),
                                                    t.info,
                                                    t.info_bg,
                                                );
                                                if t.btn(ui, "设为最小安全容量") {
                                                    form.length = assess.min_sectors.to_string();
                                                }
                                            });
                                            for b in &assess.blockers {
                                                ui.label(txt(
                                                    format!("• [{}] {}", b.code, b.detail),
                                                    12.5,
                                                    t.danger,
                                                ));
                                            }
                                            for w in &assess.warnings {
                                                ui.label(txt(format!("• {w}"), 12.5, t.alert));
                                            }
                                        });
                                }
                            }
                            2 => {
                                ui.horizontal(|ui| {
                                    ui.label(loc("新起点 LBA"));
                                    field(ui, &mut form.start, 185., "新的起始扇区");
                                });
                                t.tip(ui,loc("移动副本中的数据并更新可识别的引导参数。建议使用 1 MiB 对齐的起点。"))
                            }
                            4 => {
                                ui.horizontal_wrapped(|ui| {
                                    fs_combo(ui, &mut form.fs, false);
                                    ui.label(loc("卷标"));
                                    field(ui, &mut form.label, 125., "可选");
                                    ui.label(loc("分配单元"));
                                    field(ui, &mut form.cluster, 105., "自动 / 字节");
                                });
                                t.note(ui,loc("格式化会重建工作副本中的文件系统。不同格式对卷大小、卷标和簇大小有各自要求。"))
                            }
                            5 => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(loc("新卷标"));
                                    field(ui, &mut form.label, 166., "卷标");
                                    ui.label(loc("卷序列号"));
                                    field(ui, &mut form.source, 148., "可选 0x…");
                                });
                                t.tip(ui,loc("FAT、exFAT 用 32 位，NTFS 用 64 位。填写序列号时只提交序列号变更。"))
                            }
                            6 => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(loc("分区类型"));
                                    field(ui, &mut form.kind, 292., "类型 GUID 或 MBR 类型编号");
                                    if d.scheme == "GPT" {
                                        ui.label(loc("名称"));
                                        field(ui, &mut form.name, 135., "GPT 名称");
                                    }
                                });
                                if d.scheme == "GPT" {
                                    ui.horizontal(|ui| {
                                        ui.label(loc("属性位"));
                                        field(ui, &mut form.attr, 200., "0x0");
                                    });
                                }
                                t.tip(ui, format!("分区标识  {}", a.id));
                            }
                            7 => {
                                ui.checkbox(&mut form.value, loc("启用隐藏属性"));
                            }
                            8 => {
                                ui.checkbox(
                                    &mut form.value,
                                    loc("设置为活动分区（仅 MBR 主分区）"),
                                );
                            }
                            9 => {
                                t.tip(
                                    ui,
                                    if a.logical {
                                        "转换为 MBR 主分区"
                                    } else {
                                        "转换为 MBR 逻辑分区，需预留 EBR 空间"
                                    },
                                );
                            }
                            10 => t.note(
                                ui,
                                loc("仅删除工作副本内的分区表项。原始数据区可能仍然可以恢复。"),
                            ),
                            12 => form.transfer.draw(ui, t, &d, a.number),
                            13 => {
                                if let Some(v) = d
                                    .areas
                                    .iter()
                                    .filter(|p| p.start >= a.end())
                                    .min_by_key(|p| p.start)
                                {
                                    t.tip(ui,format!("右侧分区 {}  ·  {}  ·  {}。会把文件迁入左侧分区的新目录，完整验证后再移除右侧表项。",v.number,v.title(),bytes(v.bytes)));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(loc("接收目录名称"));
                                        field(ui, &mut form.to, 200., "迁入文件");
                                    });
                                    t.note(ui,loc("支持 FAT 与 exFAT，或两个相邻的普通 NTFS 数据分区（512 B 扇区）。需要额外临时空间。系统目录、重名、特殊属性或权限不匹配会停止。"));
                                } else {
                                    t.note(ui, loc("请选择有右侧相邻分区的卷。"))
                                }
                            }
                            _ => {}
                        }
                    }
                    if add_change
                        || (!matches!(form.op, 1 | 3 | 12 | 13) && t.primary(ui, "加入变更"))
                    {
                        stage = Some((|| -> Result<Edit> {
                            if form.op == 0 {
                                return Ok(Edit::Add(
                                    quantity(&form.start)?,
                                    quantity(&form.length)?,
                                    form.kind.clone(),
                                    form.name.clone(),
                                    form.logical,
                                ));
                            }
                            if form.op == 11 {
                                return Ok(Edit::System(
                                    quantity(&form.start)?,
                                    quantity(&form.length)?,
                                ));
                            }
                            let n = selected(&d, idx)?;
                            Ok(match form.op {
                                1 => Edit::Resize(
                                    n,
                                    sizing::selected(
                                        &d,
                                        a.context("请选择分区")?,
                                        false,
                                        &form.length,
                                    )?,
                                ),
                                2 => Edit::Move(n, quantity(&form.start)?),
                                3 => {
                                    let keep = sizing::selected(
                                        &d,
                                        a.context("请选择分区")?,
                                        true,
                                        &form.length,
                                    )?;
                                    let new_fs = match self.edit.split_fs {
                                        1 => "NTFS",
                                        2 => "exFAT",
                                        3 => "FAT32",
                                        4 => "FAT16",
                                        5 => "ext4",
                                        6 => "ext3",
                                        7 => "XFS",
                                        8 => "HFS+",
                                        9 => "HFSX",
                                        _ => "",
                                    };
                                    if new_fs.is_empty() {
                                        Edit::Split(n, keep)
                                    } else {
                                        Edit::SplitWithFormat {
                                            number: n,
                                            keep_sectors: keep,
                                            fs: new_fs.into(),
                                            label: String::new(),
                                            cluster: 0,
                                        }
                                    }
                                }
                                4 => Edit::Format(
                                    n,
                                    FS[form.fs.min(FS.len() - 1)].into(),
                                    form.label.clone(),
                                    if form.cluster.is_empty() {
                                        0
                                    } else {
                                        num(&form.cluster)?
                                    },
                                ),
                                5 if form.source.is_empty() => Edit::Label(n, form.label.clone()),
                                5 => Edit::Serial(n, quantity(&form.source)?),
                                6 => Edit::Rename(
                                    n,
                                    form.name.clone(),
                                    form.kind.clone(),
                                    if d.scheme == "GPT" {
                                        quantity(&form.attr)?
                                    } else {
                                        0
                                    },
                                ),
                                7 => Edit::Hidden(n, form.value),
                                8 => Edit::Active(n, form.value),
                                9 => Edit::Logical(n, !a.unwrap().logical),
                                10 => Edit::Remove(n),
                                12 => Edit::Extend(form.transfer.plan(&d, n)?),
                                13 => {
                                    let end = a.context("缺少左侧分区")?.end();
                                    let right = d
                                        .areas
                                        .iter()
                                        .filter(|p| p.start >= end)
                                        .min_by_key(|p| p.start)
                                        .context("没有右侧相邻分区")?;
                                    Edit::Merge(
                                        n,
                                        right.number,
                                        if form.to.trim().is_empty() {
                                            "迁入文件".to_owned()
                                        } else {
                                            form.to.trim().to_owned()
                                        },
                                    )
                                }
                                _ => bail!("请选择操作"),
                            })
                        })())
                    }
                }
                1 => {
                    t.tip(ui,loc("按 1 MiB 对齐均分磁盘，建立新的分区表。填 0 可仅初始化分区表并移除所有表项。"));
                    ui.horizontal_wrapped(|ui| {
                        combo(ui, "scheme", &mut form.scheme, &[(0, "GPT"), (1, "MBR")]);
                        ui.label(loc("分区数"));
                        field(ui, &mut form.count, 85., "1–128");
                        ui.label(loc("格式"));
                        fs_combo(ui, &mut form.fs, true);
                    });
                    t.note(
                        ui,
                        loc("此操作会重新规划整盘副本。需要保留现有分区时请使用调整与编辑。"),
                    );
                    if t.primary(ui, "加入变更") {
                        stage = Some(num(&form.count).and_then(|v| {
                            ensure!(v <= 128, "分区数超过上限");
                            Ok(Edit::Init(
                                if form.scheme == 0 {
                                    Scheme::Gpt
                                } else {
                                    Scheme::Mbr
                                },
                                v,
                                FS.get(form.fs).copied().unwrap_or("").to_owned(),
                            ))
                        }))
                    }
                }
                2 => self.table_tools(ui, &d),
                3 => self.lost(ui, &d),
                5 => self.fsck_tools(ui, &d),
                _ => {
                    t.tip(
                        ui,
                        loc("在镜像副本中编辑 FAT、exFAT、NTFS 或 ext2/3/4 分区。路径以分区根目录为起点。ext2/3/4 要求无未重放脏日志，暂不写入 inline_data / encrypt / 复杂 htree 目录。"),
                    );
                    ui.horizontal_wrapped(|ui| {
                        for (i, name) in [
                            "导入文件",
                            "新建文件夹",
                            "改名",
                            "删除",
                            "清零并删除",
                            "清空未分配簇",
                            "导入文件夹",
                        ]
                        .iter()
                        .enumerate()
                        {
                            if t.tab(ui, form.op == i, name) {
                                form.op = i
                            }
                        }
                    });
                    if form.op == 0 {
                        choose(ui, t, &mut form.source, "选择要导入的普通文件")
                    }
                    if form.op == 6 {
                        ui.horizontal_wrapped(|ui| {
                            field(
                                ui,
                                &mut form.source,
                                (ui.available_width() - 124.).clamp(160., 530.),
                                "选择完整文件夹",
                            );
                            if t.btn(ui, "浏览目录")
                                && let Some(p) = rfd::FileDialog::new().pick_folder()
                            {
                                form.source = p.display().to_string();
                                if let Some(name) = p.file_name() {
                                    form.path = format!("/{}", name.to_string_lossy())
                                }
                            }
                        });
                        t.tip(ui,loc("保留目录层级和空目录。目标须为新目录，最多 2 万项。拒绝链接与重名，回读每个文件的 SHA-256。"));
                    }
                    if form.op != 5 {
                        ui.horizontal(|ui| {
                            ui.label(loc("卷内路径"));
                            field(ui, &mut form.path, 360., "/目录/文件名");
                        });
                    }
                    if form.op == 2 {
                        ui.horizontal(|ui| {
                            ui.label(loc("新的路径"));
                            field(ui, &mut form.to, 360., "/目录/新名称");
                        });
                    }
                    if matches!(form.op, 4 | 5) {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(txt(loc("安全覆写算法"), 13., t.muted));
                            combo(
                                ui,
                                "wipe_mode",
                                &mut self.edit.wipe_mode,
                                &[
                                    (0, "单遍全零 (0x00)"),
                                    (1, "单遍全一 (0xFF)"),
                                    (2, "单遍伪随机"),
                                    (3, "DoD 5220.22-M (3遍)"),
                                    (4, "GB/T 46864 参考 (3遍)"),
                                ],
                            );
                        });
                        t.danger_note(ui,loc("高危操作：仅在工作副本内经核对的数据簇按所选多遍覆写算法永久销毁并回读校验，覆写后无法恢复。支持 FAT、exFAT、NTFS、ext2/3/4 的普通文件覆写删除，以及 FAT/exFAT/NTFS/ext2-4/Btrfs/XFS/HFS+/APFS/ReFS 全系空闲块清理。"))
                    }
                    if form.op == 6 {
                        if t.primary(ui, "核对目录并加入变更") {
                            folder = Some((form.source.clone(), form.path.clone()))
                        }
                    } else if t.primary(ui, "加入变更") {
                        let wipe_mode = match self.edit.wipe_mode {
                            1 => edit::WipeMode::Ones,
                            2 => edit::WipeMode::PseudoRandom,
                            3 => edit::WipeMode::Dod3Pass,
                            4 => edit::WipeMode::Gb46864Ref,
                            _ => edit::WipeMode::Zero,
                        };
                        stage = Some((|| -> Result<Edit> {
                            let n = selected(&d, idx)?;
                            let p = form.path.trim().to_owned();
                            Ok(match form.op {
                                0 => Edit::Import(n, p, Stamp::capture(picked(&form.source)?)?),
                                1 => Edit::MkDir(n, p),
                                2 => Edit::RenameFile(n, p, form.to.clone()),
                                3 => Edit::Delete(n, p),
                                4 => {
                                    if matches!(wipe_mode, edit::WipeMode::Zero) {
                                        Edit::EraseFile(n, p)
                                    } else {
                                        Edit::EraseFileWith(n, p, wipe_mode)
                                    }
                                }
                                _ => {
                                    if matches!(wipe_mode, edit::WipeMode::Zero) {
                                        Edit::ClearFree(n)
                                    } else {
                                        Edit::ClearFreeWith(n, wipe_mode)
                                    }
                                }
                            })
                        })())
                    }
                }
            }
            if let Some((part_no, target_s)) = run_assess {
                let disk = d.clone();
                self.job("评估分区调整可行性", move |m| {
                    let mut r = disk.source.open(m)?;
                    let table = layout::read(&mut r, disk.len, disk.sector)?;
                    let assess = table.assess_resize(&mut r, part_no, target_s)?;
                    Ok(Outcome::ResizeAssess(part_no, assess))
                });
            }
            if let Some((source, destination)) = folder {
                self.action(|app| {
                    ensure!(app.edit.queue.len() < 256, "队列已满，请先另存");
                    let id = selected(&d, idx)?;
                    let dir = picked(&source)?;
                    app.job("核对文件夹", move |m| {
                        let tree = strata::folder::Tree::collect(&dir, &destination, m)?;
                        Ok(Outcome::ImportReady(Box::new(Edit::ImportTree(
                            id,
                            std::sync::Arc::new(tree),
                        ))))
                    });
                    Ok(())
                })
            }
            if let Some(op) = stage {
                match op {
                    Ok(e) => self.queue_op(e),
                    Err(e) => self.error(e),
                }
            }
        });
        self.queue_ui(ui);
    }
    pub(super) fn table_action(&mut self, d: &Media, restore: bool) {
        if !restore {
            if let Some(p) = save_as("分区表.spt") {
                let disk = d.clone();
                let boot = self.edit.save_boot;
                self.job("备份分区表", move |m| {
                    let n = edit::table_backup(&disk, &p, boot, m)?;
                    Ok(Outcome::Written(p, format!("保存并回读 {} 字节", n)))
                })
            }
        } else {
            if let Some(p) = rfd::FileDialog::new()
                .add_filter("盘序分区表", &["spt"])
                .pick_file()
            {
                self.action(|app| {
                    let b = read_limited(&p, 64 << 20)?;
                    let known = layout::inspect_backup(&b)?;
                    ensure!(
                        known.size == d.len && known.sector_size == d.sector,
                        "备份的容量或逻辑扇区与目标不一致"
                    );
                    app.queue_op(Edit::RestoreTable(p, app.edit.save_boot));
                    Ok(())
                })
            }
        }
    }
    pub(super) fn jump_op(&mut self, index: usize) {
        self.go(Page::Partition);
        self.edit.tab = 0;
        self.edit.form = Form {
            op: index,
            ..Default::default()
        };
    }
    fn table_tools(&mut self, ui: &mut Ui, d: &Media) {
        let t = self.t;
        ui.horizontal_wrapped(|ui| {
            if t.button(ui, Icon::Refresh, "读取并校验", true).clicked() {
                self.reload(d)
            }
            if t.button(ui, Icon::Shield, "深度诊断主备表", false).clicked() {
                let disk = d.clone();
                self.job("深度诊断分区表", move |m| {
                    let mut r = disk.source.open(m)?;
                    let diag = layout::diagnose_table(&mut r, disk.len, disk.sector)?;
                    Ok(Outcome::TableDiag(diag))
                });
            }
            if t.btn(ui, "备份分区表") {
                self.table_action(d, false)
            }
            if t.btn(ui, "从备份还原") {
                self.table_action(d, true)
            }
            ui.checkbox(&mut self.edit.save_boot, loc("包含引导扇区"));
        });
        if let Some(diag) = self.edit.table_diag.clone() {
            ui.add_space(4.);
            Frame::new()
                .fill(t.low)
                .corner_radius(9)
                .stroke(Stroke::new(0.85_f32, t.border))
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(strong(format!("{} 深度诊断报告", diag.scheme), 14., t.text));
                        t.badge(
                            ui,
                            if diag.primary_valid { "主表有效" } else { "主表异常" },
                            if diag.primary_valid { t.green } else { t.danger },
                            if diag.primary_valid { t.mint } else { t.danger_bg },
                        );
                        t.badge(
                            ui,
                            if diag.backup_valid { "备表有效" } else { "备表异常" },
                            if diag.backup_valid { t.green } else { t.danger },
                            if diag.backup_valid { t.mint } else { t.danger_bg },
                        );
                        t.badge(
                            ui,
                            if diag.protective_mbr_valid { "PMBR 正常" } else { "PMBR 异常" },
                            if diag.protective_mbr_valid { t.green } else { t.alert },
                            if diag.protective_mbr_valid { t.mint } else { t.warm },
                        );
                        if diag.usable_expandable_sectors > 0 {
                            t.badge(
                                ui,
                                format!("盘尾可扩展 {}", bytes(diag.usable_expandable_sectors * d.sector as u64)),
                                t.info,
                                t.info_bg,
                            );
                        }
                    });
                    for issue in &diag.issues {
                        ui.label(txt(format!("• {issue}"), 12.5, t.danger));
                    }
                    for rec in &diag.recommendations {
                        ui.label(txt(format!("建议：{rec}"), 12.5, t.muted));
                    }
                    if diag.scheme == Scheme::Gpt {
                        ui.add_space(4.);
                        ui.horizontal_wrapped(|ui| {
                            if t.btn(ui, "自动修复双表") {
                                self.queue_op(Edit::RepairGpt(layout::GptRepairMode::Auto));
                            }
                            if t.btn(ui, "主→备并扩展至盘尾") {
                                self.queue_op(Edit::RepairGpt(layout::GptRepairMode::FromPrimary {
                                    expand_usable: true,
                                }));
                            }
                            if t.btn(ui, "以备份 GPT 重建主表") {
                                self.queue_op(Edit::RepairGpt(layout::GptRepairMode::FromBackup));
                            }
                            if t.btn(ui, "仅修正保护性 MBR") {
                                self.queue_op(Edit::RepairGpt(
                                    layout::GptRepairMode::FixProtectiveMbrOnly,
                                ));
                            }
                        });
                    }
                });
        }
        if let Some(r) = &d.table {
            if r.scheme == Scheme::Gpt {
                ui.horizontal_wrapped(|ui| {
                    for (name, ok) in [("主 GPT", r.primary_valid), ("备份 GPT", r.backup_valid)]
                    {
                        t.pill(
                            ui,
                            format!("{name}  {}", if ok { "通过" } else { "异常" }),
                            if ok { t.green } else { t.alert },
                            if ok { t.mint } else { t.warm },
                        )
                    }
                    if t.btn(ui, "从有效表重建双份 GPT") {
                        self.queue_op(Edit::Repair)
                    }
                });
            }
            if r.issues.is_empty() {
                t.tip(ui, loc("本次解析未发现分区表结构错误。"))
            } else {
                t.note(ui, r.issues.join("\n"))
            }
        } else {
            t.tip(
                ui,
                loc("当前显示 Windows 返回的分区信息。点击读取并校验，通过原始设备核对结构。"),
            )
        }
        t.line(ui);
        ui.horizontal_wrapped(|ui| {
            if t.btn(ui, "转为 GPT") {
                self.queue_op(Edit::Convert(Scheme::Gpt))
            }
            if t.btn(ui, "转为 MBR") {
                self.queue_op(Edit::Convert(Scheme::Mbr))
            }
            if t.btn(ui, "导入 MBR 引导代码")
                && let Some(p) = rfd::FileDialog::new().pick_file()
            {
                self.action(|app| {
                    ensure!(d.scheme == "MBR", "仅支持 MBR 镜像");
                    app.queue_op(Edit::RestoreBoot(Stamp::capture(p)?));
                    Ok(())
                })
            }
        });
        if let Some(tbl) = &d.table
            && matches!(tbl.scheme, Scheme::Gpt | Scheme::Mbr)
        {
            let target_scheme = if tbl.scheme == Scheme::Gpt {
                Scheme::Mbr
            } else {
                Scheme::Gpt
            };
            let cd = tbl.diagnose_convert(target_scheme);
            ui.horizontal_wrapped(|ui| {
                t.badge(
                    ui,
                    format!(
                        "{} → {} {}",
                        cd.from,
                        cd.to,
                        if cd.can_convert { "可安全转换" } else { "存在前置阻塞" }
                    ),
                    if cd.can_convert { t.green } else { t.alert },
                    if cd.can_convert { t.mint } else { t.warm },
                );
                if let Some(first_b) = cd.blockers.first() {
                    t.tip(ui, format!("{}（{}）", first_b.reason, first_b.suggestion));
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("磁盘标识"));
            field(
                ui,
                &mut self.edit.form.source,
                285.,
                "新 GUID 或 8 位 MBR 签名",
            );
            if t.btn(ui, "生成新值") {
                let guid = uuid::Uuid::new_v4().to_string().to_uppercase();
                self.edit.form.source = if d.scheme == "GPT" {
                    guid
                } else {
                    guid[..8].to_owned()
                }
            }
            if t.btn(ui, "加入变更") {
                self.queue_op(Edit::DiskId(self.edit.form.source.clone()))
            }
        });
        t.tip(
            ui,
            format!(
                "当前标识  {}   ·   表类型转换不包含操作系统引导修复。",
                d.id
            ),
        );
        if d.scheme == "MBR" {
            ui.horizontal_wrapped(|ui| {
                if t.btn(ui, "重建 MBR 引导代码") {
                    self.queue_op(Edit::Bootstrap)
                }
                if t.btn(ui, "备份 MBR 引导代码")
                    && let Some(path) = save_as("引导代码.bin")
                {
                    let src = d.source.clone();
                    self.job("备份 MBR 引导代码", move |m| {
                        src.protect(&path)?;
                        let data = read_at(&mut src.open(m)?, 0, 440)?;
                        save(&path, &data)?;
                        Ok(Outcome::Written(
                            path,
                            "已导出 440 字节，不含分区表和签名".into(),
                        ))
                    });
                }
                if t.btn(ui, "清零 MBR 后保留扇区") {
                    self.action(|app| {
                        let table = d.table.as_ref().context("请先读取并校验分区表")?;
                        ensure!(
                            !table.read_only
                                && table.issues.is_empty()
                                && table.partitions.iter().all(|p| !p.logical),
                            "此操作仅限无损坏且不含扩展分区的 MBR"
                        );
                        let end = table
                            .partitions
                            .iter()
                            .map(|p| p.start)
                            .min()
                            .context("没有找到首个分区")?
                            .min(63);
                        ensure!(end > 1, "MBR 与首个分区之间没有保留区");
                        app.queue_op(Edit::Fill(
                            Span::new(d.sector as u64, (end - 1) * d.sector as u64, d.len)?,
                            0,
                        ));
                        Ok(())
                    })
                }
            });
            t.tip(ui,loc("重建使用盘序 BIOS / EDD 引导程序，需要唯一的活动主分区及其卷引导记录。清零范围为 LBA 1 至 62，遇到首分区提前停止。可能移除第三方引导代码，仅在副本执行。"));
        }
        t.line(ui);
        ui.horizontal_wrapped(|ui| {
            t.section(ui, "卷引导区");
            if t.btn(ui, "检查主备副本") {
                self.action(|app| {
                    let n = selected(d, app.part)?;
                    let disk = d.clone();
                    app.job("核对卷引导区", move |m| {
                        let mut r = disk.source.open(m)?;
                        let table = layout::read(&mut r, disk.len, disk.sector)?;
                        Ok(Outcome::Boot(n, table.inspect_boot(&mut r, n)?))
                    });
                    Ok(())
                })
            }
        });
        if let Some((n, b)) = &self.edit.boot {
            let n = *n;
            ui.horizontal_wrapped(|ui| {
                t.pill(ui, &b.fs, t.accent, t.tint);
                for (name, lba, ok) in [
                    ("主区", b.primary_lba, b.primary_valid),
                    ("备份", b.backup_lba, b.backup_valid),
                ] {
                    t.pill(
                        ui,
                        format!("{name} LBA {lba}  {}", if ok { "有效" } else { "异常" }),
                        if ok { t.green } else { t.alert },
                        if ok { t.mint } else { t.warm },
                    );
                }
                t.tip(ui, format!("每份 {} 扇区", b.sectors));
            });
            if !b.issues.is_empty() {
                t.note(ui, b.issues.join("\n"))
            }
            if d.areas
                .iter()
                .find(|x| x.number == n)
                .and_then(|x| b.short_ntfs(x.bytes / u64::from(d.sector)))
                .is_some()
            {
                t.tip(ui,loc("主备一致且卷尾不足一簇时，可在副本内调整 NTFS 长度，核对文件内容。若尾部已有数据则停止。"));
                if t.btn(ui, "在副本中对齐 NTFS 备用引导区") {
                    self.queue_op(Edit::AlignBackup(n));
                }
            } else if b.repairable() && t.btn(ui, "从单侧有效副本修复") {
                self.queue_op(Edit::RepairVolume(n))
            }
        } else {
            t.tip(
                ui,
                loc("选中 FAT32、exFAT 或 NTFS 分区，也可检查主引导区损坏导致类型缺失的分区。"),
            )
        }
    }
    fn lost(&mut self, ui: &mut Ui, d: &Media) {
        let t = self.t;
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("起始 LBA"));
            field(ui, &mut self.edit.scan_start, 104., "0");
            ui.label(loc("扇区数"));
            field(ui, &mut self.edit.scan_len, 106., "至末尾");
            ui.checkbox(&mut self.edit.deep, loc("逐扇区"));
            if t.button(ui, Icon::Search, "搜索分区", true).clicked() {
                self.action(|app| {
                    let disk = d.clone();
                    let start = if app.edit.scan_start.is_empty() {
                        0
                    } else {
                        quantity(&app.edit.scan_start)?
                    };
                    let sectors = if app.edit.scan_len.is_empty() {
                        0
                    } else {
                        quantity(&app.edit.scan_len)?
                    };
                    let step = if app.edit.deep {
                        1
                    } else {
                        (1 << 20) / disk.sector as u64
                    };
                    app.job("搜索丢失分区", move |m| {
                        let mut r = disk.source.open(m)?;
                        m.begin("查找文件系统引导信息与重叠分析", 0, false);
                        Ok(Outcome::Analyzed(layout::scan_analyzed(
                            &mut r,
                            disk.len,
                            disk.sector,
                            start,
                            sectors,
                            step,
                            disk.table.as_ref(),
                            |a, b| m.progress(a, b),
                        )?))
                    });
                    Ok(())
                })
            }
            if let Some(ref an) = self.edit.analysis
                && !an.recommended_numbers.is_empty()
                && t.btn(ui, "采用智能推荐方案")
            {
                self.edit.checked = an
                    .candidates
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| c.recommended.then_some(i))
                    .collect();
            }
        });
        t.tip(ui,loc("快速搜索以起始位置为基准每 1 MiB 检查一次。逐扇区扫描耗时更长。支持多文件系统引导探针、重叠冲突检测与智能推荐方案。"));
        if let Some(ref an) = self.edit.analysis
            && !an.conflicts.is_empty()
        {
            for cg in &an.conflicts {
                t.note(ui, &cg.reason);
            }
        }
        if self.edit.found.is_empty() {
            return;
        }
        let mut explore = None;
        ScrollArea::vertical()
            .max_height(240.)
            .id_salt("lost-parts")
            .show(ui, |ui| {
                for (i, p) in self.edit.found.iter().enumerate() {
                    let mut chosen = self.edit.checked.contains(&i);
                    let info = self.edit.analysis.as_ref().and_then(|a| a.candidates.get(i));
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .checkbox(
                                &mut chosen,
                                format!(
                                    "{}  {}     LBA {}    ·    {}",
                                    p.fs,
                                    p.label,
                                    p.start,
                                    bytes(p.sectors * d.sector as u64)
                                ),
                            )
                            .changed()
                        {
                            if chosen {
                                self.edit.checked.insert(i);
                            } else {
                                self.edit.checked.remove(&i);
                            }
                        }
                        if let Some(ci) = info {
                            let (clbl, fg, bg) = match ci.confidence {
                                layout::Confidence::High => ("高置信", t.green, t.mint),
                                layout::Confidence::Medium => ("中置信", t.alert, t.warm),
                                layout::Confidence::Low => ("低置信", t.muted, t.low),
                            };
                            t.badge(ui, format!("{clbl} {}分", ci.score), fg, bg)
                                .on_hover_text(ci.evidence.join("\n"));
                            if ci.recommended {
                                t.badge(ui, "推荐", t.accent, t.tint);
                            }
                            if ci.matches_existing {
                                t.badge(ui, "现存一致", t.info, t.info_bg);
                            }
                            if !ci.overlaps_with.is_empty() {
                                t.badge(ui, format!("重叠 {:?}", ci.overlaps_with), t.danger, t.danger_bg);
                            }
                        }
                        right(ui, |ui| {
                            if ui.link("浏览候选卷").clicked() {
                                explore = Some(p.clone())
                            }
                        });
                    });
                }
            });
        if let Some(p) = explore {
            let span = Span {
                start: p.start * d.sector as u64,
                len: p.sectors * d.sector as u64,
            };
            let disk = d.clone();
            self.go(Page::Recovery);
            self.job("读取候选卷", move |m| {
                Ok(Outcome::Listing(Listing::scan(
                    &disk, span, true, false, 100000, m,
                )?))
            })
        }
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.edit.preserving, loc("保留现有表项"));
            if !self.edit.preserving {
                ui.checkbox(&mut self.edit.plan_gpt, loc("采用 GPT"));
            }
            if t.primary(ui, "将选中卷加入变更") {
                let v = self
                    .edit
                    .checked
                    .iter()
                    .filter_map(|i| self.edit.found.get(*i).cloned())
                    .collect::<Vec<_>>();
                if !v.is_empty() {
                    let gpt = if self.edit.preserving {
                        d.scheme == "GPT"
                    } else {
                        self.edit.plan_gpt
                    };
                    self.queue_op(Edit::Recover(
                        v,
                        if gpt { Scheme::Gpt } else { Scheme::Mbr },
                        self.edit.preserving,
                    ))
                } else {
                    self.toast("请先勾选候选卷", false)
                }
            }
        });
    }
    pub(super) fn run_fsck_selected(&mut self, d: &Media) {
        self.action(|app| {
            let n = selected(d, app.part)?;
            let area = d
                .areas
                .iter()
                .find(|a| a.number == n)
                .context("所选分区不存在")?
                .clone();
            let disk = d.clone();
            app.job("文件系统只读一致性体检", move |m| {
                let mut r = disk.source.open(m)?;
                m.begin("深度核查文件系统结构与分配表", 100, false);
                let report = layout::check_volume(
                    &mut r,
                    disk.len,
                    disk.sector,
                    area.start / disk.sector as u64,
                    area.bytes / disk.sector as u64,
                    |a, b| m.progress(a, b),
                )?;
                Ok(Outcome::FsCheck(n, report))
            });
            Ok(())
        });
    }
    fn fsck_tools(&mut self, ui: &mut Ui, d: &Media) {
        let t = self.t;
        ui.horizontal_wrapped(|ui| {
            if t.button(ui, Icon::Shield, "开始只读一致性体检", true).clicked() {
                self.run_fsck_selected(d);
            }
            if let Some(a) = self.part.and_then(|i| d.areas.get(i)) {
                t.pill(
                    ui,
                    format!("#{} {} · {}", a.number, a.title(), if a.fs.is_empty() { "RAW" } else { &a.fs }),
                    t.accent,
                    t.tint,
                );
            } else {
                t.tip(ui, loc("请先在上方选中一个分区执行深度体检。"));
            }
            let mut export_fsck_text: Option<String> = None;
            if let Some((_, ref rep)) = self.edit.fsck {
                right(ui, |ui| {
                    if t.btn(ui, "导出报告文本") {
                        let mut text = format!(
                            "文件系统: {}\n状态: {}\n严重: {}  警告: {}  提示: {}\n核查文件: {}  目录: {}  孤立簇: {}  交叉引用: {}  坏簇: {}\n\n",
                            rep.fs,
                            if rep.healthy { "健康" } else { "异常" },
                            rep.summary.critical,
                            rep.summary.warnings,
                            rep.summary.info,
                            rep.summary.files_checked,
                            rep.summary.directories_checked,
                            rep.summary.orphan_clusters,
                            rep.summary.cross_linked_clusters,
                            rep.summary.bad_clusters
                        );
                        for f in &rep.findings {
                            text += &format!(
                                "[{:?}] {} ({}) {}\n  建议: {}\n",
                                f.severity,
                                f.code,
                                f.location.as_deref().unwrap_or("-"),
                                f.message,
                                f.suggestion
                            );
                        }
                        export_fsck_text = Some(text);
                    }
                });
            }
            if let Some(text) = export_fsck_text
                && let Some(path) = save_as("文件系统体检报告.txt")
            {
                if let Err(e) = save(&path, text.as_bytes()) {
                    self.dialog = Some(("保存未完成".into(), e.to_string()));
                } else {
                    self.toast("体检报告已导出", true);
                }
            }
        });
        t.tip(
            ui,
            loc("严格只读检查 FAT12/16/32、exFAT、NTFS 与 ext2/3/4 的引导副本、分配表、MFT/位图与目录树完整性，绝不改写原盘。"),
        );
        if let Some((pn, ref rep)) = self.edit.fsck {
            ui.add_space(6.);
            ui.horizontal_wrapped(|ui| {
                t.badge(
                    ui,
                    format!(
                        "分区 #{pn} ({}) · {}",
                        rep.fs,
                        if rep.healthy { "一致性检查通过" } else { "检测到结构异常" }
                    ),
                    if rep.healthy { t.green } else { t.danger },
                    if rep.healthy { t.mint } else { t.danger_bg },
                );
            });
            ui.add_space(5.);
            let w = ui.available_width();
            let cols = if w < 620. { 2. } else { 4. };
            let mw = ((w - (cols - 1.) * 10.) / cols).max(125.);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(10., 8.);
                t.metric_card(
                    ui,
                    mw,
                    "严重错误",
                    &rep.summary.critical.to_string(),
                    if rep.summary.critical == 0 { "无严重结构损坏" } else { "建议立即只读备份" },
                    if rep.summary.critical == 0 { t.green } else { t.danger },
                );
                t.metric_card(
                    ui,
                    mw,
                    "告警事项",
                    &rep.summary.warnings.to_string(),
                    &format!("信息提示 {} 项", rep.summary.info),
                    if rep.summary.warnings == 0 { t.info } else { t.alert },
                );
                t.metric_card(
                    ui,
                    mw,
                    "已核查对象",
                    &format!("{} 文件", rep.summary.files_checked),
                    &format!("{} 个目录", rep.summary.directories_checked),
                    t.accent,
                );
                t.metric_card(
                    ui,
                    mw,
                    "异常簇统计",
                    &format!("孤立 {}", rep.summary.orphan_clusters),
                    &format!(
                        "交叉 {} · 坏簇 {}",
                        rep.summary.cross_linked_clusters, rep.summary.bad_clusters
                    ),
                    if rep.summary.cross_linked_clusters > 0 || rep.summary.bad_clusters > 0 {
                        t.danger
                    } else {
                        t.green
                    },
                );
            });
            if !rep.findings.is_empty() {
                ui.add_space(6.);
                ScrollArea::vertical()
                    .id_salt("fsck_findings")
                    .max_height(260.)
                    .show(ui, |ui| {
                        for f in &rep.findings {
                            let (slbl, fg, bg) = match f.severity {
                                layout::Severity::Critical => ("严重", t.danger, t.danger_bg),
                                layout::Severity::Warning => ("警告", t.alert, t.warm),
                                layout::Severity::Info => ("信息", t.info, t.info_bg),
                            };
                            Frame::new()
                                .fill(t.low)
                                .corner_radius(8)
                                .stroke(Stroke::new(0.8_f32, fg.gamma_multiply(0.32)))
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal_wrapped(|ui| {
                                        t.badge(ui, slbl, fg, bg);
                                        ui.label(strong(&f.code, 13., t.text));
                                        if let Some(loc_s) = &f.location {
                                            t.pill(ui, loc_s, t.muted, t.card);
                                        }
                                    });
                                    ui.label(txt(&f.message, 13.5, t.text));
                                    if !f.suggestion.is_empty() {
                                        t.tip(ui, format!("建议：{}", f.suggestion));
                                    }
                                });
                            ui.add_space(4.);
                        }
                    });
            }
        }
    }
}
