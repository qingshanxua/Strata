//! Reversible WinPE integration. The archive and overlay are private files.
//! No elevation, BCD change, mount, registry edit or reboot is performed here.
use crate::{flow::*, pe::Tools, winops::system32};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Cursor, Read, Write},
    os::windows::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

pub const DISTRIBUTION: &str = "https://wimlib.net/downloads/wimlib-1.14.5-windows-x86_64-bin.zip";
pub const PIN: &str = "2F446D6FA3866582175F1A22A7BE198EEEE0AEC7ABA5B4E04AD25C99EAE2D265";
const INIT:&[u8]=b"[LaunchApps]\r\n%SYSTEMROOT%\\System32\\wpeinit.exe\r\n%SYSTEMDRIVE%\\Strata\\Strata.exe\r\n%SYSTEMROOT%\\System32\\cmd.exe\r\n";
const SHELL: &str = "/windows/system32/winpeshl.ini";
const TOOL: &str = "/strata/strata.exe";
const CLI: &str = "/strata/strata-cli.exe";
const MARKER: &str = "/strata/pe-files.json";
const WPE: &str = "/windows/system32/wpeinit.exe";
const NET: &str = "/windows/system32/startnet.cmd";
const VERSION: &str = "StrataPE-1";
const ABSENT: &str = "所选 WIM 不是单映像的 x64 PE 启动介质";
const CHECK: &str = "启动文件与制作时不一致。请保留现有镜像并使用干净的备份";
fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: String,
    files: BTreeMap<String, String>,
}
fn extract_helper(dir: &Path, package: &Path) -> Result<()> {
    let z = read_limited(package, 2 << 20)?;
    ensure!(
        digest(&z) == PIN,
        "请选择官方 wimlib 1.14.5 Windows x86_64 原始 ZIP。校验值不符"
    );
    let mut archive = zip::ZipArchive::new(Cursor::new(z))?;
    for (name, sum) in [
        (
            "wimlib-imagex.exe",
            "34C0C4165591AD1F592837ED99D08273C58D6ED3FE0ED6360CF34E7B0739B353",
        ),
        (
            "libwim-15.dll",
            "BA853EE1E3FC5F5798581F02E8E066BA07A0A2375F0BF444FE981431FD508495",
        ),
    ] {
        let mut bytes = vec![];
        archive
            .by_name(name)?
            .take(2 << 20)
            .read_to_end(&mut bytes)?;
        ensure!(digest(&bytes) == sum, "WIM 辅助文件内容变化");
        save(&dir.join(name), &bytes)?;
    }
    Ok(())
}
struct Session<'a> {
    root: &'a Path,
    m: &'a Meter,
}
impl Session<'_> {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>, cap: usize) -> Result<Vec<u8>> {
        self.m.check()?;
        let sys = system32()?;
        let mut process = Command::new(self.root.join("wimlib-imagex.exe"))
            .args(args)
            .current_dir(self.root)
            .env("PATH", &sys)
            .env("TEMP", self.root)
            .env("TMP", self.root)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x00000008)
            .spawn()?;
        let reader = |mut s: Box<dyn Read + Send>, limit: usize| {
            thread::spawn(move || -> std::io::Result<Vec<u8>> {
                let mut buf = [0; 65536];
                let mut out = Vec::new();
                loop {
                    let n = s.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    let n = (limit + 1 - out.len()).min(n);
                    out.extend_from_slice(&buf[..n]);
                }
                Ok(out)
            })
        };
        let out = reader(Box::new(process.stdout.take().unwrap()), cap);
        let err = reader(Box::new(process.stderr.take().unwrap()), 32768);
        if let Some(data) = stdin
            && let Err(e) = process.stdin.take().unwrap().write_all(data)
        {
            let _ = process.kill();
            let _ = process.wait();
            let _ = out.join();
            let _ = err.join();
            return Err(e.into());
        }
        let code = loop {
            if let Some(code) = process.try_wait()? {
                break code;
            }
            if self.m.check().is_err() {
                let _ = process.kill();
                let _ = process.wait();
                let _ = out.join();
                let _ = err.join();
                bail!("已取消，工作目录由程序回收")
            }
            thread::sleep(Duration::from_millis(60));
        };
        let bytes = out
            .join()
            .map_err(|_| anyhow::anyhow!("读取 WIM 输出失败"))??;
        let error = err
            .join()
            .map_err(|_| anyhow::anyhow!("读取 WIM 诊断失败"))??;
        ensure!(
            code.success(),
            "WIM 操作失败（{}）。{}",
            code,
            String::from_utf8_lossy(&error)
        );
        ensure!(bytes.len() <= cap, "WIM 响应超出限制");
        Ok(bytes)
    }
    fn files(&self) -> Result<BTreeSet<String>> {
        let rows = self.run(&["dir", "boot.wim", "1"], None, 24 << 20)?;
        let mut files = BTreeSet::new();
        // Compare canonical ASCII component names only. Refuse unexpected
        // aliases in the Strata directory, and leave all other entries alone.
        for line in rows.split(|&x| x == b'\n') {
            let s = line.strip_suffix(b"\r").unwrap_or(line);
            if s.is_empty() {
                continue;
            }
            let name = String::from_utf8_lossy(s)
                .to_ascii_lowercase()
                .replace('\\', "/");
            ensure!(
                name.starts_with('/') && !name.contains('\0'),
                "WIM 目录格式异常"
            );
            if name == "/strata"
                || name.starts_with("/strata/")
                || [
                    SHELL,
                    NET,
                    WPE,
                    "/windows/system32/cmd.exe",
                    "/windows/system32/winpeshl.exe",
                ]
                .contains(&name.as_str())
            {
                ensure!(files.insert(name), "WIM 路径重复")
            }
        }
        Ok(files)
    }
    fn get(&self, name: &str, cap: usize) -> Result<Vec<u8>> {
        self.run(
            &["extract", "boot.wim", "1", name, "--to-stdout"],
            None,
            cap,
        )
    }
    fn check_media(&self, files: &BTreeSet<String>) -> Result<(String, String)> {
        for n in [
            WPE,
            NET,
            "/windows/system32/winpeshl.exe",
            "/windows/system32/cmd.exe",
        ] {
            ensure!(files.contains(n), "{ABSENT}，缺少 {n}");
        }
        let init = self.get(WPE, 16 << 20)?;
        validate_x64(&init)?;
        let existing = self.get(NET, 64 << 10)?;
        let line = std::str::from_utf8(&existing)
            .context("请提供标准 ADK 启动脚本")?
            .trim_start_matches('\u{feff}')
            .trim()
            .to_ascii_lowercase();
        ensure!(
            matches!(
                line.as_str(),
                "wpeinit" | "wpeinit.exe" | "@wpeinit" | "@wpeinit.exe"
            ),
            "介质有自定义 startnet.cmd，请改用干净的 ADK Media 目录"
        );
        Ok((digest(&init), digest(&existing)))
    }
    fn verify_pack(&self, files: &BTreeSet<String>) -> Result<Manifest> {
        ensure!(
            files.contains(SHELL) && files.contains(MARKER) && files.contains(TOOL),
            "{CHECK}"
        );
        let marker: Manifest = serde_json::from_slice(&self.get(MARKER, 8192)?)?;
        let mut expected = BTreeSet::from([TOOL.to_owned()]);
        if files.contains(CLI) {
            expected.insert(CLI.to_string());
        }
        ensure!(
            marker.format == VERSION
                && marker.files.keys().cloned().collect::<BTreeSet<_>>() == expected,
            "{CHECK}"
        );
        ensure!(
            files
                .iter()
                .filter(|x| x.starts_with("/strata/"))
                .all(|x| x == MARKER || expected.contains(x)),
            "盘序目录有额外内容，已保留"
        );
        ensure!(self.get(SHELL, 4096)? == INIT, "{CHECK}");
        for (name, sum) in &marker.files {
            self.m.check()?;
            ensure!(
                digest(&self.get(name, 128 << 20)?) == *sum,
                "{CHECK} · {name}"
            );
        }
        Ok(marker)
    }
}
fn validate_x64(b: &[u8]) -> Result<()> {
    ensure!(b.len() >= 66 && b.starts_with(b"MZ"), "{ABSENT}");
    let pe = u32::from_le_bytes(b[60..64].try_into()?) as usize;
    ensure!(b.get(pe..pe + 6) == Some(b"PE\0\0\x64\x86"), "{ABSENT}");
    Ok(())
}
fn header(f: &mut File) -> Result<()> {
    let hdr = read_at(f, 0, 208)?;
    ensure!(
        hdr.starts_with(b"MSWIM\0\0\0")
            && hdr[40..44] == [1, 0, 1, 0]
            && hdr[44..48] == [1, 0, 0, 0]
            && hdr[120..124] == [1, 0, 0, 0],
        "{ABSENT}"
    );
    Ok(())
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    #[default]
    Include,
    Remove,
}
impl Mode {
    pub fn title(self) -> &'static str {
        match self {
            Self::Include => "将盘序加入 PE",
            Self::Remove => "清理盘序启动文件",
        }
    }
}
fn prepare(dir: &Path, tools: &Tools) -> Result<Manifest> {
    let overlay = dir.join("overlay");
    let mut manifest = Manifest {
        format: VERSION.into(),
        files: BTreeMap::new(),
    };
    fs::create_dir(&overlay)?;
    fs::create_dir(overlay.join("Strata"))?;
    fs::create_dir_all(overlay.join("Windows/System32"))?;
    save(&overlay.join("Windows/System32/winpeshl.ini"), INIT)?;
    for (name, app) in [(TOOL, Some(&tools.gui)), (CLI, tools.cli.as_ref())] {
        let Some(app) = app else { continue };
        let bytes = read_limited(app, 128 << 20)?;
        validate_x64(&bytes)?;
        save(
            &overlay.join(if name == TOOL {
                "Strata/Strata.exe"
            } else {
                "Strata/strata-cli.exe"
            }),
            &bytes,
        )?;
        manifest.files.insert(name.into(), digest(&bytes));
    }
    save(
        &overlay.join("Strata/pe-files.json"),
        &serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(manifest)
}
pub fn rebuild(
    source: &Path,
    target: &Path,
    package: &Path,
    mode: Mode,
    tools: &Tools,
    m: &Meter,
) -> Result<String> {
    let out = check_dest(target)?;
    ensure!(
        out.extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("wim")),
        "另存时请使用 .wim 后缀"
    );
    let mut input = regular(source)?;
    let length = input.metadata()?.len();
    ensure!(
        (208..1u64 << 32).contains(&length),
        "只处理小于 4 GiB 的单文件 PE 启动映像"
    );
    header(&mut input)?;
    let temp = tempfile::Builder::new().prefix("StrataPE-").tempdir()?;
    let root = temp.path();
    extract_helper(root, package)?;
    let path = root.join("boot.wim");
    let original_hash = {
        let mut working = File::create_new(&path)?;
        let hash = pump(&mut input, 0, length, &mut working, m, "复制离线 PE 映像")?;
        working.sync_all()?;
        hash
    };
    let session = Session { m, root };
    m.begin("检查 PE 启动文件", 0, false);
    let items = session.files()?;
    let original = session.check_media(&items)?;
    let marker = match mode {
        Mode::Include => {
            ensure!(
                !items.contains(SHELL)
                    && !items.contains("/strata")
                    && !items.iter().any(|s| s.starts_with("/strata/")),
                "已有自定义启动配置或 Strata 目录，请使用干净的 ADK 启动映像"
            );
            let expected = prepare(root, tools)?;
            m.begin("在副本中添加盘序与 PE 启动菜单", 0, false);
            session.run(
                &[
                    "update",
                    "boot.wim",
                    "1",
                    "--check",
                    "--rebuild",
                    "--threads=2",
                    "--command=add --no-acls --no-replace overlay /",
                ],
                None,
                2 << 20,
            )?;
            Some(expected)
        }
        Mode::Remove => {
            session.verify_pack(&items)?;
            m.begin("清理副本中已核对的盘序文件", 0, false);
            session.run(
                &[
                    "update",
                    "boot.wim",
                    "1",
                    "--check",
                    "--rebuild",
                    "--threads=2",
                ],
                Some(b"delete /Windows/System32/winpeshl.ini\r\ndelete --recursive /Strata\r\n"),
                2 << 20,
            )?;
            None
        }
    };
    m.begin("复核 WIM 内容和启动环境", 0, false);
    session.run(&["verify", "boot.wim"], None, 2 << 20)?;
    let updated = session.files()?;
    ensure!(
        session.check_media(&updated)? == original,
        "原 PE 初始化文件有变化"
    );
    if let Some(expected) = marker {
        ensure!(
            session.verify_pack(&updated)? == expected,
            "盘序组件清单与计划不符"
        );
    } else {
        ensure!(
            !updated.contains(SHELL)
                && !updated.contains("/strata")
                && !updated.iter().any(|s| s.starts_with("/strata/")),
            "清理后的目录仍有启动文件"
        );
    }
    let mut rebuilt = regular(&path)?;
    header(&mut rebuilt)?;
    let len = rebuilt.metadata()?.len();
    ensure!(len < 1u64 << 32, "新的 WIM 将超过 FAT32 的单文件上限");
    ensure!(
        input.metadata()?.len() == length && hash_range(&mut input, 0, length, m)? == original_hash,
        "输入 WIM 已变化"
    );
    new_file(&out, |f| {
        let sha = pump(&mut rebuilt, 0, len, f, m, "另存 PE 映像")?;
        f.sync_all()?;
        header(f)?;
        ensure!(hash_range(f, 0, len, m)? == sha, "WIM 副本回读不同");
        Ok(sha)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "STRATA_WIMLIB_ZIP must point to the pinned Windows x64 distribution"]
    fn controlled_wim_roundtrip() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let package = std::path::PathBuf::from(
            std::env::var_os("STRATA_WIMLIB_ZIP").context("missing test package")?,
        );
        extract_helper(root, &package)?;
        let m = Meter::default();
        let ctx = Session { root, m: &m };
        let windows = root.join("fixture/Windows/System32");
        fs::create_dir_all(&windows)?;
        let mut b = vec![0; 512];
        b[..2].copy_from_slice(b"MZ");
        b[60] = 80;
        b[80..86].copy_from_slice(b"PE\0\0\x64\x86");
        for name in ["wpeinit.exe", "winpeshl.exe", "cmd.exe"] {
            save(&windows.join(name), &b)?
        }
        save(&windows.join("startnet.cmd"), b"wpeinit\r\n")?;
        save(&root.join("fixture/retained.txt"), b"test record")?;
        let gui = root.join("mock.exe");
        save(&gui, &b)?;
        let tools = Tools {
            gui: gui.clone(),
            cli: Some(gui),
        };
        ctx.run(
            &[
                "capture",
                "fixture",
                "base.wim",
                "WinPE Test",
                "--boot",
                "--compress=XPRESS",
                "--no-acls",
                "--threads=1",
            ],
            None,
            1 << 20,
        )?;
        let base = root.join("base.wim");
        let output = root.join("boot.wim");
        let clean = root.join("clean.wim");
        let before = fs::read(&base)?;
        let hash = rebuild(&base, &output, &package, Mode::Include, &tools, &m)?;
        assert_eq!(digest(&fs::read(&output)?), hash);
        let added = ctx.files()?;
        assert!(added.contains(CLI) && added.contains(TOOL) && added.contains(SHELL));
        assert_eq!(ctx.get("/retained.txt", 1024)?, b"test record");
        rebuild(&output, &clean, &package, Mode::Remove, &tools, &m)?;
        let never = root.join("unused.wim");
        assert!(rebuild(&output, &never, &package, Mode::Include, &tools, &m).is_err());
        assert!(rebuild(&base, &never, &package, Mode::Remove, &tools, &m).is_err());
        assert!(rebuild(&base, &base, &package, Mode::Include, &tools, &m).is_err());
        assert!(!never.exists());
        assert_eq!(fs::read(&base)?, before);
        ctx.run(
            &[
                "update",
                "boot.wim",
                "1",
                "--command=add --no-acls fixture/retained.txt /Strata/new.txt",
            ],
            None,
            1 << 20,
        )?;
        assert!(rebuild(&output, &never, &package, Mode::Remove, &tools, &m).is_err());
        ctx.run(
            &[
                "update",
                "boot.wim",
                "1",
                "--command=delete /Strata/new.txt",
            ],
            None,
            1 << 20,
        )?;
        ctx.run(
            &[
                "update",
                "boot.wim",
                "1",
                "--command=add --no-acls fixture/retained.txt /Windows/System32/winpeshl.ini",
            ],
            None,
            1 << 20,
        )?;
        assert!(rebuild(&output, &never, &package, Mode::Remove, &tools, &m).is_err());
        assert!(!never.exists());
        fs::copy(&clean, &output)?;
        let remaining = ctx.files()?;
        assert!(
            !remaining.contains(CLI)
                && !remaining.contains(SHELL)
                && !remaining.contains(MARKER)
                && !remaining.contains("/strata")
        );
        assert_eq!(ctx.get("/retained.txt", 1024)?, b"test record");
        assert_eq!(ctx.get(WPE, 2048)?, b);
        assert_eq!(ctx.get(NET, 2048)?, b"wpeinit\r\n");
        Ok(())
    }
    #[test]
    fn package_and_boot_index() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let a = root.join("plain.bin");
        save(&a, &[0; 1024])?;
        assert!(extract_helper(root, &a).is_err());
        let mut f = regular(&a)?;
        assert!(header(&mut f).is_err());
        assert!(validate_x64(&[0; 512]).is_err());
        assert!(!root.join("wimlib-imagex.exe").exists());
        Ok(())
    }
}
