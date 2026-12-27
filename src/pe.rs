//! Prepare removable-media files from a user-supplied Copype Media directory.
//! No Windows binaries are downloaded, installed, mounted, or added to the host BCD.
use crate::{flow::*, media::Stamp};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Default)]
struct Content {
    files: BTreeMap<String, Stamp>,
    dirs: Vec<String>,
    seen: BTreeSet<String>,
    bytes: u64,
}
fn collect(root: &Path, relative: &str, contents: &mut Content, m: &Meter) -> Result<()> {
    ensure!(relative.matches('/').count() < 32, "介质目录超过 32 层");
    for entry in fs::read_dir(root)? {
        m.check()?;
        let e = entry?;
        let path = e.path();
        let md = path.symlink_metadata()?;
        ensure!(
            md.file_attributes() & 0x400 == 0,
            "媒体目录包含链接或重解析点"
        );
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("媒体文件名无效"))?;
        ensure!(
            name == volumes::safe_filename(&name),
            "FAT32 不适用的文件名 {name}"
        );
        let to = format!("{relative}/{name}");
        ensure!(to.encode_utf16().count() <= 247, "媒体文件路径过长");
        ensure!(
            contents.seen.insert(to.to_lowercase()) && contents.seen.len() <= 30000,
            "媒体项目重名或超过 30000 个"
        );
        if md.is_dir() {
            contents.dirs.push(to.clone());
            collect(&path, &to, contents, m)?;
        } else {
            ensure!(
                md.is_file() && md.len() < 1u64 << 32,
                "FAT32 不支持 4 GiB 及以上的单个文件"
            );
            contents.bytes = contents
                .bytes
                .checked_add(md.len())
                .context("文件容量统计溢出")?;
            contents.files.insert(to, Stamp::capture(path)?);
        }
    }
    Ok(())
}
fn validate(c: &Content) -> Result<()> {
    ensure!(
        !c.seen.contains("/strata"),
        "介质目录已有 Strata 子目录，请先另选干净副本"
    );
    for (file, tag) in [
        ("/efi/boot/bootx64.efi", b"MZ" as &[u8]),
        ("/efi/microsoft/boot/bcd", b"regf"),
        ("/boot/boot.sdi", b"$SDI"),
        ("/sources/boot.wim", b"MSWIM\0\0\0"),
    ] {
        let (_, st) = c
            .files
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(file))
            .with_context(|| format!("缺少 WinPE 文件 {file}"))?;
        let mut f = st.open()?;
        ensure!(read_at(&mut f, 0, tag.len())? == tag, "文件头不符 {file}");
        if file.ends_with(".efi") {
            let pe = u32::from_le_bytes(read_at(&mut f, 60, 4)?.try_into().unwrap()) as u64;
            ensure!(
                read_at(&mut f, pe, 6)? == b"PE\0\0\x64\x86",
                "要求 x64 EFI 启动文件"
            );
        }
    }
    Ok(())
}
struct Sink(Sha256);
impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct HashRead(File, Sha256);
impl Read for HashRead {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(b)?;
        self.1.update(&b[..n]);
        Ok(n)
    }
}
pub struct Tools {
    pub gui: PathBuf,
    pub cli: Option<PathBuf>,
}
impl Tools {
    pub fn current() -> Result<Self> {
        let gui = std::env::current_exe()?;
        let cli = gui.with_file_name("strata-cli.exe");
        Ok(Self {
            gui,
            cli: cli.is_file().then_some(cli),
        })
    }
}
pub fn build(
    root: &Path,
    destination: &Path,
    capacity: u64,
    tools: &Tools,
    m: &Meter,
) -> Result<usize> {
    ensure!(
        (128u64 << 20..=2u64 << 40).contains(&capacity) && capacity.is_multiple_of(512),
        "介质容量须在 128 MiB 到 2 TiB 之间并按 512 B 对齐"
    );
    let root = if root.join("Media/sources/boot.wim").is_file() {
        root.join("Media")
    } else {
        root.to_owned()
    };
    let root = root.canonicalize()?;
    ensure!(
        root.is_dir() && root.parent().is_some(),
        "请选择由 Copype 生成的 Media 文件夹"
    );
    let out = check_dest(destination)?;
    ensure!(!out.starts_with(&root), "输出文件请放在媒体来源目录之外");
    let mut c = Content::default();
    m.begin("核对启动介质文件", 0, false);
    collect(&root, "", &mut c, m)?;
    validate(&c)?;
    c.dirs.push("/Strata".into());
    for (name, file) in [
        ("Strata.exe", Some(&tools.gui)),
        ("strata-cli.exe", tools.cli.as_ref()),
    ] {
        if let Some(path) = file {
            let f = Stamp::capture(path)?;
            let size = f.open()?.metadata()?.len();
            ensure!(size > 0 && size < 1u64 << 32, "工具文件大小不合法");
            c.bytes += size;
            c.files.insert(format!("/Strata/{name}"), f);
        }
    }
    let fs_size = (capacity - (1 << 20)).min(32u64 << 30);
    ensure!(
        c.bytes + (12 << 20) + c.bytes / 32 < fs_size,
        "FAT32 启动分区空间不足，请增大容量"
    );
    let count = c.files.len();
    new_file(&out, |file| {
        step_sparse(file)?;
        file.set_len(capacity)?;
        let mut d = layout::Disk::new(capacity, 512, layout::Scheme::Mbr)?;
        d.add(2048, fs_size / 512, "0C", "")?;
        d.set_active(1, true)?;
        d.save(file)?;
        m.begin("准备 UEFI 可移动介质的 FAT32 分区", 0, true);
        d.format(file, 1, "FAT32", "STRATAPE", |a, b| m.progress(a, b))?;
        d.save(file)?;
        for folder in &c.dirs {
            m.check()?;
            d.mkdir(file, 1, folder)?;
        }
        let mut expected = BTreeMap::new();
        let mut done = 0;
        m.begin("复制 WinPE 和盘序工具", c.bytes, true);
        for (path, input) in &c.files {
            m.check()?;
            let mut reader = HashRead(input.open()?, Sha256::new());
            let len = reader.0.metadata()?.len();
            d.write_file(file, 1, path, &mut reader, len, |n, _| {
                m.progress(done + n, c.bytes)
            })?;
            done += len;
            expected.insert(path.to_lowercase(), reader.1.finalize());
        }
        ensure!(done == c.bytes, "媒体源文件的长度有变化");
        file.sync_all()?;
        let cat = volumes::scan(
            file,
            1 << 20,
            fs_size,
            &volumes::ScanOptions {
                include_system: true,
                max_entries: 60000,
                ..Default::default()
            },
            &m.stop,
        )?;
        m.begin("通过独立 FAT 读取路径逐项校验", done, true);
        let mut checked = 0;
        for entry in &cat.entries {
            m.check()?;
            if let Some(sum) = expected.remove(&entry.path.to_lowercase()) {
                let mut sink = Sink(Sha256::new());
                checked +=
                    volumes::export_with_progress(file, entry, &mut sink, &m.stop, |n, _| {
                        m.progress(checked + n, done);
                    })?;
                ensure!(sink.0.finalize() == sum, "媒体文件回读不同 {}", entry.path);
            }
        }
        ensure!(
            checked == done && expected.is_empty(),
            "启动文件清单核验未通过"
        );
        Ok(count)
    })
}
fn step_sparse(f: &File) -> Result<()> {
    // Prefer sparse staging when supported, including for large blank USB tails.
    if let Err(err) = crate::deploy::sparse(f)
        && f.metadata()?.len() != 0
    {
        return Err(err);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_tree_roundtrip_without_booting() -> Result<()> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("Media");
        for dir in ["EFI/Boot", "EFI/Microsoft/Boot", "Boot", "Sources"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let mut header = vec![0; 512];
        header[0..2].copy_from_slice(b"MZ");
        header[60] = 80;
        header[80..86].copy_from_slice(b"PE\0\0\x64\x86");
        let efi = root.join("EFI/Boot/bootx64.efi");
        save(&efi, &header)?;
        save(&root.join("EFI/Microsoft/Boot/BCD"), b"regf test")?;
        save(&root.join("Boot/boot.sdi"), b"$SDI test")?;
        let path = base.path().join("test.img");
        let tools = Tools {
            gui: efi,
            cli: None,
        };
        let m = Meter::default();
        assert!(build(&root, &path, 160 << 20, &tools, &m).is_err());
        assert!(!path.exists());
        save(&root.join("Sources/boot.wim"), b"MSWIM\0\0\0test")?;
        assert_eq!(build(&root, &path, 160 << 20, &tools, &m)?, 5);
        let r = crate::media::Media::image(&path, None, None, &m)?;
        assert_eq!(r.areas[0].fs, "FAT32");
        assert!(r.areas[0].active);
        Ok(())
    }
}
