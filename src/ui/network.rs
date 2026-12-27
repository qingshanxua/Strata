use super::*;
use strata::share::{self, Host, State};
use zeroize::Zeroizing;

pub(super) struct Network {
    pub host: Option<Host>,
    mode: usize,
    local: String,
    invite: String,
    approved: Option<String>,
    pub hosting: Option<String>,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            host: None,
            mode: 0,
            local: "127.0.0.1:0".into(),
            invite: String::new(),
            approved: None,
            hosting: None,
        }
    }
}
impl Network {
    pub fn stop(&mut self) {
        if let Some(host) = self.host.take() {
            host.stop();
        }
        self.approved = None;
        self.hosting = None;
    }
    pub fn tab(&mut self, mode: usize) {
        self.mode = mode;
    }
}
impl App {
    pub(super) fn share_bar(&mut self, ui: &mut Ui) {
        let t = self.t;
        let Some(host) = self.net.host.as_ref() else {
            return;
        };
        ui.ctx().request_repaint_after(Duration::from_millis(350));
        let (title, detail, active) = match host.state() {
            State::Listening => (
                "等待连接",
                format!("{}  ·  邀请剩余 {} 秒", host.name, host.remaining()),
                true,
            ),
            State::Pending(p) => (
                "等待确认",
                format!("{} 请求读取 {}", p.ip(), host.name),
                true,
            ),
            State::Reading(p) => (
                "正在共享",
                format!(
                    "{}  ·  {}  ·  已发送 {}",
                    host.name,
                    p.ip(),
                    bytes(host.sent())
                ),
                true,
            ),
            State::Ended(why) => ("共享结束", why.into(), false),
        };
        let mut open = false;
        let mut stop = false;
        card(ui, t, 10, |ui| {
            ui.horizontal_wrapped(|ui| {
                t.pill(
                    ui,
                    loc(title),
                    if active { t.accent } else { t.muted },
                    t.tint,
                );
                t.tip(ui, detail);
                if active
                    && !(self.page == Page::Virtual
                        && self.storage.virtual_tab == 7
                        && self.net.mode == 0)
                {
                    open = t.btn(ui, "查看共享")
                }
                stop = t.btn(
                    ui,
                    if active {
                        "停止共享"
                    } else {
                        "关闭提示"
                    },
                );
            });
        });
        if open {
            self.storage.virtual_tab = 7;
            self.net.mode = 0;
            self.go(Page::Virtual)
        }
        if stop {
            self.net.stop()
        }
        ui.add_space(6.);
    }
    pub(super) fn network_ui(&mut self, ui: &mut Ui) {
        let t = self.t;
        ui.horizontal_wrapped(|ui| {
            for (i, s) in ["共享本地镜像", "加载共享镜像"].into_iter().enumerate() {
                if t.tab(ui, self.net.mode == i, s) {
                    self.net.mode = i
                }
            }
            t.pill(ui, "只读  ·  TLS 1.3", t.accent, t.tint);
        });
        ui.add_space(5.);
        if self.net.mode == 1 {
            t.section(ui, "连接另一台电脑");
            t.tip(ui,loc("通过可信方式从共享方取得一次性邀请，核对地址后连接。仅使用来自可信人员的镜像。"));
            let input = TextEdit::singleline(&mut self.net.invite)
                .hint_text(loc("粘贴完整邀请"))
                .desired_width(f32::INFINITY)
                .password(true)
                .char_limit(4096);
            ui.add(input);
            let dest = share::destination(&self.net.invite);
            if let Ok(address) = dest.as_ref() {
                ui.label(loc(format!("连接目标  {address}")));
            } else if !self.net.invite.is_empty() {
                t.tip(ui, loc("邀请格式不完整，请重新复制。"))
            }
            ui.horizontal_wrapped(|ui| {
                let self_connection = dest
                    .as_ref()
                    .is_ok_and(|addr| self.net.host.as_ref().is_some_and(|h| h.addr == *addr));
                if self_connection {
                    t.tip(ui, loc("本机测试请在另一个盘序窗口粘贴邀请。"))
                }
                if ui
                    .add_enabled_ui(dest.is_ok() && !self_connection, |ui| {
                        t.primary(ui, "请求连接")
                    })
                    .inner
                {
                    let code = Zeroizing::new(std::mem::take(&mut self.net.invite));
                    self.job("加载只读共享镜像", move |m| {
                        let remote = share::Remote::connect(&code, m)?;
                        Ok(Outcome::Open(Media::load(Source::Shared(remote), m)?))
                    });
                }
                if t.btn(ui, "清空输入") {
                    drop(Zeroizing::new(std::mem::take(&mut self.net.invite)))
                }
            });
            t.tip(ui,loc("对方确认后，镜像会出现在磁盘总览。关闭该来源即可断开连接。可在本地导出文件和备份。"));
            return;
        }
        if let Some(host) = &self.net.host {
            t.section(ui, "本次只读共享");
            ui.label(format!(
                "{}   ·   {}   ·   {}",
                host.name,
                bytes(host.len),
                host.addr
            ));
            let mut finish = false;
            match host.state() {
                State::Listening => {
                    t.tip(ui,loc("将一次性邀请私下交给接收方。不要公开邀请，注意系统剪贴板历史和跨设备同步。"));
                    if let Some(code) = host.invite()
                        && t.primary(ui, "复制一次性邀请")
                    {
                        ui.ctx().copy_text(code.to_owned())
                    }
                    if host.addr.ip().is_loopback() {
                        t.note(ui,loc("当前地址仅供本机两个窗口测试。两台电脑连接时，请停止并用本机局域网地址重新创建。"))
                    }
                }
                State::Pending(addr) => {
                    t.note(ui,format!("{} 请求读取整张镜像。请通过其他方式核实对方身份。确认后，对方可以保留镜像的完整副本。",addr.ip()));
                    ui.horizontal_wrapped(|ui| {
                        if t.btn(ui, "拒绝并结束") {
                            host.decide(false)
                        }
                        if t.primary(ui, "允许这一台只读访问") {
                            host.decide(true)
                        }
                    });
                }
                State::Reading(_) => t.tip(
                    ui,
                    loc("此次邀请已失效。可随时停止后续传输，接收方已取得的数据仍会保留。"),
                ),
                State::Ended(why) => {
                    t.tip(ui, loc(why));
                    finish = t.btn(ui, "返回共享设置");
                }
            }
            if finish {
                self.net.stop()
            }
            return;
        }
        t.section(ui, "向一台电脑共享镜像");
        let list = self
            .disks
            .iter()
            .enumerate()
            .filter(|(_, d)| matches!(d.source, Source::Archive { .. } | Source::Image { .. }))
            .map(|(i, d)| (i, format!("{}  ·  {}  ·  {}", d.name, d.bus, bytes(d.len))))
            .collect::<Vec<_>>();
        let sel = list.iter().find(|(i, _)| *i == self.idx);
        let mut chosen = sel.map(|(i, _)| *i);
        ui.horizontal_wrapped(|ui| {
            ComboBox::from_id_salt("image_to_share")
                .width(315.)
                .truncate()
                .selected_text(sel.map(|s| s.1.as_str()).unwrap_or("选择已打开的镜像"))
                .show_ui(ui, |ui| {
                    for (i, title) in &list {
                        ui.selectable_value(&mut chosen, Some(*i), title);
                    }
                });
            if t.btn(ui, "打开镜像")
                && let Some(p) = file_pick()
            {
                self.open(p, None, None)
            }
        });
        if let Some(i) = chosen
            && i != self.idx
        {
            self.select(i);
            self.net.approved = None;
            return;
        }
        let d = chosen.and_then(|i| self.disks.get(i).cloned());
        if let Some(path) = d.as_ref().and_then(|d| d.source.file()) {
            t.tip(ui, path_str(path));
        }
        t.tip(ui,loc("支持单文件镜像和 SDI。物理磁盘或组合卷请先备份为镜像。输入本机私有网络地址，端口 0 表示自动分配。"));
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("监听地址"));
            field(ui, &mut self.net.local, 235., "192.168.1.5:0");
            if self.net.local.starts_with("127.") {
                t.pill(ui, loc("仅本机"), t.muted, t.low)
            }
        });
        t.note(ui,loc("共享内容包括整张镜像内的空闲区域、已删除记录和可能的隐私数据。接收方可以复制它们。"));
        let Some(d) = d else {
            self.net.approved = None;
            return;
        };
        let id = format!("{}|{}", d.key(), self.net.local);
        let mut ready = self.net.approved.as_ref() == Some(&id);
        if ui
            .checkbox(
                &mut ready,
                loc("我已核对这张镜像及地址，准备向指定人员共享"),
            )
            .changed()
        {
            self.net.approved = ready.then_some(id);
        }
        if ui
            .add_enabled_ui(ready, |ui| t.primary(ui, "生成 2 分钟有效的邀请"))
            .inner
        {
            self.net.approved = None;
            let address = self.net.local.clone();
            self.job("准备只读共享", move |m| {
                let host = Host::create(&d, &address, m)?;
                Ok(Outcome::Sharing(host, d.key()))
            });
        }
    }
}
