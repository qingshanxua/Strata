use super::*;
use strata::bcd::{self, Changes, Menu};
#[derive(Default)]
pub(super) struct BootForm {
    path: String,
    loaded: Option<(PathBuf, Menu)>,
    order: Vec<String>,
    selected: String,
    default: String,
    timeout: String,
    title: String,
}
impl BootForm {
    pub fn receive(&mut self, p: PathBuf, menu: Menu) {
        self.path = p.display().to_string();
        self.order = menu.order.clone();
        self.default = menu.default.clone().unwrap_or_default();
        self.selected = self.order.first().cloned().unwrap_or_default();
        self.title = menu
            .item(&self.selected)
            .map(|x| x.title.clone())
            .unwrap_or_default();
        self.timeout = menu.timeout.map(|n| n.to_string()).unwrap_or_default();
        self.loaded = Some((p, menu));
    }
    fn changes(&self) -> Result<(PathBuf, Menu, Changes)> {
        let (p, menu) = self.loaded.as_ref().context("请选择 BCD 并加载")?;
        ensure!(picked(&self.path)? == *p, "文件路径有变动，请重新读取");
        let mut changes = Changes::default();
        if let Some(seconds) = menu.timeout {
            let time = quantity(&self.timeout)?;
            if time != seconds {
                changes.timeout = Some(time)
            }
        }
        if menu.default.as_ref().is_some_and(|v| v != &self.default) {
            changes.default = Some(self.default.clone())
        }
        if self.order != menu.order {
            changes.order = Some(self.order.clone())
        }
        if let Some(item) = menu.item(&self.selected)
            && !item.title.is_empty()
            && self.title != item.title
        {
            changes.rename = Some((item.id.clone(), self.title.clone()))
        }
        Ok((p.clone(), menu.clone(), changes))
    }
}
impl App {
    pub(super) fn bcd_editor(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "查看与调整离线启动菜单");
        t.tip(
            ui,
            loc(
                "选择已导出的 BCD，或安装介质中的 BCD 文件。可查看引导路径和 VHD、WIM 文件名提示。",
            ),
        );
        choose(ui, t, &mut self.boot.path, "选择 BCD 副本");
        ui.horizontal_wrapped(|ui| {
            if t.primary(ui, "读取菜单") {
                self.action(|app| {
                    let p = picked(&app.boot.path)?;
                    app.job("读取离线启动菜单", move |_| {
                        let v = bcd::read(&p)?;
                        Ok(Outcome::BootMenu(p, Box::new(v), false))
                    });
                    Ok(())
                })
            }
            if t.btn(ui, "清空") {
                self.boot = BootForm::default()
            }
        });
        t.note(ui,loc("只在新文件里调整现有字段。不会修改本机启动项。设备路径仅供辨认，未检查系统可引导性。"));
        let form = &mut self.boot;
        let Some((path, menu)) = form.loaded.as_ref() else {
            return;
        };
        if picked(&form.path).ok().as_ref() != Some(path) {
            t.tip(ui, loc("请重新读取当前文件。"));
            return;
        }
        t.line(ui);
        ui.horizontal_wrapped(|ui| {
            t.pill(ui, format!("{} 个对象", menu.count), t.accent, t.tint);
            t.pill(
                ui,
                format!("{} 个菜单项", form.order.len()),
                t.accent,
                t.tint,
            );
            if menu.timeout.is_some() {
                ui.label(loc("等待秒数"));
                field(ui, &mut form.timeout, 68., "秒");
            }
            if t.btn(ui, "复制 SHA-256") {
                ui.ctx().copy_text(menu.sha256.clone())
            }
        });
        if form.order.is_empty() {
            t.tip(ui, loc("该文件没有可排序的启动菜单。"))
        }
        let mut move_to = None;
        for (i, id) in form.order.iter().enumerate() {
            let item = menu.item(id);
            let name = item
                .map(|x| x.title.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(form.selected == *id, format!("{:02}    {}", i + 1, name))
                    .clicked()
                    && form.selected != *id
                {
                    form.selected = id.clone();
                    form.title = item.map(|x| x.title.clone()).unwrap_or_default();
                }
                if id == &form.default {
                    t.pill(ui, "默认", t.accent, t.tint)
                } else if item.is_some() && menu.default.is_some() && t.btn(ui, "设为默认") {
                    form.default = id.clone()
                }
                if item.is_some_and(|x| x.winpe) {
                    t.pill(ui, "WinPE", t.muted, t.low)
                }
                if i > 0 && t.btn(ui, "上移") {
                    move_to = Some((i, i - 1))
                }
                if i + 1 < form.order.len() && t.btn(ui, "下移") {
                    move_to = Some((i, i + 1))
                }
            });
        }
        if let Some((from, to)) = move_to {
            form.order.swap(from, to)
        }
        if let Some(entry) = menu.item(&form.selected) {
            t.line(ui);
            if !entry.title.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("所选项名称"));
                    field(ui, &mut form.title, 264., "保留标题或缩短");
                    t.tip(
                        ui,
                        format!("最多 {} 个 UTF-16 单元", entry.title.encode_utf16().count()),
                    );
                });
            }
            t.tip(
                ui,
                loc("每次另存可编辑一个名称，切换选中项会重置名称输入。"),
            );
            for (name, text) in [
                ("标识", entry.id.as_str()),
                ("引导程序", &entry.loader),
                ("系统目录", &entry.system),
                ("映像提示", entry.image_hint.as_deref().unwrap_or("")),
                ("语言", &entry.language),
            ] {
                if !text.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        t.tip(ui, name);
                        ui.add(eg::Label::new(text).selectable(true).wrap());
                    });
                }
            }
        }
        if t.primary(ui, "另存菜单副本") {
            self.action(|app| {
                let (p, menu, changes) = app.boot.changes()?;
                if let Some(dest) = save_as("Strata-menu.bcd") {
                    app.job("保存离线启动菜单", move |_| {
                        let edited = bcd::update(&p, &menu, &changes, &dest)?;
                        Ok(Outcome::BootMenu(dest, Box::new(edited), true))
                    });
                }
                Ok(())
            })
        }
        if let Some((_, menu)) = &self.boot.loaded {
            ui.collapsing(loc("全部可识别的应用和设置"), |ui| {
                for item in &menu.items {
                    ui.label(RichText::new(&item.title).strong());
                    t.tip(ui, &item.id);
                    if !item.loader.is_empty() {
                        t.tip(ui, &item.loader)
                    }
                }
            });
        }
    }
}
