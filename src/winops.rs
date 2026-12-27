//! Windows integrations use fixed commands and explicit local paths. No command is run on startup.
use crate::flow::Meter;
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::Read,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
pub fn elevated() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}
pub fn known_folder(desktop: bool) -> Result<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt, ptr::null_mut};
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, SHGetKnownFolderPath},
    };
    let folder = if desktop {
        FOLDERID_Desktop
    } else {
        FOLDERID_Documents
    };
    let mut p = null_mut();
    // The returned wide string belongs to the COM task allocator on both success and failure.
    let code = unsafe { SHGetKnownFolderPath(&folder, 0, null_mut(), &mut p) };
    let path = if code >= 0 && !p.is_null() {
        let mut n = 0usize;
        unsafe {
            while *p.add(n) != 0 {
                n += 1
            }
            Some(PathBuf::from(OsString::from_wide(
                std::slice::from_raw_parts(p, n),
            )))
        }
    } else {
        None
    };
    if !p.is_null() {
        unsafe { CoTaskMemFree(p.cast()) }
    }
    path.filter(|x| x.is_dir())
        .context("Windows 未返回可用的文件夹，请手工选择导出目录")
}
pub(crate) fn system32() -> Result<PathBuf> {
    let mut b = [0u16; 32768];
    let len = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            b.as_mut_ptr(),
            b.len() as u32,
        )
    } as usize;
    ensure!(len > 0 && len < b.len(), "系统目录不可用");
    Ok(PathBuf::from(String::from_utf16(&b[..len])?))
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Info {
    Boot,
    Recovery,
    Encryption,
    Pools,
    Volumes,
    Images,
    VirtualBoot,
}
pub fn information(q: Info, file: Option<&Path>, m: &Meter) -> Result<String> {
    let body = match q {
        Info::Boot => {
            r#"& "$env:SystemRoot\System32\bcdedit.exe" /enum FIRMWARE
if($LASTEXITCODE -ne 0){ throw '需要管理员权限或本机不支持 UEFI 枚举' }"#
        }
        Info::Recovery => {
            r#"& "$env:SystemRoot\System32\reagentc.exe" /info
if($LASTEXITCODE -ne 0){throw 'Windows RE 查询失败，请检查权限'}"#
        }
        Info::Encryption => {
            r#"& "$env:SystemRoot\System32\manage-bde.exe" -status
if($LASTEXITCODE -ne 0){throw '查询卷加密状态失败，请检查权限'}"#
        }
        Info::Pools => include_str!("windows/pool_inventory.ps1"),
        Info::Volumes => {
            r#"Get-Volume | Where-Object { $_.DriveType -in 'Fixed','Removable' } | Select-Object DriveLetter,FileSystemLabel,FileSystem,HealthStatus,Size,SizeRemaining | Sort-Object DriveLetter | Format-Table -AutoSize | Out-String -Width 180"#
        }
        Info::Images => {
            r#"& "$env:SystemRoot\System32\dism.exe" /English /Get-ImageInfo "/ImageFile:$env:STRATA_IMAGE"
if($LASTEXITCODE -ne 0){throw 'DISM 读取失败，请检查镜像路径和权限'}"#
        }
        Info::VirtualBoot => {
            r#"& "$env:SystemRoot\System32\bcdedit.exe" /enum OSLOADER
if($LASTEXITCODE -ne 0){throw '读取引导项失败，请检查管理员权限'}"#
        }
    };
    let mut args = vec![];
    if q == Info::Images {
        let p = file.context("请选择 WIM 或 ESD 安装映像")?;
        ensure!(
            p.extension().is_some_and(|v| matches!(
                v.to_str().unwrap_or("").to_lowercase().as_str(),
                "wim" | "esd"
            )),
            "仅接受 WIM 或 ESD"
        );
        crate::flow::regular(p)?;
        args.push(("STRATA_IMAGE", p.as_os_str().to_owned()));
    }
    script(body, &args, m, true)
}
const PREFIX: &str = r#"$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false)
$OutputEncoding=[Console]::OutputEncoding
"#;
pub(crate) fn script(
    body: &str,
    args: &[(&str, std::ffi::OsString)],
    m: &Meter,
    cancel: bool,
) -> Result<String> {
    let sys = system32()?;
    let mut cmd = Command::new(sys.join(r"WindowsPowerShell\v1.0\powershell.exe"));
    cmd.creation_flags(0x08000000)
        .current_dir(&sys)
        .args(["-NoProfile", "-NoLogo", "-NonInteractive", "-Command"])
        .arg(format!("{PREFIX}{body}"))
        .env("PSModulePath", sys.join(r"WindowsPowerShell\v1.0\Modules"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in args {
        cmd.env(name, value);
    }
    m.check()?;
    let mut proc = cmd.spawn()?;
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut result = vec![];
            let mut buf = [0; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if result.len() < (2 << 20) {
                    result.extend_from_slice(&buf[..n])
                }
            }
            String::from_utf8_lossy(&result).trim().to_owned()
        })
    };
    let stdout = read(Box::new(proc.stdout.take().unwrap()));
    let stderr = read(Box::new(proc.stderr.take().unwrap()));
    let status = loop {
        if let Some(status) = proc.try_wait()? {
            break status;
        }
        if cancel && m.check().is_err() {
            let _ = proc.kill();
            let _ = proc.wait();
            bail!("已取消查询")
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let out = stdout.join().unwrap_or_default();
    let err = stderr.join().unwrap_or_default();
    if !status.success() {
        bail!("Windows 命令未完成。\n{out}\n{err}")
    }
    Ok(if out.is_empty() {
        "查询已结束，没有返回条目。".to_owned()
    } else {
        out
    })
}
/// Opens only the built-in Recovery settings page. There is intentionally
/// no command to force an unattended restart.
pub fn recovery_settings() -> Result<()> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    use windows_sys::core::w;
    let instance = unsafe {
        ShellExecuteW(
            null_mut(),
            w!("open"),
            w!("ms-settings:recovery"),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    ensure!(
        instance as isize > 32,
        "本机系统设置不可用，请手动打开 Windows 恢复设置"
    );
    Ok(())
}
#[derive(Clone, Copy)]
pub enum Native {
    Disks,
    Bitlocker,
    Backup,
    Recovery,
    Storage,
}
pub fn open_native(tool: Native) -> Result<()> {
    let sys = system32()?;
    let (app, a) = match tool {
        Native::Disks => ("mmc.exe", vec![sys.join("diskmgmt.msc").into_os_string()]),
        Native::Bitlocker => (
            "control.exe",
            vec!["/name".into(), "Microsoft.BitLockerDriveEncryption".into()],
        ),
        Native::Backup => (
            "control.exe",
            vec!["/name".into(), "Microsoft.BackupAndRestoreCenter".into()],
        ),
        Native::Recovery => ("recoverydrive.exe", vec![]),
        Native::Storage => (
            "control.exe",
            vec!["/name".into(), "Microsoft.StorageSpaces".into()],
        ),
    };
    Command::new(sys.join(app))
        .current_dir(sys)
        .args(a)
        .spawn()?;
    Ok(())
}
