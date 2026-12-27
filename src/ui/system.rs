use super::*;
use strata::machine::{self, Platform};
use strata::winops::{self, Info as Query, Native};
use strata::{deploy, legacy};
pub(super) struct System {
    pub result: String,
    pub image: String,
    pub tab: usize,
    vm: machine::Plan,
    ram: String,
    cores: String,
    deploy: usize,
    index: String,
    size: String,
    pub consent: bool,
    pe_dir: String,
    pe_cap: String,
    style: legacy::Style,
    legacy_cap: String,
}
impl Default for System {
    fn default() -> Self {
        Self {
            result: String::new(),
            image: String::new(),
            tab: 0,
            vm: machine::Plan::default(),
            ram: "4096".to_owned(),
            cores: "2".to_owned(),
            deploy: 0,
            index: "1".into(),
            size: "64".into(),
            consent: false,
            pe_dir: String::new(),
            pe_cap: "4294967296".into(),
            style: Default::default(),
            legacy_cap: String::new(),
        }
    }
}
impl App {
    fn legacy(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "转换传统 USB 启动布局");
        t.tip(ui,loc("选择一份已有引导文件和卷引导代码的 FAT12、FAT16 或 FAT32 卷。保留原有文件，生成独立的 512 B 扇区镜像。"));
        if self.disks.is_empty() {
            t.note(ui, loc("请先打开启动盘镜像。"));
            return;
        }
        self.common(ui);
        ui.horizontal_wrapped(|ui| {
            for style in legacy::Style::ALL {
                if t.tab(ui, self.sys.style == style, style.name()) {
                    self.sys.style = style
                }
            }
        });
        t.tip(
            ui,
            match self.sys.style {
                legacy::Style::Floppy => "直接从扇区 0 放置卷引导记录，无硬盘分区表。",
                legacy::Style::Zip => {
                    "64 磁头、每磁道 32 扇区。在 MBR 第 4 表项建立活动分区，起始 LBA 32。"
                }
                legacy::Style::Disk => {
                    "建立 MBR 和活动主分区，卷从 1 MiB 开始。使用盘序 BIOS / EDD 引导代码。"
                }
            },
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("总容量（字节）"));
            field(ui, &mut self.sys.legacy_cap, 196., "留空按来源自动计算");
            if let Some(d) = self.current().cloned() {
                if t.btn(ui, "沿用整盘容量") {
                    self.sys.legacy_cap = d.len.to_string()
                }
                if t.btn(ui, "自动") {
                    self.sys.legacy_cap.clear()
                }
            }
        });
        t.note(ui,loc("仅转换布局。需另备可启动的系统文件，未内置 DOS。引导代码原有的寻址、磁盘编号及固件均会影响启动。"));
        if t.primary(ui, "生成 USB 镜像") {
            self.action(|app| {
                let d = app.require()?;
                let span = d.range(app.part)?;
                let size = if app.sys.legacy_cap.trim().is_empty() {
                    None
                } else {
                    Some(quantity(&app.sys.legacy_cap)?)
                };
                let style = app.sys.style;
                if let Some(dest) = save_as(&format!("{}.img", style.name())) {
                    app.job("转换 USB 启动布局", move |m| {
                        legacy::wrap(&d, span, &dest, style, size, m)?;
                        Ok(Outcome::Open(Media::image(&dest, None, None, m)?))
                    });
                }
                Ok(())
            })
        }
    }
    fn prepare_pe(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "制作 WinPE 介质镜像");
        t.tip(ui,loc("选择 Windows ADK 中 Copype 生成的 x64 Media 文件夹。程序会写入活动 FAT32 分区，附带盘序，并从镜像逐个回读文件核对 SHA-256。"));
        ui.horizontal_wrapped(|ui| {
            field(
                ui,
                &mut self.sys.pe_dir,
                (ui.available_width() - 124.).clamp(200., 670.),
                "选择含 Sources 和 EFI 的目录",
            );
            if t.btn(ui, "浏览目录")
                && let Some(d) = rfd::FileDialog::new().pick_folder()
            {
                self.sys.pe_dir = d.display().to_string()
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("镜像容量（字节）"));
            field(ui, &mut self.sys.pe_cap, 151., "4294967296");
            if let Ok(n) = quantity(&self.sys.pe_cap) {
                t.pill(ui, size(n, self.decimal), t.accent, t.tint)
            }
            if let Some(d) = self.current().cloned() {
                if t.btn(ui, "采用所选磁盘容量") {
                    self.sys.pe_cap = d.len.to_string()
                }
                t.tip(ui, &d.name);
            }
        });
        t.tip(ui,loc("容量按 512 字节对齐，启动分区最多 32 GiB。若之后要写入 U 盘，请填写与目标完全相同的容量。"));
        t.note(ui,loc("此步骤只生成新 IMG 文件。介质内的 Strata 文件夹含程序。需要随 PE 启动时，请先在「PE 启动与清理」中另存 boot.wim。PE 驱动、图形组件及启动兼容性须在目标机器验证。"));
        if t.primary(ui, "另存为启动镜像") {
            self.action(|app| {
                let root = picked(&app.sys.pe_dir)?;
                let bytes = quantity(&app.sys.pe_cap)?;
                if let Some(path) = save_as("Strata-WinPE.img") {
                    let tools = strata::pe::Tools::current()?;
                    app.job("制作 WinPE 镜像", move |m| {
                        strata::pe::build(&root, &path, bytes, &tools, m)?;
                        Ok(Outcome::Open(Media::image(&path, None, None, m)?))
                    });
                }
                Ok(())
            })
        }
    }
    fn deployment(&mut self, ui: &mut Ui) {
        let t = self.t;
        t.section(ui, "创建可引导的 UEFI 磁盘映像");
        ui.horizontal_wrapped(|ui| {
            for (mode, name) in ["部署 WIM / ESD", "迁移离线系统卷", "迁移当前 Windows"]
                .iter()
                .enumerate()
            {
                if t.tab(ui, self.sys.deploy == mode, name) {
                    self.sys.deploy = mode;
                    self.sys.consent = false;
                }
            }
        });
        match self.sys.deploy {
            0 => {
                choose(
                    ui,
                    t,
                    &mut self.sys.image,
                    "选择可信的 install.wim 或 install.esd",
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc("映像索引"));
                    field(ui, &mut self.sys.index, 64., "1");
                    ui.label(loc("磁盘容量 GiB"));
                    field(ui, &mut self.sys.size, 83., "64");
                    if t.btn(ui, "检查映像版本") {
                        self.action(|app| {
                            let file = picked(&app.sys.image)?;
                            app.job("读取安装映像索引", move |m| {
                                Ok(Outcome::SystemInfo(winops::information(
                                    Query::Images,
                                    Some(&file),
                                    m,
                                )?))
                            });
                            Ok(())
                        })
                    }
                });
            }
            1 => {
                if self.disks.is_empty() {
                    t.tip(ui, loc("先打开包含 Windows 分区的离线镜像。"));
                    return;
                }
                self.common(ui);
                t.tip(ui,loc("请选择含 Windows 目录的 NTFS 分区。只迁移该卷的已分配区段，新建 GPT 与引导文件，不包含其他分区。"));
            }
            _ => {
                t.note(ui,loc("会为本机 Windows 卷新建临时 VSS 快照，并在复制后释放本次快照。目标必须位于其他物理磁盘。请先保存工作、关闭数据库等写入任务，并确认系统有足够的快照空间。"));
                t.tip(ui,loc("只迁移当前系统卷。使用中的文件可能缺少应用层一致性。输出可能包含系统账户与未加密数据，请妥善保管。"));
            }
        }
        t.tip(ui,loc("生成独立的 GPT / EFI / MSR / Windows 磁盘，部署到新 VHDX。需 Windows 管理员权限、512 B 源扇区及本地 NTFS 暂存空间。"));
        t.note(ui,loc("测试功能。Windows 会临时挂载新建的磁盘，分配两个盘符并写入离线引导文件。系统服务执行时取消会延后，完成后请先用虚拟机验证。"));
        ui.checkbox(
            &mut self.sys.consent,
            loc("我已核对来源并同意临时挂载新磁盘，仅写入新文件"),
        );
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(self.sys.consent, |ui| {
                if t.primary(ui, "选择新 VHDX 并开始") {
                    self.action(|app| {
                        let source = match app.sys.deploy {
                            0 => deploy::Source::Installation {
                                file: Stamp::capture(picked(&app.sys.image)?)?,
                                index: num(&app.sys.index)?,
                                size_gib: num(&app.sys.size)?,
                            },
                            1 => deploy::Source::Windows {
                                media: Box::new(app.require()?),
                                part: app.part.context("请选择系统分区")?,
                            },
                            _ => deploy::Source::Running,
                        };
                        if let Some(dest) = save_as("Windows.vhdx") {
                            app.sys.consent = false;
                            app.job("生成 Windows VHDX", move |m| {
                                let note = deploy::create(&source, &dest, m)?;
                                Ok(Outcome::Written(dest, note))
                            });
                        }
                        Ok(())
                    })
                }
            });
            if !winops::elevated() {
                t.pill(ui, "当前未提升权限", t.alert, t.warm)
            }
        });
    }
    fn vm_export(&mut self, ui: &mut Ui) {
        let t = self.t;
        if self.disks.is_empty() {
            t.tip(ui, loc("请先打开系统盘的离线镜像。"));
            return;
        }
        self.common(ui);
        t.tip(ui,loc("使用整个来源。物理设备上的运行中系统未做快照，建议先关机并从独立环境制作离线镜像。"));
        let st = &mut self.sys;
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("目标平台"));
            for p in [Platform::Vmware, Platform::VirtualBox, Platform::HyperV] {
                if t.tab(ui, st.vm.platform == p, p.name()) {
                    st.vm.platform = p
                }
            }
        });
        if st.vm.platform != Platform::HyperV {
            ui.horizontal_wrapped(|ui| {
                ui.label(loc("内存 MiB"));
                field(ui, &mut st.ram, 88., "4096");
                ui.label(loc("处理器"));
                field(ui, &mut st.cores, 55., "2");
                ui.checkbox(&mut st.vm.uefi, "UEFI");
                ui.checkbox(&mut st.vm.windows, loc("Windows 客体"));
            });
            t.tip(
                ui,
                if st.vm.platform == Platform::Vmware {
                    "生成 VMDK 与 VMX 配置。"
                } else {
                    "生成 VDI 与 VBOX 配置。"
                },
            );
        } else {
            t.tip(ui, loc("生成动态 VHDX，可作为现有磁盘加载。"))
        }
        t.note(
            ui,
            loc("程序仅导出文件。客体系统能否启动还取决于引导、驱动和加密状态。"),
        );
        if t.primary(ui, "选择目录并导出") {
            self.action(|app| {
                let d = app.require()?;
                let mut plan = app.sys.vm.clone();
                if plan.platform != Platform::HyperV {
                    plan.cpus = num(&app.sys.cores)?;
                    plan.ram_mib = num(&app.sys.ram)?;
                }
                if let Some(parent) = rfd::FileDialog::new().pick_folder() {
                    app.job("导出虚拟机", move |m| {
                        Ok(Outcome::Written(
                            machine::export(&d, &parent, &plan, m)?,
                            format!("{} 已导出，详见目录内说明", plan.platform.name()),
                        ))
                    })
                }
                Ok(())
            })
        }
    }
    pub(super) fn system(&mut self, ui: &mut Ui) {
        let t = self.t;
        card(ui, t, 19, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (i, name) in [
                    "引导与恢复",
                    "Windows 卷",
                    "安装映像",
                    "导出虚拟机",
                    "系统工具",
                    "Windows 迁移",
                    "设备操作",
                    "WinPE 介质",
                    "USB 启动布局",
                    "USB 批量",
                    "离线 BCD",
                    "PE 启动与清理",
                    "离线 UEFI",
                ]
                .iter()
                .enumerate()
                {
                    if t.tab(ui, self.sys.tab == i, name) {
                        self.sys.tab = i;
                        self.sys.result.clear();
                        self.drives = Default::default();
                        self.sys.consent = false;
                    }
                }
            });
            t.line(ui);
            ui.add_space(4.);
            let mut query = None;
            match self.sys.tab {
                0 => {
                    t.section(ui, "本机引导配置");
                    t.tip(
                        ui,
                        loc("通过 Windows 读取启动管理器与恢复环境。部分查询需要管理员权限。"),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if t.primary(ui, "读取 UEFI 启动项") {
                            query = Some(Query::Boot)
                        }
                        if t.btn(ui, "系统与 VHD 启动项") {
                            query = Some(Query::VirtualBoot)
                        }
                        if t.btn(ui, "Windows RE 状态") {
                            query = Some(Query::Recovery)
                        }
                    });
                }
                1 => {
                    t.section(ui, "卷与存储池");
                    t.tip(ui, loc("列出当前 Windows 的卷空间、存储池和加密状态。"));
                    ui.horizontal_wrapped(|ui| {
                        if t.primary(ui, "读取本地卷") {
                            query = Some(Query::Volumes)
                        }
                        if t.btn(ui, "存储池与虚拟磁盘") {
                            query = Some(Query::Pools)
                        }
                        if t.btn(ui, "离线解析存储池") {
                            self.go(Page::Virtual);
                            self.storage.virtual_tab = 8;
                        }
                        if t.btn(ui, "BitLocker 状态") {
                            query = Some(Query::Encryption)
                        }
                    });
                }
                2 => {
                    t.section(ui, "Windows 安装映像");
                    t.tip(ui, loc("通过本机 DISM 查看 WIM / ESD 可用版本和映像索引。"));
                    choose(
                        ui,
                        t,
                        &mut self.sys.image,
                        "选择 install.wim 或 install.esd",
                    );
                    if t.primary(ui, "读取映像索引") {
                        query = Some(Query::Images)
                    }
                }
                3 => self.vm_export(ui),
                5 => self.deployment(ui),
                6 => self.device_actions(ui),
                7 => self.prepare_pe(ui),
                8 => self.legacy(ui),
                9 => self.usb_batch(ui),
                10 => self.bcd_editor(ui),
                11 => self.integrate(ui),
                12 => self.firmware_editor(ui),
                _ => {
                    t.section(ui, "打开 Windows 系统工具");
                    t.tip(ui,loc("以下按钮会启动单独的系统窗口。其操作可能直接更改磁盘，请仔细核对目标。"));
                    ui.horizontal_wrapped(|ui| {
                        for (tool, name) in [
                            (Native::Disks, "磁盘管理"),
                            (Native::Bitlocker, "BitLocker"),
                            (Native::Recovery, "创建恢复驱动器"),
                            (Native::Storage, "存储空间"),
                            (Native::Backup, "系统备份"),
                        ] {
                            if t.button(ui, Icon::Arrow, name, false).clicked() {
                                self.action(|_| winops::open_native(tool))
                            }
                        }
                    });
                }
            }
            if let Some(query) = query {
                self.action(|app| {
                    let path = if query == Query::Images {
                        Some(picked(&app.sys.image)?)
                    } else {
                        None
                    };
                    app.job("查询 Windows", move |m| {
                        Ok(Outcome::SystemInfo(winops::information(
                            query,
                            path.as_deref(),
                            m,
                        )?))
                    });
                    Ok(())
                })
            }
        });
        if !self.sys.result.is_empty() {
            ui.add_space(7.);
            card(ui, t, 17, |ui| {
                ui.horizontal(|ui| {
                    t.section(ui, "系统返回的结果");
                    right(ui, |ui| {
                        if t.btn(ui, "复制结果") {
                            ui.ctx().copy_text(self.sys.result.clone())
                        }
                        if t.btn(ui, "另存为文本")
                            && let Some(path) = save_as("系统查询结果.txt")
                        {
                            self.action(|app| save(&path, app.sys.result.as_bytes()))
                        }
                    });
                });
                ScrollArea::both()
                    .max_height(430.)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            eg::Label::new(RichText::new(&self.sys.result).monospace().size(13.))
                                .selectable(true)
                                .extend(),
                        );
                    });
            });
        }
    }
}
