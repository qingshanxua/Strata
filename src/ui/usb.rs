use super::*;
use strata::usb::{self, Prepared, Target};

pub(super) struct Batch {
    pub chosen: BTreeSet<u32>,
    pub ready: Vec<Prepared>,
    templates: bool,
    mib: String,
    count: String,
    sector: u32,
    format: &'static str,
    gpt: bool,
    prefix: String,
}
impl Default for Batch {
    fn default() -> Self {
        Self {
            chosen: Default::default(),
            ready: Vec::new(),
            templates: true,
            mib: "128".into(),
            count: "2".into(),
            sector: 512,
            format: "exFAT",
            gpt: true,
            prefix: "STRATA".into(),
        }
    }
}
impl App {
    pub(super) fn usb_batch(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "批量准备 U 盘");
        t.tip(
            ui,
            loc("每个目标生成一份单分区 IMG，并回读分区表、文件系统和卷标。模板可直接打开检查。"),
        );
        let b = &mut self.batch;
        ui.horizontal_wrapped(|ui| {
            if t.tab(ui, b.templates, "按容量建模板") {
                b.templates = true
            }
            if !self.just_files && t.tab(ui, !b.templates, "选择可移除 U 盘") {
                b.templates = false
            }
        });
        if b.templates {
            ui.horizontal_wrapped(|ui| {
                ui.label(loc("容量 / MiB"));
                field(ui, &mut b.mib, 110., "128");
                ui.label(loc("数量"));
                field(ui, &mut b.count, 62., "1–32");
                for n in [512, 4096] {
                    ui.selectable_value(&mut b.sector, n, format!("{n} B"));
                }
            });
        } else {
            let mut found = false;
            for p in self
                .disks
                .iter()
                .filter_map(|d| d.source.physical())
                .filter(|d| d.removable && d.bus == "USB")
            {
                found = true;
                let mut checked = b.chosen.contains(&p.n);
                if ui
                    .checkbox(
                        &mut checked,
                        format!(
                            "磁盘 {}   ·   {}   ·   {}   ·   {} B",
                            p.n,
                            p.model,
                            size(p.len, self.decimal),
                            p.sector
                        ),
                    )
                    .changed()
                {
                    if checked {
                        b.chosen.insert(p.n);
                    } else {
                        b.chosen.remove(&p.n);
                    }
                }
            }
            if !found {
                t.tip(
                    ui,
                    loc("未找到 Windows 标记为可移除的 USB 磁盘。连接后请刷新设备清单。"),
                )
            }
        }
        ui.horizontal_wrapped(|ui| {
            for (value, s) in [(true, "GPT"), (false, "MBR")] {
                if t.tab(ui, b.gpt == value, s) {
                    b.gpt = value
                }
            }
            ui.separator();
            for fs in usb::FORMATS {
                if t.tab(ui, b.format == fs, fs) {
                    b.format = fs
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("卷标前缀"));
            field(ui, &mut b.prefix, 132., "1–8 位");
            t.tip(
                ui,
                format!(
                    "从 {}01 依次编号，使用英文字母、数字或下划线。",
                    b.prefix.to_ascii_uppercase()
                ),
            );
        });
        t.note(ui,loc("这一步只生成文件。真机写入需要另行脱机、逐盘核对身份并确认，覆盖目标整盘。请先备份，并选择另一块磁盘暂存。"));
        if t.primary(ui, "选择目录并准备镜像") {
            self.action(|app| {
                let b = &app.batch;
                let items = if b.templates {
                    let n = num(&b.count)?;
                    ensure!((1..=32).contains(&n), "每批 1 到 32 项");
                    let capacity = quantity(&b.mib)?
                        .checked_mul(1 << 20)
                        .context("容量超出范围")?;
                    vec![
                        Target::Template {
                            capacity,
                            sector: b.sector
                        };
                        n as usize
                    ]
                } else {
                    ensure!(
                        !app.just_files && !b.chosen.is_empty(),
                        "请先选择可移除的 U 盘"
                    );
                    let v = app
                        .disks
                        .iter()
                        .filter_map(|d| d.source.physical())
                        .filter(|p| b.chosen.contains(&p.n))
                        .map(|p| Target::Removable(Box::new(p.clone())))
                        .collect::<Vec<_>>();
                    ensure!(
                        v.len() == b.chosen.len(),
                        "设备清单已变化，请刷新后重新选择"
                    );
                    v
                };
                let (fs, gpt, prefix) = (b.format, b.gpt, b.prefix.clone());
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.job("批量准备 U 盘", move |m| {
                        Ok(Outcome::UsbBatch(usb::prepare(
                            &items, &dir, fs, gpt, &prefix, m,
                        )?))
                    });
                }
                Ok(())
            })
        }
        if self.batch.ready.is_empty() {
            return;
        }
        t.line(ui);
        t.section(ui, "上一次生成的镜像");
        if let Some(dir) = self.batch.ready[0].file.path.parent() {
            ui.add(
                eg::Label::new(RichText::new(path_str(dir)).color(t.muted))
                    .selectable(true)
                    .wrap(),
            );
        }
        let mut view = None;
        let mut plan = None;
        for row in &self.batch.ready {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(row.file.name()).strong());
                t.pill(ui, &row.format, t.accent, t.tint);
                t.tip(
                    ui,
                    format!(
                        "{}  ·  {}",
                        row.target.name(),
                        size(row.target.params().0, self.decimal)
                    ),
                );
                if t.btn(ui, "打开") {
                    view = Some((row.file.path.clone(), row.target.params().1))
                }
                if !self.just_files
                    && matches!(row.target, Target::Removable(_))
                    && t.btn(ui, "核对写入目标")
                {
                    plan = Some(row.clone())
                }
            });
        }
        if let Some((p, ss)) = view {
            self.open(p, Some(ss), None)
        } else if let Some(row) = plan {
            self.action(|app| {
                ensure!(app.edit.queue.is_empty(), "请先处理待提交的分区变更");
                app.drives = Default::default();
                app.sys.tab = 6;
                app.job("核对 U 盘与镜像", move |m| {
                    Ok(Outcome::DevicePlan(Box::new(row.plan(m)?)))
                });
                Ok(())
            })
        }
    }
}
