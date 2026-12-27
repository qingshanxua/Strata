use super::*;
pub(super) struct Inspector {
    pub speed: speed::Speed,
    pub lba: String,
    pub raw: Option<(u64, Vec<u8>)>,
    count: String,
    at: String,
    patch: String,
    needle: String,
    format: usize,
    pub matches: Vec<u64>,
    pub alloc: Option<volumes::Allocation>,
    pub report: Option<(scan::Report, u32)>,
    pub rescue_map: Option<strata::rescue::Heatmap>,
    pub health: Vec<(String, String)>,
    pub tab: usize,
    range: String,
    length: String,
    block: u32,
    show_bytes: usize,
    pub edit_tab: usize,
    fill_len: String,
    fill: String,
    bookmarks: Vec<u64>,
    hit: u64,
    show_more: bool,
    back: String,
}
impl Default for Inspector {
    fn default() -> Self {
        Self {
            speed: Default::default(),
            lba: "0".into(),
            raw: None,
            count: "1".into(),
            at: "0".into(),
            patch: String::new(),
            needle: String::new(),
            format: 0,
            matches: vec![],
            alloc: None,
            report: None,
            rescue_map: None,
            health: vec![],
            tab: 0,
            range: String::new(),
            length: "64".into(),
            block: 1024,
            show_bytes: 0,
            edit_tab: 0,
            fill_len: "512".into(),
            fill: "00".into(),
            bookmarks: vec![],
            hit: u64::MAX,
            show_more: false,
            back: String::new(),
        }
    }
}
impl Inspector {
    pub fn reset_data(&mut self) {
        self.raw = None;
        self.matches.clear();
        self.alloc = None;
        self.report = None;
        self.at = "0".into();
        self.range.clear();
        self.hit = u64::MAX;
    }
}
impl App {
    pub(super) fn read_sector(&mut self) {
        self.action(|app| {
            let d = app.require()?;
            let sec = d.sector as u64;
            let at = quantity(&app.inspect.lba)?
                .checked_mul(sec)
                .context("扇区地址过大")?;
            let count = quantity(&app.inspect.count)?;
            ensure!(
                (1..=128).contains(&count) && at < d.len,
                "读取范围无效，每次最多读取 128 个扇区"
            );
            let len = (sec * count).min(d.len - at).min(1 << 20) as usize;
            app.job("读取扇区", move |m| {
                Ok(Outcome::Bytes(
                    at,
                    read_at(&mut d.source.open(m)?, at, len)?,
                ))
            });
            Ok(())
        })
    }
    pub(super) fn sectors(&mut self, ui: &mut Ui) {
        let t = self.t;
        let d = self.require().unwrap();
        let ss = d.sector as u64;
        card(ui, t, 16, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(txt(loc("绝对 LBA"), 13., t.muted));
                let enter = field(ui, &mut self.inspect.lba, 126., "0").lost_focus()
                    && ui.input(|i| i.key_pressed(Key::Enter));
                ui.label(txt(loc("扇区数"), 13., t.muted));
                field(ui, &mut self.inspect.count, 56., "1");
                if enter || t.primary(ui, "读取") {
                    self.inspect.hit = u64::MAX;
                    self.read_sector()
                }
                if t.mini(ui, Icon::Left, "上一扇区") {
                    self.inspect.lba = quantity(&self.inspect.lba)
                        .unwrap_or(0)
                        .saturating_sub(1)
                        .to_string();
                    self.read_sector()
                }
                if t.mini(ui, Icon::Right, "下一扇区") {
                    self.inspect.lba = quantity(&self.inspect.lba)
                        .unwrap_or(0)
                        .saturating_add(1)
                        .min((d.len - 1) / ss)
                        .to_string();
                    self.read_sector()
                }
                if t.btn(ui, "MBR (0)") {
                    self.inspect.lba = "0".into();
                    self.read_sector()
                }
                if d.scheme == "GPT" && t.btn(ui, "GPT 头 (1)") {
                    self.inspect.lba = "1".into();
                    self.read_sector()
                }
                if t.btn(ui, "分区起点") {
                    self.inspect.lba = (d.range(self.part).unwrap().start / ss).to_string();
                    self.read_sector()
                }
                if let Ok(sp) = d.range(self.part)
                    && sp.len >= ss
                    && t.btn(ui, "末扇区")
                {
                    self.inspect.lba = ((sp.start + sp.len - ss) / ss).to_string();
                    self.read_sector()
                }
                if t.btn(ui, "加书签")
                    && let Ok(n) = quantity(&self.inspect.lba)
                    && !self.inspect.bookmarks.contains(&n)
                {
                    self.inspect.bookmarks.push(n)
                }
            });
            if !self.inspect.bookmarks.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(txt(loc("书签"), 13., t.muted));
                    for n in self.inspect.bookmarks.clone() {
                        if ui.link(n.to_string()).clicked() {
                            self.inspect.lba = n.to_string();
                            self.read_sector()
                        }
                    }
                    if t.mini(ui, Icon::Close, "清空书签") {
                        self.inspect.bookmarks.clear()
                    }
                });
            }
            if let Some((at, data)) = &self.inspect.raw {
                let at = *at;
                ui.horizontal_wrapped(|ui| {
                    t.tip(
                        ui,
                        format!(
                            "绝对字节 {} 到 {}   ·   {} B / 扇区",
                            at,
                            at + data.len() as u64 - 1,
                            ss
                        ),
                    );
                    right(ui, |ui| {
                        if t.btn(ui, "导出范围")
                            && let Some(path) = save_as(&format!("Sector-{}.bin", at / ss))
                        {
                            let v = data.clone();
                            let disk = d.clone();
                            if let Err(e) = disk.source.protect(&path).and_then(|_| save(&path, &v))
                            {
                                self.dialog = Some(("导出未完成".into(), format!("{e:#}")))
                            } else {
                                self.notice = Some(Notice {
                                    msg: "已保存扇区范围".into(),
                                    ok: true,
                                    at: Instant::now(),
                                })
                            }
                        }
                        if t.btn(ui, "复制 HEX") {
                            ui.ctx().copy_text(hex(data));
                        }
                    });
                });
                let (head, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 20.), Sense::hover());
                let step = ((head.width() - 277.) / 16.).clamp(19., 31.);
                let base = head.left() + 136.;
                let p = ui.painter();
                label(
                    p,
                    pos2(head.left() + 9., head.center().y),
                    Align2::LEFT_CENTER,
                    loc("绝对偏移"),
                    font(12.),
                    t.muted,
                );
                for j in 0..16 {
                    let x = base + j as f32 * step + if j >= 8 { 8. } else { 0. };
                    label(
                        p,
                        pos2(x, head.center().y),
                        Align2::CENTER_CENTER,
                        format!("{j:02X}"),
                        FontId::monospace(12.),
                        t.muted,
                    );
                }
                label(
                    p,
                    pos2(base + 16. * step + 13., head.center().y),
                    Align2::LEFT_CENTER,
                    "ASCII",
                    FontId::monospace(13.),
                    t.muted,
                );
                let mut selected = None;
                let hit = self.inspect.hit;
                let max_h = if ui.ctx().screen_rect().height() < 730. {
                    196.
                } else {
                    292.
                };
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.;
                    let mut scroll = ScrollArea::vertical()
                        .id_salt(("hex", at))
                        .max_height(max_h)
                        .auto_shrink([false, true]);
                    if self.inspect.show_bytes > 0 {
                        scroll = scroll.vertical_scroll_offset(
                            (self.inspect.show_bytes / 16).saturating_sub(2) as f32 * 21.,
                        );
                        self.inspect.show_bytes = 0;
                    }
                    scroll.show_rows(ui, 21., data.len().div_ceil(16), |ui, range| {
                        for i in range {
                            let (r, res) = ui.allocate_exact_size(
                                vec2(ui.available_width(), 21.),
                                Sense::click(),
                            );
                            let p = ui.painter();
                            let row = at + i as u64 * 16;
                            let ch = &data[i * 16..(i * 16 + 16).min(data.len())];
                            if res.hovered() || (row..row + 16).contains(&hit) {
                                p.rect_filled(r, 3, t.tint);
                            } else if i % 2 == 0 {
                                p.rect_filled(r, 3, t.low);
                            }
                            label(
                                p,
                                pos2(r.left() + 9., r.center().y),
                                Align2::LEFT_CENTER,
                                format!("{row:012X}"),
                                FontId::monospace(13.),
                                t.muted,
                            );
                            let mut ascii = String::new();
                            for (j, &byte) in ch.iter().enumerate() {
                                let x = base + j as f32 * step + if j >= 8 { 8. } else { 0. };
                                let color = if hit == row + j as u64 {
                                    p.rect_filled(
                                        Rect::from_center_size(
                                            pos2(x, r.center().y),
                                            vec2(20., 20.),
                                        ),
                                        3,
                                        BLUE,
                                    );
                                    Color32::WHITE
                                } else if byte == 0 {
                                    t.muted.gamma_multiply(0.63)
                                } else if byte == 255 {
                                    t.alert
                                } else {
                                    t.text
                                };
                                label(
                                    p,
                                    pos2(x, r.center().y),
                                    Align2::CENTER_CENTER,
                                    format!("{byte:02X}"),
                                    FontId::monospace(14.),
                                    color,
                                );
                                ascii.push(if (32..127).contains(&byte) {
                                    byte as char
                                } else {
                                    '.'
                                });
                                if res.clicked()
                                    && res
                                        .interact_pointer_pos()
                                        .is_some_and(|pt| (pt.x - x).abs() < step / 2.)
                                {
                                    selected = Some(i * 16 + j)
                                }
                            }
                            label(
                                p,
                                pos2(base + 16. * step + 13., r.center().y),
                                Align2::LEFT_CENTER,
                                ascii,
                                FontId::monospace(13.),
                                t.green,
                            );
                        }
                    });
                });
                if let Some(i) = selected {
                    self.inspect.hit = at + i as u64;
                    self.inspect.at = i.to_string();
                    self.inspect.patch = format!("{:02X}", data[i]);
                }
                if self.inspect.hit >= at && self.inspect.hit < at + data.len() as u64 {
                    let b = &data[(self.inspect.hit - at) as usize..];
                    ui.add_space(4.);
                    Frame::new()
                        .fill(t.low)
                        .corner_radius(8)
                        .stroke(Stroke::new(0.85_f32, t.border))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                t.badge(
                                    ui,
                                    format!("偏移 0x{:X} ({})", self.inspect.hit, self.inspect.hit),
                                    t.accent,
                                    t.tint,
                                );
                                // 常见磁盘/引导扇区特征识别
                                if data.len() >= 512 && data[510] == 0x55 && data[511] == 0xAA {
                                    t.badge(ui, "0x55AA 有效引导签名", t.green, t.mint);
                                }
                                if data.len() >= 8 && &data[0..8] == b"EFI PART" {
                                    t.badge(ui, "GPT 分区表头", t.green, t.mint);
                                }
                                if data.len() >= 11 && &data[3..11] == b"NTFS    " {
                                    t.badge(ui, "NTFS 引导扇区", t.info, t.info_bg);
                                }
                                if data.len() >= 11 && &data[3..11] == b"EXFAT   " {
                                    t.badge(ui, "exFAT 引导扇区", t.info, t.info_bg);
                                }
                                if data.len() >= 90 && (&data[82..87] == b"FAT32" || &data[54..57] == b"FAT") {
                                    t.badge(ui, "FAT 引导扇区", t.info, t.info_bg);
                                }
                            });
                            ui.add_space(4.);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(14., 4.);
                                ui.label(txt(format!("u8: {} (i8: {})", b[0], b[0] as i8), 12.5, t.text));
                                if b.len() >= 2 {
                                    ui.label(txt(
                                        format!(
                                            "u16 LE: {}  BE: {}",
                                            u16::from_le_bytes(b[..2].try_into().unwrap()),
                                            u16::from_be_bytes(b[..2].try_into().unwrap())
                                        ),
                                        12.5,
                                        t.text,
                                    ));
                                }
                                if b.len() >= 4 {
                                    ui.label(txt(
                                        format!(
                                            "u32 LE: {}  BE: {}",
                                            u32::from_le_bytes(b[..4].try_into().unwrap()),
                                            u32::from_be_bytes(b[..4].try_into().unwrap())
                                        ),
                                        12.5,
                                        t.text,
                                    ));
                                }
                                if b.len() >= 8 {
                                    ui.label(txt(
                                        format!(
                                            "u64 LE: {}",
                                            u64::from_le_bytes(b[..8].try_into().unwrap())
                                        ),
                                        12.5,
                                        t.text,
                                    ));
                                }
                            });
                        });
                }
            } else {
                ui.add_space(11.);
                t.tip(
                    ui,
                    loc("读取后点击任意字节查看整数值。可输入十进制或以 0x 开头的十六进制数。"),
                )
            }
        });
        ui.add_space(6.);
        card(ui, t, 15, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, name) in ["查找", "修改字节", "填充范围", "导入原始数据"]
                    .iter()
                    .enumerate()
                {
                    if t.tab(ui, self.inspect.edit_tab == i, name) {
                        self.inspect.edit_tab = i
                    }
                }
            });
            if self.inspect.edit_tab == 0 {
                ui.horizontal_wrapped(|ui| {
                    combo(
                        ui,
                        "encoding",
                        &mut self.inspect.format,
                        &[(0, "十六进制"), (1, "UTF-8"), (2, "UTF-16 LE"), (3, "GBK")],
                    );
                    field(ui, &mut self.inspect.needle, 316., "十六进制或文本（支持 !00 反选）");
                    if t.button(ui, Icon::Search, "在所选范围查找", true).clicked() {
                        self.action(|app| {
                            let v = app.inspect.needle.trim();
                            let negate = app.inspect.format == 0 && v.starts_with('!');
                            let pattern = match app.inspect.format {
                                0 => decode_hex(v.trim_start_matches('!'))?,
                                1 => v.as_bytes().to_vec(),
                                2 => v.encode_utf16().flat_map(|c| c.to_le_bytes()).collect(),
                                _ => encoding_rs::GBK.encode(v).0.to_vec(),
                            };
                            if negate {
                                ensure!(pattern.len() == 1, "不等于模式仅支持单字节，例如 !00 或 !FF");
                            }
                            let s = d.range(app.part)?;
                            app.job("查找字节", move |m| {
                                let mut reader = d.source.open(m)?;
                                if negate {
                                    use std::io::{Read, Seek, SeekFrom};
                                    let target = pattern[0];
                                    let mut found = Vec::new();
                                    let mut buf = vec![0u8; 1 << 20];
                                    let mut off = 0u64;
                                    m.begin("查找不等于指定字节的位置", s.len, true);
                                    reader.seek(SeekFrom::Start(s.start))?;
                                    while off < s.len && found.len() < 10000 {
                                        m.check()?;
                                        let n = (s.len - off).min(buf.len() as u64) as usize;
                                        reader.read_exact(&mut buf[..n])?;
                                        for (i, &byte) in buf[..n].iter().enumerate() {
                                            if byte != target {
                                                found.push(s.start + off + i as u64);
                                                if found.len() >= 10000 {
                                                    break;
                                                }
                                            }
                                        }
                                        off += n as u64;
                                        m.progress(off, s.len);
                                    }
                                    Ok(Outcome::Found(found))
                                } else {
                                    Ok(Outcome::Found(scan::find(
                                        &mut reader,
                                        s,
                                        &pattern,
                                        10000,
                                        m,
                                    )?))
                                }
                            });
                            Ok(())
                        });
                    }
                });
                if !self.inspect.matches.is_empty() {
                    let mut goto = None;
                    ui.horizontal_wrapped(|ui| {
                        t.tip(ui, format!("匹配 {} 处", self.inspect.matches.len()));
                        for n in self.inspect.matches.iter().take(10) {
                            if ui.link(format!("0x{n:X}")).clicked() {
                                goto = Some(*n)
                            }
                        }
                        if self.inspect.matches.len() > 10 {
                            ComboBox::from_id_salt("allmatches")
                                .selected_text("更多…")
                                .show_ui(ui, |ui| {
                                    for &n in &self.inspect.matches {
                                        if ui.link(format!("0x{n:X}")).clicked() {
                                            goto = Some(n);
                                            ui.close_menu();
                                        }
                                    }
                                });
                        }
                    });
                    if let Some(at) = goto {
                        self.inspect.hit = at;
                        self.inspect.lba = (at / ss).to_string();
                        self.inspect.at = (at % ss).to_string();
                        self.inspect.show_bytes = (at % ss) as usize;
                        self.read_sector()
                    }
                }
            } else {
                let s = &mut self.inspect;
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("相对当前读取起点的字节"));
                    field(ui, &mut s.at, 92., "0");
                    match s.edit_tab {
                        1 => {
                            field(ui, &mut s.patch, 245., "十六进制字节");
                        }
                        2 => {
                            ui.label(loc("长度 B"));
                            field(ui, &mut s.fill_len, 88., "512");
                            ui.label(loc("值"));
                            field(ui, &mut s.fill, 62., "00");
                        }
                        _ => {}
                    }
                });
                if s.edit_tab == 3 {
                    choose(ui, t, &mut s.back, "从普通原始文件写入副本")
                }
                t.tip(
                    ui,
                    loc("位置相对上方已读取的数据起点。编辑会生成新 RAW 文件，不会直接写回原盘。"),
                );
                if t.primary(ui, "加入变更") {
                    self.action(|app| {
                        let v = &app.inspect;
                        let start = v
                            .raw
                            .as_ref()
                            .context("请先读取目标扇区")?
                            .0
                            .checked_add(quantity(&v.at)?)
                            .context("偏移量过大")?;
                        let edit = match v.edit_tab {
                            1 => {
                                let a = decode_hex(&v.patch)?;
                                Span::new(start, a.len() as u64, d.len)?;
                                Edit::Patch(start, a)
                            }
                            2 => {
                                let a = decode_hex(&v.fill)?;
                                ensure!(a.len() == 1, "请输入一个字节");
                                Edit::Fill(Span::new(start, quantity(&v.fill_len)?, d.len)?, a[0])
                            }
                            _ => {
                                let src = Stamp::capture(picked(&v.back)?)?;
                                let n = src.open()?.metadata()?.len();
                                Edit::RestoreRange(Span::new(start, n, d.len)?, src)
                            }
                        };
                        app.queue_op(edit);
                        Ok(())
                    })
                }
            }
        });
        self.queue_ui(ui);
    }
    pub(super) fn diagnose(&mut self, ui: &mut Ui) {
        let t = self.t;
        if self.inspect.tab != 4 && self.current().is_some() {
            self.common(ui);
        }
        card(ui, t, 18, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, name) in [
                    (0, "读取检测"),
                    (1, "读取测速"),
                    (4, "文件测速"),
                    (2, "S.M.A.R.T."),
                    (3, "簇分配图"),
                ] {
                    if t.tab(ui, self.inspect.tab == i, name) {
                        self.inspect.tab = i
                    }
                }
            });
            t.line(ui);
            if self.inspect.tab == 4 {
                self.file_speed(ui);
                return;
            }
            let Some(d) = self.current().cloned() else {
                t.tip(
                    ui,
                    loc("打开镜像或选择设备后可读取检测。文件测速可独立选择本地目录。"),
                );
                if t.btn(ui, "选择磁盘") {
                    self.go(Page::Home)
                }
                return;
            };
            match self.inspect.tab {
                0 | 1 => {
                    let speed = self.inspect.tab == 1;
                    let sector = d.sector;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(loc("相对起点 MiB"));
                        field(ui, &mut self.inspect.range, 88., "0");
                        ui.label(loc("长度 MiB"));
                        field(ui, &mut self.inspect.length, 96., "到末尾");
                        ui.label(loc("块"));
                        combo(
                            ui,
                            "chunk",
                            &mut self.inspect.block,
                            &[
                                (4, "4 KiB"),
                                (64, "64 KiB"),
                                (256, "256 KiB"),
                                (1024, "1 MiB"),
                                (4096, "4 MiB"),
                            ],
                        );
                    });
                    if d.source.physical().is_some() {
                        t.note(ui,loc("疑似故障的介质请先抢救数据。完整扫描会增加读取负载，此处只读，不执行坏道写入修复。"))
                    } else {
                        t.tip(ui,loc("镜像测试反映文件、缓存和宿主存储的综合表现，不能据此判断源硬件状况。"))
                    }
                    ui.horizontal_wrapped(|ui| {
                        if t.button(
                            ui,
                            Icon::Play,
                            if speed {
                                "开始读取测速"
                            } else {
                                "开始检测"
                            },
                            true,
                        )
                        .clicked()
                        {
                            self.action(|app| {
                                let s = d.range(app.part)?;
                                let from = opt_mib(&app.inspect.range, 0)?;
                                ensure!(from < s.len, "起点越界");
                                let length = opt_mib(&app.inspect.length, s.len - from)?;
                                let range = Span::new(
                                    s.start + from,
                                    length.min(s.len - from),
                                    s.start + s.len,
                                )?;
                                let o = scan::Options {
                                    sector: d.sector,
                                    block: app.inspect.block as usize * 1024,
                                    skip: !speed,
                                    ..Default::default()
                                };
                                app.job(
                                    if speed {
                                        "顺序读取测速"
                                    } else {
                                        "只读介质检测"
                                    },
                                    move |m| {
                                        let mut r = d.source.open(m)?;
                                        let rep = scan::walk(&mut r, range, None, &o, m)?;
                                        Ok(Outcome::Check(rep, d.sector, None))
                                    },
                                );
                                Ok(())
                            })
                        }
                        if t.btn(ui, "设为全部范围") {
                            self.inspect.range.clear();
                            self.inspect.length.clear()
                        }
                        if t.btn(ui, "导入报告")
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("检测报告 JSON", &["json"])
                                .pick_file()
                        {
                            self.action(|app| {
                                let data = read_limited(&path, 32 << 20)?;
                                let rep: scan::Report = serde_json::from_slice(&data)?;
                                app.inspect.report = Some((rep, sector));
                                app.toast("已载入坏块与读取检测报告", true);
                                Ok(())
                            });
                        }
                        if t.btn(ui, "导入坏块图")
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("救援记录或坏块报告", &["srs", "json"])
                                .pick_file()
                        {
                            self.action(|app| {
                                if path
                                    .extension()
                                    .is_some_and(|e| e.eq_ignore_ascii_case("srs"))
                                {
                                    app.job("解析救援坏块热力图", move |m| {
                                        let snap = strata::rescue::Snapshot::open(&path, m)?;
                                        Ok(Outcome::RescueMap(snap.heatmap(1024)?))
                                    });
                                } else {
                                    let map = strata::rescue::Snapshot::load_report_json(&path)?;
                                    app.inspect.rescue_map = Some(map);
                                    app.toast("已载入坏块分布热力图", true);
                                }
                                Ok(())
                            });
                        }
                        if self.inspect.report.is_some() && t.btn(ui, "复位清除") {
                            self.inspect.report = None;
                            self.toast("已复位清除本次坏块与检测记录", true);
                        }
                    });
                }
                2 => {
                    if let Some(device) = d.source.physical() {
                        let p = device.clone();
                        ui.horizontal(|ui| {
                            if t.primary(ui, "读取设备日志") {
                                self.job("读取 S.M.A.R.T.", move |_| {
                                    Ok(Outcome::Info(p.health()?))
                                })
                            }
                            t.tip(ui, format!("{}   ·   固件 {}", device.bus, device.firmware));
                        });
                        t.tip(
                            ui,
                            loc("原始属性含义依厂商而异。健康信息仅供参考，不能代替数据备份。"),
                        );
                        if !self.inspect.health.is_empty() {
                            t.line(ui);
                            // SMART 核心健康指标 KPI 卡片网格
                            let find_metric = |keys: &[&str]| -> Option<(&str, &str)> {
                                self.inspect.health.iter().find_map(|(k, v)| {
                                    keys.iter()
                                        .any(|pat| k.contains(pat))
                                        .then_some((k.as_str(), v.as_str()))
                                })
                            };
                            let mut cards: Vec<(&str, String, String, Color32)> = Vec::new();
                            if let Some((k, v)) = find_metric(&["温度", "Temperature"]) {
                                let hot = v
                                    .chars()
                                    .take_while(|c| c.is_ascii_digit())
                                    .collect::<String>()
                                    .parse::<u32>()
                                    .is_ok_and(|deg| deg >= 55);
                                cards.push((
                                    k,
                                    v.into(),
                                    if hot { "温度偏高，注意散热" } else { "温度处于常规范围" }.into(),
                                    if hot { t.alert } else { t.green },
                                ));
                            }
                            if let Some((k, v)) = find_metric(&["已用寿命", "健康", "可用备用", "磨损"]) {
                                let warn = v.contains("预警") || v.contains("异常") || v.contains("警告");
                                cards.push((
                                    k,
                                    v.into(),
                                    if warn { "建议立即备份重要数据" } else { "媒体健康指标正常" }.into(),
                                    if warn { t.danger } else { t.green },
                                ));
                            }
                            if let Some((k, v)) = find_metric(&["通电", "开机", "小时"]) {
                                cards.push((k, v.into(), "累计运行时长".into(), t.info));
                            }
                            if let Some((k, v)) = find_metric(&["重映射", "待处理", "不可纠正", "介质错误", "错误"]) {
                                let bad = v != "0" && !v.starts_with("0 ") && !v.contains("无");
                                cards.push((
                                    k,
                                    v.into(),
                                    if bad { "检测到非零介质错误计数" } else { "零错误计数" }.into(),
                                    if bad { t.danger } else { t.green },
                                ));
                            }
                            if !cards.is_empty() {
                                let w = ui.available_width();
                                let n = (cards.len() as f32).min(4.);
                                let mw = ((w - (n - 1.) * 10.) / n).max(145.);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = vec2(10., 8.);
                                    for (title, val, sub, acc) in &cards {
                                        t.metric_card(ui, mw, title, val, sub, *acc);
                                    }
                                });
                                ui.add_space(6.);
                            }
                            Grid::new("smart_table")
                                .num_columns(2)
                                .spacing([42., 9.])
                                .show(ui, |ui| {
                                    for (k, v) in &self.inspect.health {
                                        ui.label(txt(k, 14., t.muted));
                                        ui.label(strong(v, 14., t.text));
                                        ui.end_row()
                                    }
                                });
                        }
                    } else {
                        t.tip(ui,loc("自监测日志来自物理设备。镜像文件仅可进行读取检测、测速和簇分配分析。"))
                    }
                }
                _ => {
                    ui.horizontal_wrapped(|ui| {
                        if t.primary(ui, "分析所选卷") {
                            self.action(|app| {
                                let s = d.range(app.part)?;
                                app.job("分析簇分配", move |m| {
                                    let mut r = d.source.open(m)?;
                                    m.begin("读取卷分配表", 0, true);
                                    let a = volumes::allocation_with_progress(
                                        &mut r,
                                        s.start,
                                        s.len,
                                        1024,
                                        &m.stop,
                                        |a, b| {
                                            m.progress(a, b);
                                        },
                                    )?;
                                    Ok(Outcome::Allocation(a))
                                });
                                Ok(())
                            })
                        }
                        t.tip(
                            ui,
                            loc("颜色越深，区间内分配比例越高。保留区计入已使用范围。"),
                        );
                    });
                    if let Some(a) = &self.inspect.alloc {
                        t.tip(
                            ui,
                            format!(
                                "{}   ·   分配单元 {}   ·   已用 {}   ·   空闲 {}",
                                a.fs,
                                bytes(a.block_size as u64),
                                bytes(a.used_bytes),
                                bytes(a.free_bytes)
                            ),
                        );
                        let (r, res) = ui
                            .allocate_exact_size(vec2(ui.available_width(), 310.), Sense::hover());
                        let cols = 64;
                        let dx = r.width() / cols as f32;
                        let dy = r.height() / a.bins.len().div_ceil(cols).max(1) as f32;
                        for (i, v) in a.bins.iter().enumerate() {
                            let bound = Rect::from_min_size(
                                r.min + vec2((i % cols) as f32 * dx, (i / cols) as f32 * dy),
                                vec2(dx, dy),
                            )
                            .shrink(1.);
                            ui.painter().rect_filled(bound, 2, t.border);
                            ui.painter().rect_filled(bound, 2, BLUE.gamma_multiply(*v));
                            if res.hover_pos().is_some_and(|q| bound.contains(q)) {
                                res.clone().on_hover_text(format!(
                                    "区间 {}  已分配 {:.2}%",
                                    i + 1,
                                    v * 100.
                                ));
                            }
                        }
                        for warning in &a.warnings {
                            t.note(ui, warning);
                        }
                    }
                }
            }
        });
        if self.inspect.tab < 2 && self.inspect.report.is_some() {
            ui.add_space(6.);
            self.report_ui(ui)
        }
        if self.inspect.tab < 2
            && let Some(map) = self.inspect.rescue_map.clone()
        {
            ui.add_space(6.);
            card(ui, t, 16, |ui| self.draw_rescue_heatmap(ui, &map));
        }
    }
    pub(super) fn draw_rescue_heatmap(&mut self, ui: &mut Ui, map: &strata::rescue::Heatmap) {
        let t = self.t;
        let mut jump_lba: Option<u64> = None;
        let mut clear_map = false;
        ui.horizontal_wrapped(|ui| {
            t.section(ui, "坏块分布与救援热力图");
            t.pill(ui, format!("完好 {}", bytes(map.good_bytes)), t.green, t.mint);
            if map.bad_bytes > 0 {
                t.pill(ui, format!("坏区 {}", bytes(map.bad_bytes)), t.danger, t.danger_bg);
            }
            if map.pending_bytes > 0 {
                t.pill(ui, format!("待读 {}", bytes(map.pending_bytes)), t.muted, t.low);
            }
            right(ui, |ui| {
                if t.btn(ui, "复位热力图") {
                    clear_map = true;
                }
            });
        });
        ui.add_space(4.);
        let cols = 64usize;
        let rows = map.cells.len().div_ceil(cols).max(1);
        let cell_h = 9.5f32;
        let (area, res) = ui.allocate_exact_size(
            vec2(ui.available_width(), rows as f32 * cell_h),
            Sense::click(),
        );
        let cw = area.width() / cols as f32;
        let palette = [
            t.border,        // 0 Pending
            rgb(0x2fb593),   // 1 Healthy
            rgb(0x4c96e0),   // 2 Slow/Recovered
            rgb(0xe89038),   // 3 Trimming/PartialBad
            rgb(0xc42b1c),   // 4 Bad
        ];
        let names = ["待读取", "健康完好", "慢速/已救回", "局部坏区", "严重坏区"];
        let ss = u64::from(map.sector_size.max(512));
        let mut hovered = None;
        for (i, &code) in map.cells.iter().enumerate() {
            let pos = area.min + vec2((i % cols) as f32 * cw, (i / cols) as f32 * cell_h);
            let rect = Rect::from_min_size(pos, vec2((cw - 1.3).max(1.5), cell_h - 1.5));
            ui.painter().rect_filled(rect, 1.5, palette[code.min(4) as usize]);
            if res.hover_pos().is_some_and(|pt| rect.contains(pt)) {
                hovered = Some((i, code));
                ui.painter().rect_stroke(rect.expand(0.5), 2., Stroke::new(1.4_f32, t.text), StrokeKind::Outside);
            }
        }
        if let Some((i, code)) = hovered {
            let ratio = map.bad_ratio.get(i).copied().unwrap_or(0.) * 100.;
            let start_lba = i as u64 * map.bin_bytes / ss;
            let end_lba = ((i as u64 + 1) * map.bin_bytes / ss).saturating_sub(1);
            if res.clicked() {
                jump_lba = Some(start_lba);
            }
            res.on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!(
                    "热力格 #{} / {}\nLBA {} – {}\n状态: {} · 坏块占比 {:.1}%\n点击跳转扇区编辑器",
                    i + 1,
                    map.bins,
                    start_lba,
                    end_lba,
                    names[code.min(4) as usize],
                    ratio
                ));
        }
        ui.horizontal_wrapped(|ui| {
            for (idx, lbl) in names.iter().enumerate() {
                let (b, _) = ui.allocate_exact_size(vec2(9., 9.), Sense::hover());
                ui.painter().rect_filled(b, 2, palette[idx]);
                ui.label(txt(loc(*lbl), 12., t.muted));
            }
            t.tip(ui, format!("共 {} 处错误区段", map.regions.len()));
        });
        if !map.regions.is_empty() {
            ScrollArea::vertical()
                .id_salt("rescue_regions")
                .max_height(130.)
                .show(ui, |ui| {
                    for reg in map.regions.iter().take(40) {
                        ui.horizontal_wrapped(|ui| {
                            t.badge(ui, &reg.status, t.danger, t.danger_bg);
                            ui.label(txt(
                                format!(
                                    "LBA {} – {}  ({})  ·  重试 {} 次",
                                    reg.start_lba,
                                    reg.end_lba,
                                    bytes(reg.len),
                                    reg.retry_attempts
                                ),
                                12.5,
                                t.text,
                            ));
                            if ui.link(loc("定位扇区")).clicked() {
                                jump_lba = Some(reg.start_lba);
                            }
                        });
                    }
                });
        }
        if clear_map {
            self.inspect.rescue_map = None;
            self.storage.rescue_report = None;
        } else if let Some(lba) = jump_lba {
            self.go(Page::Sectors);
            self.inspect.lba = lba.to_string();
            self.read_sector();
        }
    }
    pub(super) fn report_ui(&mut self, ui: &mut Ui) {
        let t = self.t;
        let Some((r, ss)) = self.inspect.report.clone() else {
            return;
        };
        let mut jump_lba: Option<u64> = None;
        let mut do_reset = false;
        card(ui, t, 16, |ui| {
            ui.horizontal_wrapped(|ui| {
                t.section(ui, "健康检测与坏块分析报告");
                t.pill(ui, bytes(r.bytes), t.accent, t.tint);
                t.pill(ui, format!("平均 {:.1} MiB/s", r.mib()), t.green, t.mint);
                if r.failed > 0 {
                    t.pill(ui, format!("坏块异常 {}", bytes(r.failed)), t.danger, t.danger_bg);
                } else {
                    t.pill(ui, "零读错", t.green, t.mint);
                }
                right(ui, |ui| {
                    if t.btn(ui, "复位记录") {
                        do_reset = true;
                    }
                    if t.btn(ui, "导出 CSV")
                        && let Some(path) = save_as("异常区间.csv")
                        && let Err(e) = save(&path, r.csv(ss).as_bytes())
                    {
                        self.dialog = Some(("保存未完成".into(), e.to_string()))
                    }
                    if t.btn(ui, "保存报告")
                        && let Some(path) = save_as("检测报告.json")
                        && let Err(e) = serde_json::to_vec_pretty(&r)
                            .map_err(anyhow::Error::from)
                            .and_then(|data| save(&path, &data))
                    {
                        self.dialog = Some(("保存未完成".into(), e.to_string()))
                    }
                });
            });
            ui.add_space(6.);
            let w = ui.available_width();
            let cols_kpi = if w < 640. { 2. } else { 4. };
            let mw = ((w - (cols_kpi - 1.) * 10.) / cols_kpi).max(125.);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(10., 8.);
                t.metric_card(ui, mw, "已扫描容量", &bytes(r.bytes), &format!("耗时 {:.2} s", r.elapsed), t.accent);
                t.metric_card(ui, mw, "平均读取吞吐", &format!("{:.1} MiB/s", r.mib()), &format!("采样 {} 点", r.speeds.len()), t.green);
                t.metric_card(
                    ui,
                    mw,
                    "最慢响应延迟",
                    &format!("{:.1} ms", r.max_ms),
                    &format!("LBA {}", r.slowest / (ss as u64)),
                    if r.max_ms >= 500. { t.danger } else if r.max_ms >= 100. { t.alert } else { t.info },
                );
                t.metric_card(
                    ui,
                    mw,
                    "异常 / 坏块",
                    &bytes(r.failed),
                    &format!("{} 段错误区", r.failures.len()),
                    if r.failed > 0 { t.danger } else { t.green },
                );
            });
            if !r.warning.is_empty() {
                ui.add_space(4.);
                t.note(ui, &r.warning)
            }
            if !r.speeds.is_empty() {
                ui.add_space(6.);
                home::plot(ui, t, &r.speeds, 118., "MiB/s");
            }
            if !r.cells.is_empty() {
                ui.add_space(6.);
                let colors = [
                    t.border,
                    rgb(0x2fb593),
                    rgb(0x4c96e0),
                    rgb(0xd4b238),
                    rgb(0xe89038),
                    rgb(0xe86438),
                    rgb(0xc42b1c),
                ];
                let labels = ["未测", "< 5 ms", "5–20 ms", "20–100 ms", "100–500 ms", "≥ 500 ms", "读错"];
                let cols = 80usize;
                let rows = r.cells.len().div_ceil(cols);
                let cell_h = 10.5f32;
                let (area, res) = ui.allocate_exact_size(
                    vec2(ui.available_width(), rows as f32 * cell_h),
                    Sense::click(),
                );
                let cw = area.width() / cols as f32;
                let bytes_per_cell = (r.bytes / r.cells.len().max(1) as u64).max(ss as u64);
                let mut hovered_cell = None;
                for (i, &s) in r.cells.iter().enumerate() {
                    let pos = area.min + vec2((i % cols) as f32 * cw, (i / cols) as f32 * cell_h);
                    let cell_rect = Rect::from_min_size(pos, vec2((cw - 1.4).max(1.5), cell_h - 1.5));
                    ui.painter().rect_filled(cell_rect, 1.5, colors[s.min(6) as usize]);
                    if res.hover_pos().is_some_and(|pt| cell_rect.contains(pt)) {
                        hovered_cell = Some((i, s));
                        ui.painter().rect_stroke(cell_rect.expand(0.5), 2., Stroke::new(1.5_f32, t.text), StrokeKind::Outside);
                    }
                }
                if let Some((ci, level)) = hovered_cell {
                    let est_start = ci as u64 * bytes_per_cell / ss as u64;
                    let est_end = ((ci as u64 + 1) * bytes_per_cell / ss as u64).saturating_sub(1);
                    if res.clicked() {
                        jump_lba = Some(est_start);
                    }
                    res.on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(format!(
                            "热力格 #{} / {}\nLBA {} – {}\n响应状态: {}\n点击跳转到扇区编辑器",
                            ci + 1,
                            r.cells.len(),
                            est_start,
                            est_end,
                            labels[level.min(6) as usize]
                        ));
                }
                // 延迟分布堆叠占比条 + 图例
                let total_blocks: u64 = r.hist.iter().sum::<u64>().max(1);
                let (bar_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.), Sense::hover());
                ui.painter().rect_filled(bar_r, 4, t.low);
                let mut cur_x = bar_r.left();
                for (i, &cnt) in r.hist.iter().enumerate() {
                    if cnt == 0 {
                        continue;
                    }
                    let bw = (bar_r.width() * (cnt as f64 / total_blocks as f64) as f32).max(2.);
                    let seg = Rect::from_min_size(pos2(cur_x, bar_r.top()), vec2(bw.min(bar_r.right() - cur_x), 8.));
                    ui.painter().rect_filled(seg, 2, colors[i + 1]);
                    cur_x += bw;
                }
                ui.horizontal_wrapped(|ui| {
                    for (i, s) in ["< 5 ms", "5–20", "20–100", "100–500", "≥ 500", "读错"]
                        .iter()
                        .enumerate()
                    {
                        let (boxr, _) = ui.allocate_exact_size(vec2(9., 9.), Sense::hover());
                        ui.painter().rect_filled(boxr, 2, colors[i + 1]);
                        let pct = r.hist[i] as f64 * 100. / total_blocks as f64;
                        ui.label(txt(format!("{s}  {} ({pct:.1}%)", r.hist[i]), 12., t.muted));
                    }
                });
                t.tip(
                    ui,
                    loc("每格显示对应区段最慢块等级，悬停查看 LBA 区间，点击可直达扇区编辑器定位。红色表示读取错误。"),
                );
            }
            if !r.sha256.is_empty() {
                ui.label(
                    RichText::new(format!("SHA-256  {}", r.sha256))
                        .monospace()
                        .size(13.),
                );
            }
            if !r.failures.is_empty() {
                ui.checkbox(
                    &mut self.inspect.show_more,
                    format!("查看 {} 段异常或差异", r.failures.len()),
                );
                if self.inspect.show_more {
                    for s in r.failures.iter().take(50) {
                        ui.horizontal(|ui| {
                            t.tip(ui, format!("字节 {} (LBA {})    长度 {} B", s.start, s.start / ss as u64, s.len));
                            if ui.link(loc("定位扇区")).clicked() {
                                jump_lba = Some(s.start / ss as u64);
                            }
                        });
                    }
                }
            }
        });
        if do_reset {
            self.inspect.report = None;
            self.toast("已复位清除检测报告", true);
        } else if let Some(lba) = jump_lba {
            self.go(Page::Sectors);
            self.inspect.lba = lba.to_string();
            self.read_sector();
        }
    }
}
