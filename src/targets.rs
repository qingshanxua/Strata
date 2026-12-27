//! User-initiated Windows device operations. There is deliberately no command line
//! entry point. All commits require an inspected, short-lived, exact selection.
use crate::{
    device::{self, Area, Physical},
    flow::*,
    media::{Media, Source},
    winops,
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::*, Storage::FileSystem::FILE_SHARE_READ,
};
const ACTIONS: &str = include_str!("windows/volume_actions.ps1");
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Letter,
    Remove,
    Trim,
    Eject,
    Offline,
    Online,
    ReadOnly,
    AllowWrite,
    Restore,
}
impl Action {
    pub const ALL: [Self; 9] = [
        Self::Letter,
        Self::Remove,
        Self::Trim,
        Self::Eject,
        Self::Offline,
        Self::Online,
        Self::ReadOnly,
        Self::AllowWrite,
        Self::Restore,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Letter => "分配或更换盘符",
            Self::Remove => "移除盘符",
            Self::Trim => "卷 ReTrim",
            Self::Eject => "安全弹出",
            Self::Offline => "磁盘脱机",
            Self::Online => "磁盘联机",
            Self::ReadOnly => "设为只读",
            Self::AllowWrite => "撤销只读",
            Self::Restore => "还原整盘镜像",
        }
    }
    pub fn partition(self) -> bool {
        matches!(self, Self::Letter | Self::Remove | Self::Trim)
    }
    pub fn warning(self) -> &'static str {
        match self {
            Self::Letter | Self::Remove => {
                "直接调整本机挂载点。依赖当前盘符的程序和快捷方式可能失效。"
            }
            Self::Trim => {
                "会向设备提交空闲区回收请求，已删除数据可能随即失去恢复机会。待抢救的盘请勿执行。"
            }
            Self::Eject => "请求系统弹出整台外部磁盘。请先关闭该设备中的文件并等待 Windows 确认。",
            Self::ReadOnly => {
                "设置 Windows 磁盘只读属性。仍须避免其他系统写入，请先关闭正在使用的文件。"
            }
            Self::AllowWrite => {
                "撤销磁盘的软件只读标志。执行后系统和应用可能立即写入，取证或待恢复介质请勿执行。"
            }
            Self::Offline => {
                "将断开该盘上的卷。先保存文档并退出使用它们的程序。系统卷、引导卷与分页文件盘均受保护。"
            }
            Self::Online => {
                "使磁盘重新联机。Windows 可能重新挂载分区。存在重复磁盘标识时请先处理冲突。"
            }
            Self::Restore => {
                "不可撤销。将完整覆盖另一块已脱机的物理磁盘，包括原有分区和文件。请先确认目标数据已有独立备份。中断可能使目标不可用。"
            }
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Letter => "add",
            Self::Remove => "remove",
            Self::Trim => "trim",
            Self::Eject => "eject",
            Self::Offline => "offline",
            Self::Online => "online",
            Self::ReadOnly => "readonly",
            Self::AllowWrite => "writable",
            Self::Restore => "restore",
        }
    }
}
#[derive(Clone)]
pub struct Choice {
    pub disk: Physical,
    pub part: Option<Area>,
    pub action: Action,
    pub letter: String,
    pub image: Option<Box<Media>>,
}
#[derive(serde::Deserialize)]
struct Binding {
    fingerprint: String,
    old: String,
    offline: bool,
    readonly: bool,
}
pub struct Plan {
    choice: Choice,
    binding: Binding,
    issued: Instant,
    phrase: String,
    pub description: String,
}
fn protect(ch: &Choice) -> Result<()> {
    let p = &ch.disk;
    ensure!(
        winops::elevated(),
        "直接设备操作要求管理员权限。常规浏览和镜像处理可在普通权限下完成。"
    );
    p.verify_identity()?;
    ensure!(
        matches!(
            p.bus.as_str(),
            "USB" | "SD" | "MMC" | "SATA" | "ATA" | "NVMe" | "SAS" | "SCSI"
        ),
        "当前总线类型仅开放只读功能"
    );
    let mut critical = vec![
        winops::system32()?.join("kernel32.dll"),
        std::env::current_exe()?,
    ];
    if let Ok(profile) = std::env::var("USERPROFILE") {
        critical.push(std::path::Path::new(&profile).join("NTUSER.DAT"))
    }
    for path in critical {
        let owners = device::output_disk(&path).context("未能核对运行环境所在磁盘，已停止")?;
        ensure!(
            !owners.is_empty() && !owners.contains(&p.n),
            "已保护 Windows、当前用户目录与盘序运行文件所在磁盘"
        );
    }
    if ch.action.partition() {
        let a = ch.part.as_ref().context("请选择普通数据分区")?;
        ensure!(
            a.bytes > 0
                && a.end() <= p.len
                && p.parts
                    .iter()
                    .any(|part| part.start == a.start && part.bytes == a.bytes),
            "所选分区不属于目标设备"
        );
        if ch.action == Action::Letter {
            ensure!(
                ch.letter.len() == 1 && (b'D'..=b'Z').contains(&ch.letter.as_bytes()[0]),
                "新盘符请使用 D 到 Z 的单个字母"
            )
        }
        if ch.action == Action::Trim {
            ensure!(p.trim == Some(true), "设备未明确报告支持 TRIM")
        }
    }
    if ch.action == Action::Restore {
        let image = ch.image.as_ref().context("请先选择一份已加载的完整镜像")?;
        ensure!(
            matches!(
                image.source,
                Source::Image { .. } | Source::Archive { base: None, .. }
            ),
            "请先将差分或阵列来源导出为独立的完整镜像"
        );
        ensure!(
            image.len == p.len && image.sector == p.sector,
            "目标容量和逻辑扇区大小必须与镜像完全一致"
        );
        ensure!(image.len.is_multiple_of(p.sector as u64), "镜像未对齐扇区");
        let src = image.source.file().context("未找到源镜像文件")?;
        let owners = device::output_disk(src)?;
        ensure!(
            !owners.is_empty() && !owners.contains(&p.n),
            "源镜像必须位于另一个本地物理盘"
        );
    }
    Ok(())
}
fn native(c: &Choice, binding: Option<&str>, m: &Meter) -> Result<String> {
    let p = &c.disk;
    let args: [(&str, OsString); 9] = [
        ("STRATA_DEVICE", p.n.to_string().into()),
        ("STRATA_BYTES", p.len.to_string().into()),
        ("STRATA_LSS", p.sector.to_string().into()),
        ("STRATA_ACTION", c.action.key().into()),
        ("STRATA_LETTER", c.letter.clone().into()),
        (
            "STRATA_OFFSET",
            c.part.as_ref().map_or(0, |a| a.start).to_string().into(),
        ),
        (
            "STRATA_REGION",
            c.part.as_ref().map_or(0, |a| a.bytes).to_string().into(),
        ),
        (
            "STRATA_PHASE",
            if binding.is_some() {
                "commit"
            } else {
                "inspect"
            }
            .into(),
        ),
        ("STRATA_BINDING", binding.unwrap_or_default().into()),
    ];
    winops::script(ACTIONS, &args, m, false)
}
pub fn inspect(c: Choice, m: &Meter) -> Result<Plan> {
    protect(&c)?;
    m.begin("只读核对磁盘和 Windows 挂载状态", 0, false);
    let b: Binding =
        serde_json::from_str(&native(&c, None, m)?).context("系统未返回可核对的设备状态")?;
    ensure!(
        b.fingerprint.len() == 64 && b.fingerprint.bytes().all(|x| x.is_ascii_hexdigit()),
        "设备身份无效"
    );
    let p = &c.disk;
    let mut line = format!(
        "磁盘 {}   ·   {}   ·   {}   ·   {} 字节\n{}   ·   逻辑扇区 {} B   ·   {}{}",
        p.n,
        p.model,
        p.bus,
        p.len,
        bytes(p.len),
        p.sector,
        if b.offline { "脱机" } else { "联机" },
        if b.readonly { "  /  只读" } else { "" }
    );
    if let Some(part) = &c.part {
        line += &format!(
            "\n分区 {}   {}   ·   起点 {} B   ·   {}",
            part.number,
            part.title(),
            part.start,
            bytes(part.bytes)
        );
    }
    if c.action == Action::Letter {
        line += &format!(
            "\n当前盘符 {}   →   {}:",
            if b.old.is_empty() {
                "无".to_owned()
            } else {
                format!("{}:", b.old)
            },
            c.letter
        );
    }
    if c.action == Action::Restore {
        ensure!(b.offline && !b.readonly, "目标未脱机或受写保护");
        let _read = p.offline_destination(false)?;
        let image = c.image.as_ref().context("未选择镜像")?;
        let source = image.source.file().context("镜像来源无效")?;
        line += &format!(
            "\n写入来源   {}\n整盘 {}  ·  {} 个分区",
            source.display(),
            bytes(image.len),
            image.areas.len()
        );
    }
    let word = if c.action == Action::Restore {
        "覆盖"
    } else {
        "确认"
    };
    let phrase = format!(
        "{word}磁盘{}-{}",
        p.n,
        Uuid::new_v4().simple().to_string()[..6].to_ascii_uppercase()
    );
    m.check()?;
    Ok(Plan {
        choice: c,
        binding: b,
        issued: Instant::now(),
        phrase,
        description: line,
    })
}
impl Plan {
    pub fn action(&self) -> Action {
        self.choice.action
    }
    pub fn phrase(&self) -> &str {
        &self.phrase
    }
    pub fn expired(&self) -> bool {
        self.issued.elapsed() > Duration::from_secs(180)
    }
    pub fn commit(self, text: &str, m: &Meter) -> Result<String> {
        ensure!(
            !self.expired() && text.trim() == self.phrase,
            "目标核对已过期或确认词不一致"
        );
        let c = &self.choice;
        protect(c)?;
        m.check()?;
        let n = c.disk.n;
        if c.action == Action::Restore {
            let d = c.image.as_ref().context("缺少镜像")?;
            let no_change = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(d.source.file().context("缺少镜像路径")?)?;
            let mut src = d.source.open(m)?;
            // Verify input before requesting a write handle. On a damaged SDI
            // the entire operation stops before accessing a writable target.
            let digest = hash_range(&mut src, 0, d.len, m)?;
            if matches!(d.source, Source::Archive { .. }) {
                ensure!(
                    d.source.sdi(m)?.info.sha256 == digest,
                    "备份的逻辑摘要不匹配"
                );
            }
            protect(c)?;
            let ok = native(c, Some(&self.binding.fingerprint), m)?;
            ensure!(ok == "STRATA_OFFLINE_CHECKED", "未能再次确认脱机状态");
            m.check()?;
            let mut out = c.disk.offline_destination(true)?;
            copy_exact(
                &mut src,
                &mut out,
                d.len,
                d.sector,
                &digest,
                m,
                device::require_offline,
            )
            .with_context(|| {
                format!("目标磁盘 {n} 可能仅写入一部分，请保持脱机并重新从完整镜像还原")
            })?;
            drop(out);
            drop(no_change);
            return Ok(format!(
                "磁盘 {n} 写入后整盘回读一致。目标保持脱机。\n逻辑 SHA-256  {digest}"
            ));
        }
        let msg = native(c, Some(&self.binding.fingerprint), m)?;
        if c.action == Action::Eject {
            c.disk.recheck()?;
            request_eject(&msg)?;
            Ok(format!(
                "Windows 已接受磁盘 {n} 的弹出请求，请等待系统提示。"
            ))
        } else {
            ensure!(msg == "STRATA_ACTION_DONE", "请刷新并核对目标设备状态");
            Ok(format!(
                "磁盘 {n} 的「{}」操作已经结束。请刷新设备列表。",
                c.action.name()
            ))
        }
    }
}
fn request_eject(pnp: &str) -> Result<()> {
    ensure!(
        pnp.len() < 2048 && pnp.contains('\\') && !pnp.chars().any(char::is_control),
        "设备路径无效"
    );
    let id = pnp.encode_utf16().chain([0]).collect::<Vec<_>>();
    let mut node = 0;
    let mut veto = 0;
    let mut data = [0u16; 512];
    let ok = unsafe { CM_Locate_DevNodeW(&mut node, id.as_ptr(), 0) };
    ensure!(ok == CR_SUCCESS && node != 0, "系统未找到外部设备");
    let code = unsafe {
        CM_Request_Device_EjectW(node, &mut veto, data.as_mut_ptr(), data.len() as u32, 0)
    };
    if code != CR_SUCCESS {
        bail!(
            "Windows 拒绝了弹出请求。请先关闭正在使用设备的文件。系统代码 {code}，否决类型 {veto}"
        )
    }
    Ok(())
}
/// The only whole-disk output path. Tests always use a private ordinary file.
fn copy_exact<R: Read + Seek>(
    src: &mut R,
    out: &mut std::fs::File,
    len: u64,
    ss: u32,
    expected: &str,
    m: &Meter,
    guard: fn(&std::fs::File) -> Result<()>,
) -> Result<()> {
    ensure!(
        (512..=65536).contains(&ss)
            && ss.is_power_of_two()
            && len > 0
            && len.is_multiple_of(ss as u64),
        "扇区尺寸无效"
    );
    let mut slab = vec![0u8; (2 << 20) + 65536];
    let shift = slab.as_ptr().align_offset(65536);
    ensure!(shift < 65536, "系统分配的缓冲区未对齐");
    let buf = &mut slab[shift..shift + (2 << 20)];
    m.check()?;
    src.rewind()?;
    out.rewind()?;
    let mut done = 0;
    m.begin("正在写入已确认的脱机目标", len, true);
    while done < len {
        m.check()?;
        if done % (32 << 20) == 0 {
            guard(out)?
        }
        let size = buf.len().min((len - done) as usize);
        src.read_exact(&mut buf[..size])?;
        out.write_all(&buf[..size])?;
        done += size as u64;
        m.progress(done, len);
    }
    out.sync_all()?;
    guard(out)?;
    out.rewind()?;
    let mut check = Sha256::new();
    done = 0;
    m.begin("回读整盘并核对 SHA-256", len, true);
    while done < len {
        m.check()?;
        let size = buf.len().min((len - done) as usize);
        out.read_exact(&mut buf[..size])?;
        check.update(&buf[..size]);
        done += size as u64;
        m.progress(done, len);
    }
    guard(out)?;
    ensure!(expected == hex(&check.finalize()), "目标内容摘要不一致");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn file_only_destination_guards() -> Result<()> {
        let data = vec![39u8; (4 << 20) + 4096];
        let n = data.len() as u64;
        let mut r = Cursor::new(data.clone());
        let mut out = tempfile::tempfile()?;
        out.set_len(n)?;
        let meter = Meter::default();
        let sum = hash_range(&mut r, 0, n, &meter)?;
        assert!(
            copy_exact(&mut r, &mut out, n, 512, &sum, &meter, |_| bail!(
                "模拟脱机锁变化"
            ))
            .is_err()
        );
        assert_eq!(read_at(&mut out, 0, 4096)?, vec![0; 4096]);
        assert!(copy_exact(&mut r, &mut out, n - 1, 4096, &sum, &meter, |_| Ok(())).is_err());
        copy_exact(&mut r, &mut out, n, 4096, &sum, &meter, |_| Ok(()))?;
        assert_eq!(read_at(&mut out, 0, n as usize)?, data);
        assert!(copy_exact(&mut r, &mut out, n, 512, "wrong", &meter, |_| Ok(())).is_err());
        Ok(())
    }
}
