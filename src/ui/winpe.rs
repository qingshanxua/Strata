use super::*;
use strata::{
    pe, winops,
    winpe::{self, Mode},
};
#[derive(Default)]
pub(super) struct PeForm {
    image: String,
    helper: String,
    mode: Mode,
    ack: bool,
}
impl App {
    pub(super) fn integrate(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "WinPE 启动与清理");
        t.tip(ui,loc("处理从 ADK Copype 取得的 x64、单索引 boot.wim。使用临时文件，完成后输出新 WIM。本机启动配置保持原样。"));
        let st = &mut self.pe_form;
        ui.horizontal_wrapped(|ui| {
            for mode in [Mode::Include, Mode::Remove] {
                if t.tab(ui, st.mode == mode, mode.title()) {
                    st.mode = mode;
                    st.ack = false
                }
            }
        });
        t.tip(ui,if st.mode==Mode::Include{
            "启动时先运行 Wpeinit，再打开盘序，结束后进入命令窗口。保留原有文件，拒绝覆盖自定义 PE 启动项。"
        }else{
            "清理本工具加入的启动配置和盘序目录。逐项核对内容，发现额外文件或变化就停止。"
        });
        let old = (st.image.clone(), st.helper.clone());
        ui.label(loc("启动映像"));
        choose(ui, t, &mut st.image, r"Media\Sources\boot.wim");
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("辅助工具原始 ZIP"));
            if t.btn(ui, "复制官方下载地址") {
                ui.ctx().copy_text(winpe::DISTRIBUTION.to_owned())
            }
            if t.btn(ui, "复制校验值") {
                ui.ctx().copy_text(winpe::PIN.to_owned())
            }
        });
        choose(
            ui,
            t,
            &mut st.helper,
            "wimlib-1.14.5-windows-x86_64-bin.zip",
        );
        if old.0 != st.image || old.1 != st.helper {
            st.ack = false
        }
        t.tip(ui,loc("只使用校验通过的官方 x64 包。临时目录和输出盘需要足够空间。请自行准备该 ZIP，程序不会联网下载。"));
        t.note(ui,loc("适用于独立 PE 介质，未验证实际引导。PE 缺少 OpenGL 或其他系统组件时，图形界面可能无法启动。"));
        ui.checkbox(&mut st.ack, loc("已保留原 WIM，确认生成独立副本"));
        if ui
            .add_enabled_ui(st.ack, |ui| t.primary(ui, "另存为 WIM"))
            .inner
        {
            self.action(|app| {
                let st = &mut app.pe_form;
                let src = picked(&st.image)?;
                let helper = picked(&st.helper)?;
                let mode = st.mode;
                st.ack = false;
                if let Some(path) = save_as(if mode == Mode::Include {
                    "Strata-boot.wim"
                } else {
                    "PE-clean.wim"
                }) {
                    let tools = pe::Tools::current()?;
                    app.job(mode.title(), move |m| {
                        let sha = winpe::rebuild(&src, &path, &helper, mode, &tools, m)?;
                        Ok(Outcome::Written(
                            path,
                            format!("新启动映像已核对\\nSHA-256  {sha}"),
                        ))
                    });
                }
                Ok(())
            })
        }
        t.line(ui);
        t.section(ui, "从准备好的介质启动");
        t.tip(ui,loc("把新 WIM 放到单独的 Media 副本，命名为 Sources\\boot.wim。再到「WinPE 介质」制作 IMG 并单独写入 U 盘。建议先在虚拟机测试。"));
        t.tip(ui,loc("连接已验证的 USB 介质，保存工作。在 Windows 的高级启动中重启，选择「使用设备」和对应 UEFI 设备。此按钮只打开设置页面。"));
        if !self.just_files {
            if t.btn(ui, "打开 Windows 恢复设置") {
                self.action(|app| {
                    ensure!(app.edit.queue.is_empty(), "请先处理待提交的镜像变更");
                    winops::recovery_settings()
                })
            }
        } else {
            t.tip(ui, loc("镜像模式下不启动系统设置。"))
        }
    }
}
