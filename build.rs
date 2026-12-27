use std::{env, fs, path::PathBuf, process::Command};
fn color(x: f64, y: f64) -> [u8; 4] {
    let dx = (x - 0.5).abs();
    let dy = (y - 0.5).abs();
    if dx > 0.485 || dy > 0.485 || (dx - 0.275).max(0.).hypot((dy - 0.275).max(0.)) > 0.21 {
        return [0; 4];
    }
    for (cy, col) in [
        (0.322, [165, 249, 230, 255]),
        (0.485, [59, 210, 188, 255]),
        (0.649, [81, 137, 254, 255]),
    ] {
        if dx / 0.356 + (y - cy).abs() / 0.176 < 1. {
            return col;
        }
        if dx / 0.366 + (y - cy).abs() / 0.217 < 1. {
            return [21, 37, 67, 255];
        }
    }
    [21, 37, 67, 255]
}
fn bitmap(n: u32) -> Vec<u8> {
    let mut out = vec![];
    for y in 0..n {
        for x in 0..n {
            let mut acc = [0u32; 4];
            for a in 0..4 {
                for b in 0..4 {
                    let q = color(
                        (x as f64 + (a as f64 + 0.5) / 4.) / n as f64,
                        (y as f64 + (b as f64 + 0.5) / 4.) / n as f64,
                    );
                    for i in 0..4 {
                        acc[i] += q[i] as u32
                    }
                }
            }
            out.extend(acc.map(|v| (v / 16) as u8));
        }
    }
    out
}
fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out.join("mark.rgba"), bitmap(128)).unwrap();
    let mut ico = vec![0u8, 0, 1, 0, 5, 0];
    let mut data = vec![];
    for sz in [16u32, 24, 32, 48, 128] {
        let start = data.len();
        for d in [40, sz, sz * 2, 0x00200001, 0, 4 * sz * sz, 0, 0, 0, 0] {
            data.extend(d.to_le_bytes())
        }
        let buf = bitmap(sz);
        for row in buf.chunks(sz as usize * 4).rev() {
            for p in row.chunks(4) {
                data.extend([p[2], p[1], p[0], p[3]])
            }
        }
        data.resize(data.len() + (sz.div_ceil(32) * 4 * sz) as usize, 0);
        ico.extend([sz as u8, sz as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend(((data.len() - start) as u32).to_le_bytes());
        ico.extend(((86 + start) as u32).to_le_bytes());
    }
    ico.extend(data);
    fs::write(out.join("strata.ico"), ico).unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "windows" {
        return;
    }
    let manifest = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity name="Strata.DiskWorkbench" type="win32" version="0.4.0.0" processorArchitecture="*"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges>
      <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
    </requestedPrivileges></security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>"#;
    fs::write(out.join("strata.manifest"), manifest).unwrap();
    let rc = r#"1 ICON "strata.ico"
1 24 "strata.manifest"
1 VERSIONINFO
FILEVERSION 0,4,0,0
PRODUCTVERSION 0,4,0,0
FILEOS 0x40004
FILETYPE 1
BEGIN
 BLOCK "StringFileInfo"
 BEGIN
  BLOCK "040904b0"
  BEGIN
   VALUE "ProductName","Strata"
   VALUE "FileDescription","Strata Disk Workbench"
   VALUE "ProductVersion","0.4.0"
   VALUE "FileVersion","0.4.0"
  END
 END
 BLOCK "VarFileInfo"
 BEGIN
  VALUE "Translation",0x409,1200
 END
END
"#;
    fs::write(out.join("strata.rc"), rc).unwrap();
    let ok = if env::var("CARGO_CFG_TARGET_ENV").unwrap() == "gnu" {
        Command::new("windres")
            .args(["-i", "strata.rc", "-O", "coff", "-o", "strata.res"])
            .current_dir(&out)
            .status()
    } else {
        Command::new("rc.exe")
            .current_dir(&out)
            .args(["/nologo", "/fostrata.res", "strata.rc"])
            .status()
    };
    if ok.is_ok_and(|s| s.success()) {
        println!(
            "cargo:rustc-link-arg-bin=Strata={}",
            out.join("strata.res").display()
        );
        println!(
            "cargo:rustc-link-arg-bin=strata-cli={}",
            out.join("strata.res").display()
        );
    } else {
        println!("cargo:warning=Resource compiler unavailable, using the runtime window icon.")
    }
}
