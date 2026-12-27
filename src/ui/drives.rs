use super::*;
use strata::{
    targets::{self, Action},
    winops,
};
#[derive(Default)]
pub(super) struct Drives {
    pub plan: Option<Box<targets::Plan>>,
    action: Action,
    device: Option<usize>,
    image: Option<usize>,
    partition: Option<usize>,
    letter: String,
    typed: String,
    understood: bool,
}
impl Drives {
    pub fn clear_text(&mut self) {
        self.typed.clear();
        self.understood = false
    }
}
impl App {
    pub(super) fn device_actions(&mut self, ui: &mut Ui) {
        let t = self.t;
        if self.just_files {
            t.tip(ui, loc("镜像模式未启用本机设备操作。"));
            return;
        }
        if !self.edit.queue.is_empty() {
            t.note(ui, loc("分区管理中尚有变更，请先另存为镜像或撤销。"));
            return;
        }
        t.section(ui, "单独操作 Windows 设备");
        t.note(ui,loc("此页会直接影响实体设备，和镜像副本编辑相互独立。禁止操作系统、分页文件、用户目录与程序所在磁盘。没有在本机真实设备上实测写入。"));
        if self.drives.plan.is_some() {
            self.confirm_device(ui);
            return;
        }
        let st = &mut self.drives;
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("操作"));
            ComboBox::from_id_salt("device_action")
                .width(192.)
                .selected_text(st.action.name())
                .show_ui(ui, |ui| {
                    for a in Action::ALL {
                        if ui.selectable_value(&mut st.action, a, a.name()).changed() {
                            st.device = None;
                            st.partition = None;
                            st.image = None;
                            st.letter.clear()
                        }
                    }
                });
            if winops::elevated() {
                t.pill(ui, "管理员", t.alert, t.warm)
            } else {
                t.pill(ui, "当前未提升权限", t.muted, t.low)
            }
        });
        let devices = &self.disks;
        let title = |i: usize| {
            devices.get(i).and_then(|d| d.source.physical()).map(|p| {
                format!(
                    "磁盘 {}   ·   {}   ·   {}   ·   {}",
                    p.n,
                    p.model,
                    p.bus,
                    bytes(p.len)
                )
            })
        };
        let wid = (ui.available_width() - 126.).clamp(240., 555.);
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("操作目标"));
            ComboBox::from_id_salt("device_target")
                .width(wid)
                .truncate()
                .selected_text(
                    st.device
                        .and_then(title)
                        .unwrap_or_else(|| "请选择目标设备".into()),
                )
                .show_ui(ui, |ui| {
                    for i in 0..devices.len() {
                        if let Some(name) = title(i)
                            && ui.selectable_value(&mut st.device, Some(i), name).changed()
                        {
                            st.partition = None;
                            st.image = None
                        }
                    }
                });
        });
        if let Some(device) = st
            .device
            .and_then(|i| devices.get(i))
            .and_then(|d| d.source.physical())
        {
            if st.action.partition() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("目标分区"));
                    let desc = |i: usize| {
                        device.parts.get(i).map(|p| {
                            format!(
                                "分区 {}    {}   ·   {}   ·   {}",
                                p.number,
                                p.title(),
                                p.fs,
                                bytes(p.bytes)
                            )
                        })
                    };
                    ComboBox::from_id_salt("device_part")
                        .width(wid)
                        .truncate()
                        .selected_text(
                            st.partition
                                .and_then(desc)
                                .unwrap_or_else(|| "选择一个数据卷".into()),
                        )
                        .show_ui(ui, |ui| {
                            for i in 0..device.parts.len() {
                                ui.selectable_value(
                                    &mut st.partition,
                                    Some(i),
                                    desc(i).unwrap_or_default(),
                                );
                            }
                        });
                });
            }
            if st.action == Action::Letter {
                ui.horizontal(|ui| {
                    ui.label(loc("新的盘符"));
                    field(ui, &mut st.letter, 56., "D–Z");
                });
            }
            if st.action == Action::Restore {
                t.tip(ui,loc("只列出已加载、容量与扇区相同的独立镜像。请在上方打开镜像后重新选择目标设备。"));
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("写入来源"));
                    ComboBox::from_id_salt("restore_input")
                        .width(wid)
                        .truncate()
                        .selected_text(
                            st.image
                                .and_then(|i| devices.get(i))
                                .map(|v| v.name.clone())
                                .unwrap_or_else(|| "选择另一块盘上的完整镜像".into()),
                        )
                        .show_ui(ui, |ui| {
                            for (i, d) in devices.iter().enumerate() {
                                if matches!(
                                    d.source,
                                    Source::Image { .. } | Source::Archive { base: None, .. }
                                ) && d.len == device.len
                                    && d.sector == device.sector
                                {
                                    ui.selectable_value(
                                        &mut st.image,
                                        Some(i),
                                        format!("{}   {}    {}", d.name, d.bus, bytes(d.len)),
                                    );
                                }
                            }
                        });
                });
            }
        }
        t.note(ui, st.action.warning());
        ui.add_space(3.);
        ui.horizontal_wrapped(|ui| {
            if t.btn(ui, "只读核对目标") {
                self.action(|app| {
                    let st = &app.drives;
                    let disk = st
                        .device
                        .and_then(|i| app.disks.get(i))
                        .and_then(|v| v.source.physical())
                        .context("请明确选择目标设备")?
                        .clone();
                    let part = st.partition.and_then(|i| disk.parts.get(i)).cloned();
                    let image = st
                        .image
                        .and_then(|i| app.disks.get(i))
                        .cloned()
                        .map(Box::new);
                    let c = targets::Choice {
                        disk,
                        part,
                        action: st.action,
                        image,
                        letter: st.letter.trim().to_ascii_uppercase(),
                    };
                    app.job("核对 Windows 设备", move |m| {
                        Ok(Outcome::DevicePlan(Box::new(targets::inspect(c, m)?)))
                    });
                    Ok(())
                });
            }
            if t.btn(ui, "刷新设备列表") {
                self.refresh_hw()
            }
        });
        t.tip(
            ui,
            loc("先只读核对。确认页会列出确切目标和影响范围，需要输入本次确认词。"),
        );
    }
    fn confirm_device(&mut self, ui: &mut Ui) {
        let t = self.t;
        let st = &mut self.drives;
        let Some(plan) = &st.plan else { return };
        t.line(ui);
        ui.label(strong(plan.action().name(), 18., t.alert));
        ui.label(txt(&plan.description, 14., t.text));
        t.note(ui, plan.action().warning());
        if plan.expired() {
            t.tip(ui, loc("本次核对已过期，请返回重新选择。"))
        }
        ui.checkbox(
            &mut st.understood,
            loc("我已核实设备和容量，理解上述影响，确认重要文件已有备份"),
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("请输入"));
            ui.label(strong(plan.phrase(), 15., t.alert));
            field(ui, &mut st.typed, 224., "手工输入本次确认词");
        });
        let ready = st.understood && st.typed.trim() == plan.phrase() && !plan.expired();
        ui.add_space(5.);
        let mut run = false;
        let mut cancel = false;
        ui.horizontal_wrapped(|ui| {
            cancel = t.btn(ui, "返回，不执行");
            ui.add_enabled_ui(ready, |ui| {
                run = t.btn(ui, "在上述真实设备执行") && ready;
            });
        });
        if cancel {
            self.drives = Default::default()
        } else if run {
            let plan = self.drives.plan.take().unwrap();
            let key = std::mem::take(&mut self.drives.typed);
            self.drives = Default::default();
            self.job("执行已确认的设备操作", move |m| {
                Ok(Outcome::DeviceDone(plan.commit(&key, m)?))
            })
        }
    }
}
