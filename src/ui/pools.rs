use super::*;
use strata::pools::{self, Catalog, Profile};

#[derive(Default)]
pub(super) struct PoolPanel {
    profile: Profile,
    filenames: Vec<PathBuf>,
    pub parsed: Option<Catalog>,
}

impl App {
    pub(super) fn pool_ui(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "从成员镜像读取存储池");
        t.tip(
            ui,
            loc("选择创建池时的系统版本。整盘需有有效 GPT，单独导出的分区应从 SPACEDB 开始。"),
        );
        ui.add_space(6.);
        let mut show_windows = false;
        let mut load = false;
        let mut load_auto = false;
        let mut open = None;
        let f = &mut self.pools;
        ui.horizontal_wrapped(|ui| {
            let old = f.profile;
            let versions = Profile::ALL.map(|p| (p, p.label()));
            combo(ui, "pool_version", &mut f.profile, &versions);
            if old != f.profile {
                f.parsed = None
            }
            if t.btn(ui, "添加镜像")
                && let Some(paths) = rfd::FileDialog::new().pick_files()
            {
                for path in paths {
                    if !f.filenames.contains(&path) {
                        f.filenames.push(path)
                    }
                }
                f.parsed = None;
            }
            if t.btn(ui, "清空") {
                f.filenames.clear();
                f.parsed = None
            }
            if !f.filenames.is_empty() && t.primary(ui, "自动检测并解析") {
                load_auto = true
            }
            if !f.filenames.is_empty() && t.btn(ui, "按指定版本解析") {
                load = true
            }
        });
        if f.filenames.is_empty() {
            ui.add_space(12.);
            card(ui, t, 12, |ui| {
                ui.horizontal_wrapped(|ui| {
                    t.pill(ui, loc("只读"), t.green, t.mint);
                    ui.label(strong(loc("微软存储空间"), 15., t.text));
                });
                t.tip(
                    ui,
                    loc("可一次选中多份 RAW、VHD、VHDX 等单文件镜像。按成员标识自动匹配顺序。"),
                );
                t.tip(
                    ui,
                    loc("组装成功后，可在文件浏览、数据恢复和备份与克隆中选择虚拟磁盘。"),
                );
                if t.btn(ui, "查看 Windows 已加载的存储池") {
                    show_windows = true;
                }
            });
        } else {
            let mut drop_row = None;
            ScrollArea::vertical()
                .id_salt("pool_files")
                .max_height(132.)
                .show(ui, |ui| {
                    for (i, name) in f.filenames.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if t.mini(ui, Icon::Close, "移除镜像") {
                                drop_row = Some(i)
                            }
                            let text = elide(
                                ui.painter(),
                                &name.display().to_string(),
                                &font(13.),
                                (ui.available_width() - 12.).max(90.),
                            );
                            ui.label(txt(text, 13., t.muted))
                                .on_hover_text(name.display().to_string());
                        });
                    }
                });
            if let Some(idx) = drop_row {
                f.filenames.remove(idx);
                f.parsed = None
            }
        }
        if let Some(db) = &f.parsed {
            t.line(ui);
            ui.horizontal_wrapped(|ui| {
                let n = db.members.iter().filter(|d| d.image.is_some()).count();
                t.pill(
                    ui,
                    format!("{} / {} 盘", n, db.members.len()),
                    t.accent,
                    t.tint,
                );
                t.pill(ui, format!("{} 个空间", db.volumes.len()), t.green, t.mint);
                t.tip(ui, format!("GUID  {}", db.pool));
            });
            for member in &db.members {
                ui.horizontal_wrapped(|ui| {
                    ui.label(strong(
                        format!("{}   {}", member.id, member.name),
                        14.,
                        t.text,
                    ))
                    .on_hover_text(&member.guid);
                    if let Some(file) = &member.image {
                        t.tip(ui, file.as_str())
                    } else {
                        t.pill(ui, loc("未提供成员"), t.alert, t.warm)
                    }
                });
            }
            for item in &db.volumes {
                ui.add_space(8.);
                card(ui, t, 12, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(strong(format!("#{}   {}", item.id, item.name), 15., t.text));
                        t.pill(ui, bytes(item.size), t.accent, t.tint);
                        if item.replicas != 0 {
                            t.pill(ui, format!("{} 份副本", item.replicas), t.green, t.mint)
                        }
                        if item.columns > 1 {
                            t.badge(ui, format!("{} 列条带", item.columns), t.info, t.info_bg);
                        }
                        if item.thin_provisioned {
                            t.badge(ui, "精简配置", t.alert, t.warm);
                        }
                        if let Some(view) = &item.view
                            && t.primary(ui, "只读打开")
                        {
                            open = Some(view.clone())
                        }
                    });
                    t.tip(
                        ui,
                        format!(
                            "{}    ·    {} 个位置    ·    成员 {:?}",
                            item.guid, item.locations, item.members
                        ),
                    );
                    if !item.description.is_empty() {
                        t.tip(ui, item.description.as_str())
                    }
                    if item.unavailable > 0 {
                        t.note(
                            ui,
                            format!("{} 份副本未连接，仅读取已提供的内容。", item.unavailable),
                        )
                    }
                    if let Some(err) = &item.reason {
                        t.note(ui, err.as_str())
                    }
                });
            }
        }
        ui.add_space(10.);
        t.note(ui,loc("实验功能。仅组装映射完整的单列简单空间和部分镜像空间。副本冲突、元数据不一致或缺少区间会停止。请核对已知文件和分区边界。"));
        if show_windows {
            self.go(Page::System);
            self.sys.tab = 1;
            return;
        }
        if load || load_auto {
            let files = f.filenames.clone();
            let profile = f.profile;
            f.parsed = None;
            self.job("解析离线存储池", move |m| {
                ensure!((1..=32).contains(&files.len()), "请提供 1 至 32 个镜像");
                let files = files
                    .into_iter()
                    .map(Stamp::capture)
                    .collect::<Result<_>>()?;
                if load_auto {
                    Ok(Outcome::Pools(pools::inspect_auto(files, m)?))
                } else {
                    Ok(Outcome::Pools(pools::inspect(files, profile, m)?))
                }
            })
        } else if let Some(view) = open {
            self.job("打开离线存储空间", move |m| {
                Ok(Outcome::Open(Media::load(Source::Pool(view), m)?))
            })
        }
    }
}
