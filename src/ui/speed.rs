use super::*;
use strata::bench::{self, Load, Mode, Plan, Report};

#[derive(Default)]
pub(super) struct Speed {
    pub results: Option<(PathBuf, Box<Report>)>,
    dir: Option<PathBuf>,
    plan: Plan,
    approved: bool,
}

fn menu<T: PartialEq + Copy>(
    ui: &mut Ui,
    id: &str,
    value: &mut T,
    items: &[(T, &str)],
    width: f32,
) {
    let selected = items
        .iter()
        .find(|item| item.0 == *value)
        .map_or("", |item| item.1);
    ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(loc(selected))
        .show_ui(ui, |ui| {
            for &(v, name) in items {
                ui.selectable_value(value, v, loc(name));
            }
        });
}

fn chart(ui: &mut Ui, t: Theme, row: &bench::ResultRow) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 79.), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 7., t.low);
    let area = r.shrink2(vec2(10., 9.));
    let high = row.read.max_mib_s.max(row.write.max_mib_s).max(0.0001);
    for i in 0..=3 {
        p.hline(
            area.x_range(),
            area.top() + i as f32 * area.height() / 3.,
            Stroke::new(1_f32, t.border),
        );
    }
    for (track, color) in [(&row.read, t.accent), (&row.write, t.green)] {
        if track.operations == 0 {
            continue;
        }
        let v = &track.samples_mib_s;
        let n = v.len().max(2);
        let points = (0..n)
            .map(|i| {
                pos2(
                    area.left() + i as f32 * area.width() / (n - 1) as f32,
                    area.bottom() - v[i.min(v.len() - 1)] / high as f32 * area.height(),
                )
            })
            .collect::<Vec<_>>();
        p.add(Shape::line(points, Stroke::new(1.8_f32, color)));
    }
}
impl App {
    pub(super) fn file_speed(&mut self, ui: &mut Ui) {
        let t = self.t;
        let s = &mut self.inspect.speed;
        let before = serde_json::to_vec(&s.plan).ok();
        ui.horizontal_wrapped(|ui| {
            if t.button(ui, Icon::Open, "选择测试目录", false).clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .set_title("在该目录中新建临时测速文件")
                    .pick_folder()
            {
                s.approved = false;
                s.dir = Some(p);
            }
            if let Some(p) = &s.dir {
                let label = path_str(p);
                ui.label(txt(
                    elide(ui.painter(), &label, &font(14.), ui.available_width() - 10.),
                    14.,
                    t.text,
                ))
                .on_hover_text(label);
            } else {
                t.tip(ui, loc("请选择健康磁盘上的目录，与当前打开的镜像无关。"))
            }
        });
        ui.horizontal_wrapped(|ui| {
            t.tip(ui, loc("文件大小"));
            menu(
                ui,
                "file_size",
                &mut s.plan.mib,
                &[
                    (16, "16 MiB"),
                    (64, "64 MiB"),
                    (128, "128 MiB"),
                    (256, "256 MiB"),
                    (512, "512 MiB"),
                    (1024, "1 GiB"),
                    (2048, "2 GiB"),
                    (4096, "4 GiB"),
                    (8192, "8 GiB"),
                ],
                102.,
            );
            t.tip(ui, loc("每项时长"));
            ui.add(
                DragValue::new(&mut s.plan.seconds)
                    .range(1..=60)
                    .suffix(" s"),
            );
            t.tip(ui, loc("每项写入上限"));
            menu(
                ui,
                "write_limit",
                &mut s.plan.limit_mib,
                &[
                    (16, "16 MiB"),
                    (128, "128 MiB"),
                    (512, "512 MiB"),
                    (1024, "1 GiB"),
                    (2048, "2 GiB"),
                    (4096, "4 GiB"),
                    (8192, "8 GiB"),
                    (16384, "16 GiB"),
                ],
                103.,
            );
            menu(
                ui,
                "fill",
                &mut s.plan.noise,
                &[(true, "随机数据"), (false, "全零数据")],
                110.,
            );
            ui.checkbox(&mut s.plan.write_through, loc("写穿透"))
                .on_hover_text("在无系统文件缓存的基础上请求设备直写，具体取决于存储驱动。");
        });
        t.line(ui);
        ui.horizontal_wrapped(|ui| {
            t.section(ui, "测试负载");
            t.tip(
                ui,
                loc("Q 为每线程队列深度，T 为线程数。混合模式轮换读写。"),
            );
            right(ui, |ui| {
                if s.plan.loads.len() < 4 && t.mini(ui, Icon::Add, "添加测试组") {
                    s.plan.loads.push(Load {
                        mode: Mode::Mixed,
                        random: true,
                        kib: 4,
                        queue: 8,
                        threads: 1,
                    })
                }
                if t.btn(ui, "重置") {
                    s.plan = Plan::default();
                    s.approved = false
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(txt(loc("快捷预设"), 12.5, t.muted));
            if t.chip(ui, false, "标准全套 (SEQ1M + RND4K)") {
                s.plan.loads = vec![
                    Load { mode: Mode::Mixed, random: false, kib: 1024, queue: 8, threads: 1 },
                    Load { mode: Mode::Mixed, random: false, kib: 128, queue: 32, threads: 1 },
                    Load { mode: Mode::Mixed, random: true, kib: 4, queue: 32, threads: 1 },
                    Load { mode: Mode::Mixed, random: true, kib: 4, queue: 1, threads: 1 },
                ];
                s.approved = false;
            }
            if t.chip(ui, false, "SEQ1M Q8T1") {
                s.plan.loads = vec![Load { mode: Mode::Mixed, random: false, kib: 1024, queue: 8, threads: 1 }];
                s.approved = false;
            }
            if t.chip(ui, false, "RND4K Q32T1") {
                s.plan.loads = vec![Load { mode: Mode::Mixed, random: true, kib: 4, queue: 32, threads: 1 }];
                s.approved = false;
            }
            if t.chip(ui, false, "RND4K Q1T1") {
                s.plan.loads = vec![Load { mode: Mode::Mixed, random: true, kib: 4, queue: 1, threads: 1 }];
                s.approved = false;
            }
        });
        let mut remove = None;
        let many = s.plan.loads.len() > 1;
        for (i, load) in s.plan.loads.iter_mut().enumerate() {
            ui.push_id(("load", i), |ui| {
                ui.horizontal_wrapped(|ui| {
                    t.pill(ui, format!("{:02}", i + 1), t.accent, t.tint);
                    menu(
                        ui,
                        "order",
                        &mut load.random,
                        &[(false, "顺序"), (true, "随机")],
                        85.,
                    );
                    menu(
                        ui,
                        "mode",
                        &mut load.mode,
                        &[
                            (Mode::Read, "读取"),
                            (Mode::Write, "写入"),
                            (Mode::Mixed, "混合"),
                        ],
                        85.,
                    );
                    menu(
                        ui,
                        "block",
                        &mut load.kib,
                        &[
                            (4, "4 KiB"),
                            (8, "8 KiB"),
                            (16, "16 KiB"),
                            (32, "32 KiB"),
                            (64, "64 KiB"),
                            (128, "128 KiB"),
                            (256, "256 KiB"),
                            (512, "512 KiB"),
                            (1024, "1 MiB"),
                            (2048, "2 MiB"),
                            (4096, "4 MiB"),
                            (8192, "8 MiB"),
                        ],
                        100.,
                    );
                    t.tip(ui, "Q");
                    ui.add(DragValue::new(&mut load.queue).range(1..=512));
                    t.tip(ui, "T");
                    ui.add(DragValue::new(&mut load.threads).range(1..=64));
                    let mem = load.kib as u64 * 1024 * load.queue as u64 * load.threads as u64;
                    t.tip(ui, format!("{} 缓冲", bytes(mem)));
                    if many {
                        right(ui, |ui| {
                            if t.mini(ui, Icon::Close, "移除本组") {
                                remove = Some(i)
                            }
                        });
                    }
                });
            });
        }
        if let Some(i) = remove {
            s.plan.loads.remove(i);
        }
        if before != serde_json::to_vec(&s.plan).ok() {
            s.approved = false
        }
        t.line(ui);
        t.note(ui,format!("会在所选目录新建文件，含准备阶段最多写入 {}，结束后回读并清理。即使只测读取也会先写入。请避开故障盘和待恢复数据所在盘。",bytes(s.plan.max_write_mib()<<20)));
        let mut start = None;
        match s.plan.validate() {
            Err(e) => t.tip(ui, e.to_string()),
            Ok(()) => {
                ui.horizontal_wrapped(|ui| {
                    if let Some(dir) = &s.dir {
                        ui.checkbox(&mut s.approved, loc("已核对目录，允许创建临时测速文件"));
                        if s.approved && t.button(ui, Icon::Play, "开始文件测速", true).clicked()
                        {
                            start = Some((dir.clone(), s.plan.clone()));
                            s.approved = false;
                        }
                    } else {
                        t.tip(ui, loc("选择本地目录后可开始。操作不修改原有文件。"))
                    }
                })
                .inner
            }
        }
        if let Some((path, report)) = &s.results {
            t.line(ui);
            ui.horizontal_wrapped(|ui| {
                t.section(ui, "上次文件测速");
                t.pill(
                    ui,
                    format!("已核对 {}", bytes(report.verified_bytes)),
                    t.green,
                    t.mint,
                );
                t.tip(ui, format!("共写入 {}", bytes(report.written_bytes)));
                right(ui, |ui| {
                    if t.btn(ui, "保存报告")
                        && let Some(out) = save_as("文件测速.json")
                    {
                        match serde_json::to_vec_pretty(report)
                            .map_err(anyhow::Error::from)
                            .and_then(|b| save(&out, &b))
                        {
                            Ok(()) => {
                                self.notice = Some(Notice {
                                    msg: "测速报告已保存".into(),
                                    ok: true,
                                    at: Instant::now(),
                                })
                            }
                            Err(e) => self.dialog = Some(("未保存报告".into(), e.to_string())),
                        }
                    }
                });
            });
            t.tip(ui, path_str(path));
            for row in &report.rows {
                ui.horizontal_wrapped(|ui| {
                    ui.label(strong(row.load.label(), 14., t.text));
                    t.tip(ui, format!("{:.2} s", row.elapsed));
                    if row.limit_reached {
                        t.pill(ui, "已达写入上限", t.alert, t.warm)
                    }
                });
                for (item, title, col, fill) in [
                    (&row.read, "读取", t.accent, t.tint),
                    (&row.write, "写入", t.green, t.mint),
                ] {
                    if item.operations == 0 {
                        continue;
                    }
                    ui.horizontal_wrapped(|ui|{
                        t.pill(ui,format!("{title}  {:.2} MiB/s",item.mib_s),col,fill);
                        t.tip(ui,format!("{:.0} IOPS   ·   平均 {:.1} µs   ·   P95 约 {} µs   ·   {:.1} 至 {:.1} MiB/s",item.iops,item.mean_us,item.p95_us,item.min_mib_s,item.max_mib_s));
                    });
                }
                chart(ui, t, row);
            }
            t.tip(
                ui,
                loc("使用无缓存文件请求。耗时含队列等待和测试线程开销，分组刷新、全量核对另计。"),
            );
        }
        if let Some((dir, plan)) = start {
            let source = path_str(&dir);
            self.job("临时文件读写测速", move |m| {
                let report = bench::run(&dir, &plan, m)?;
                Ok(Outcome::Speed(dir, Box::new(report)))
            });
            if let Some(job) = &mut self.jobs {
                job.source = source;
            }
        }
    }
}
