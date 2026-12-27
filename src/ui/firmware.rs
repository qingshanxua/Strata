use super::*;
use strata::firmware::Menu;
#[derive(Default)]
pub(super) struct Firmware {
    path: String,
    source: Option<(PathBuf, Menu)>,
    timeout: String,
    selected: Option<u16>,
    title: String,
    file: String,
    add_name: String,
    part: String,
}
impl Firmware {
    pub fn receive(&mut self, p: PathBuf, menu: Menu) {
        self.path = p.display().to_string();
        self.timeout = menu.timeout.map(|s| s.to_string()).unwrap_or_default();
        self.selected = menu
            .order
            .first()
            .copied()
            .or_else(|| menu.entries.keys().copied().next());
        self.title = self
            .selected
            .map(|n| menu.entries[&n].title.clone())
            .unwrap_or_default();
        self.source = Some((p, menu));
        if self.file.is_empty() {
            self.file = "/EFI/BOOT/BOOTX64.EFI".to_owned();
        }
        if self.part.is_empty() {
            self.part = "1".to_owned();
        }
    }
    fn pending(&self) -> Result<(PathBuf, Menu)> {
        let (p, mut menu) = self.source.clone().context("请先读取变量文件")?;
        ensure!(picked(&self.path)? == p, "路径已变化，请重新读取");
        menu.timeout = if self.timeout.trim().is_empty() {
            None
        } else {
            Some(
                self.timeout
                    .trim()
                    .parse()
                    .context("等待秒数须为 0 到 65535 的整数")?,
            )
        };
        Ok((p, menu))
    }
}
impl App {
    pub(super) fn firmware_editor(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "虚拟机的 UEFI 启动顺序");
        t.tip(ui,loc("关闭虚拟机后选择单独的 OVMF_VARS 文件。更改只会保存到新副本。本机启动项可在「引导与恢复」里查看。"));
        choose(ui, t, &mut self.firm.path, "选择 VARS 文件");
        ui.horizontal_wrapped(|ui| {
            if t.primary(ui, "读取启动项") {
                self.action(|app| {
                    let p = picked(&app.firm.path)?;
                    app.job("读取虚拟机启动项", move |_| {
                        let menu = Menu::read(&p)?;
                        let info = format!("读取到 {} 个启动项", menu.entries.len());
                        Ok(Outcome::Firmware(p, Box::new(menu), info))
                    });
                    Ok(())
                })
            }
            if t.btn(ui, "清空") {
                self.firm = Firmware::default()
            }
        });
        let current = self
            .current()
            .cloned()
            .filter(|d| d.source.physical().is_none());
        let model = &mut self.firm;
        let Some((p, menu)) = model.source.as_mut() else {
            t.note(ui,loc("支持 EDK II 标准变量卷。添加文件时还会检查所选 GPT 镜像中的 EFI 系统分区、路径和 x64 程序头。"));
            return;
        };
        if picked(&model.path).ok().as_ref() != Some(p) {
            t.tip(ui, loc("请重新加载变量文件。"));
            return;
        }
        t.line(ui);
        ui.horizontal_wrapped(|ui| {
            t.pill(ui, format!("{} 项", menu.entries.len()), t.accent, t.tint);
            t.tip(ui, format!("可追加空间 {}", bytes(menu.available as u64)));
            ui.label(loc("等待秒数"));
            field(ui, &mut model.timeout, 86., "固件默认");
            if menu.next.is_some() && t.btn(ui, "清除一次启动") {
                menu.next = None
            }
        });
        let mut change = None;
        let mut add = None;
        let mut once = None;
        let mut ids = menu.order.clone();
        ids.extend(
            menu.entries
                .keys()
                .filter(|k| !menu.order.contains(k))
                .copied(),
        );
        if ids.is_empty() {
            t.tip(ui, loc("当前文件还没有启动项，可从下方添加。"))
        }
        for (i, id) in ids.iter().enumerate() {
            let item = &menu.entries[id];
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(
                        model.selected == Some(*id),
                        format!("Boot{id:04X}    {}", item.title),
                    )
                    .clicked()
                {
                    model.selected = Some(*id);
                    model.title = item.title.clone();
                }
                if !item.active {
                    t.pill(ui, "未启用", t.muted, t.low)
                }
                if menu.next == Some(*id) {
                    t.pill(ui, "仅下次", t.accent, t.tint)
                } else if item.active && t.btn(ui, "下次启动") {
                    once = Some(*id)
                }
                if i >= menu.order.len() {
                    if t.btn(ui, "加入顺序") {
                        add = Some(*id)
                    }
                } else {
                    if i > 0 && t.btn(ui, "上移") {
                        change = Some((i, i - 1))
                    }
                    if i + 1 < menu.order.len() && t.btn(ui, "下移") {
                        change = Some((i, i + 1))
                    }
                }
            });
        }
        if let Some((a, b)) = change {
            menu.order.swap(a, b);
        }
        if let Some(x) = once {
            menu.next = Some(x);
        }
        if let Some(x) = add {
            menu.order.push(x);
        }
        let mut error = None;
        if let Some(id) = model.selected {
            if let Some(item) = menu.entries.get(&id) {
                t.tip(ui, &item.file)
            }
            ui.horizontal_wrapped(|ui| {
                field(ui, &mut model.title, 220., "启动项名称");
                if t.btn(ui, "应用名称") {
                    error = menu.rename(id, &model.title).err();
                }
                if t.btn(ui, "从副本移除") {
                    error = menu.remove(id).err();
                    model.selected = None;
                    model.title.clear();
                }
            });
        }
        t.line(ui);
        t.section(ui, "从 GPT 镜像添加启动项");
        let mut append = false;
        if let Some(d) = &current {
            t.tip(ui, format!("当前镜像   {}", d.name));
            ui.horizontal_wrapped(|ui| {
                ui.label("ESP");
                field(ui, &mut model.part, 55., "编号");
                field(ui, &mut model.file, 260., "EFI 文件路径");
                field(ui, &mut model.add_name, 150., "启动名称");
                append = t.btn(ui, "检查并添加");
            });
        } else {
            t.tip(ui, loc("请在磁盘总览打开包含 EFI 系统分区的 GPT 镜像。"))
        }
        if let Some(err) = error {
            self.error(err);
            return;
        }
        if append {
            self.action(|app| {
                let (p, mut plan) = app.firm.pending()?;
                let n = app.firm.part.trim().parse()?;
                let file = app.firm.file.clone();
                let title = app.firm.add_name.clone();
                let disk = current.context("请先打开镜像")?;
                app.job("检查 EFI 程序", move |m| {
                    let id = plan.add(&disk, n, &file, &title, m)?;
                    Ok(Outcome::Firmware(
                        p,
                        Box::new(plan),
                        format!("已加入 Boot{id:04X}，请另存副本"),
                    ))
                });
                Ok(())
            })
        }
        t.note(ui,loc("未列入启动顺序的项目仍会保留。名称需先点击「应用名称」。另存后，请在虚拟机中挂载副本验证。"));
        if t.primary(ui, "另存 VARS 副本") {
            self.action(|app| {
                let (p, plan) = app.firm.pending()?;
                if let Some(out) = save_as("Strata-OVMF-VARS.fd") {
                    app.job("保存虚拟机启动项", move |_| {
                        let checked = plan.save_as(&p, &out)?;
                        let info = format!("副本已回读核对\n{}", path_str(&out));
                        Ok(Outcome::Firmware(out, Box::new(checked), info))
                    });
                }
                Ok(())
            })
        }
    }
}
