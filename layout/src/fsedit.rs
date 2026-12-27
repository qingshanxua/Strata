//! File operations are restricted to a validated partition in a caller-supplied copy.
//! The source is streamed and existing files are never opened as overwrite targets.
use crate::{
    Disk,
    format::{NtDisk, ext_label, fail},
    probe_volume,
    util::*,
};
use ferrosys::ext;
use fs_core::{BlockDevice, BlockRead};
use std::collections::HashSet;
use std::io::{Read, Result, Seek, SeekFrom, Write};
use std::sync::Mutex;

pub(crate) struct ExDisk<'a, R> {
    inner: Mutex<&'a mut R>,
    offset: u64,
    len: u64,
}
impl<'a, R> ExDisk<'a, R> {
    pub(crate) fn new(inner: &'a mut R, offset: u64, len: u64) -> Self {
        Self {
            inner: Mutex::new(inner),
            offset,
            len,
        }
    }
    fn access(&self, off: u64, n: usize) -> fs_core::Result<std::sync::MutexGuard<'_, &'a mut R>> {
        if off > self.len || n as u64 > self.len - off {
            return Err(fs_core::Error::OutOfBounds {
                offset: off,
                len: n as u64,
                size: self.len,
            });
        }
        self.inner
            .lock()
            .map_err(|_| fs_core::Error::Custom("独占卷访问中断".into()))
    }
}
impl<R: Read + Seek + Send> BlockRead for ExDisk<'_, R> {
    fn read_at(&self, pos: u64, out: &mut [u8]) -> fs_core::Result<()> {
        let mut io = self.access(pos, out.len())?;
        io.seek(SeekFrom::Start(self.offset + pos))?;
        io.read_exact(out)?;
        Ok(())
    }
    fn size_bytes(&self) -> u64 {
        self.len
    }
}
impl<R: Read + Write + Seek + Send> BlockDevice for ExDisk<'_, R> {
    fn write_at(&self, pos: u64, data: &[u8]) -> fs_core::Result<()> {
        let mut io = self.access(pos, data.len())?;
        io.seek(SeekFrom::Start(self.offset + pos))?;
        io.write_all(data)?;
        Ok(())
    }
    fn is_writable(&self) -> bool {
        true
    }
    fn flush(&self) -> fs_core::Result<()> {
        self.access(0, 0)?.flush()?;
        Ok(())
    }
}

enum Op<'a> {
    Write(&'a mut dyn Read, u64, &'a mut dyn FnMut(u64, u64) -> bool),
    Mkdir,
    Rename(String),
    Delete,
}

pub(crate) fn normalize(path: &str) -> Result<String> {
    let norm = path.replace('\\', "/");
    let trimmed = norm.trim_start_matches('/');
    ensure(
        !trimmed.is_empty() && trimmed.len() <= 32767,
        "请指定镜像内的相对路径",
    )?;
    for (depth, name) in trimmed.split('/').enumerate() {
        ensure(
            depth < 128
                && !matches!(name, "" | "." | "..")
                && !name.ends_with([' ', '.'])
                && name.encode_utf16().count() <= 255,
            "文件名为空、过长或含有相对跳转",
        )?;
        ensure(
            !name
                .chars()
                .any(|c| c.is_control() || "<>:\"|?*".contains(c)),
            "文件名含保留字符",
        )?;
    }
    Ok(format!("/{trimmed}"))
}
fn parent(path: &str) -> (&str, &str) {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    (if dir.is_empty() { "/" } else { dir }, name)
}
fn transfer(
    src: &mut dyn Read,
    len: u64,
    cb: &mut dyn FnMut(u64, u64) -> bool,
    mut write: impl FnMut(u64, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut done = 0;
    let mut buf = vec![0; len.min(1024 * 1024) as usize];
    while done < len {
        if !cb(done, len) {
            return Err(std::io::Error::other("已取消导入"));
        }
        let n = (len - done).min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..n])?;
        write(done, &buf[..n])?;
        done += n as u64
    }
    if !cb(len, len) {
        return Err(std::io::Error::other("已取消导入"));
    }
    Ok(())
}

impl Disk {
    pub fn write_file(
        &self,
        rw: &mut (impl Read + Write + Seek + Send),
        number: u32,
        path: &str,
        src: &mut impl Read,
        len: u64,
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        progress(&mut cb, 0, len)?;
        self.edit(rw, number, path, Op::Write(src, len, &mut cb))
    }
    pub fn mkdir(
        &self,
        rw: &mut (impl Read + Write + Seek + Send),
        number: u32,
        path: &str,
    ) -> Result<()> {
        self.edit(rw, number, path, Op::Mkdir)
    }
    pub fn rename(
        &self,
        rw: &mut (impl Read + Write + Seek + Send),
        number: u32,
        from: &str,
        to: &str,
    ) -> Result<()> {
        let from = normalize(from)?;
        let to = normalize(to)?;
        ensure(
            !to.to_lowercase().starts_with(&(from.to_lowercase() + "/")),
            "目录不可移入其子目录",
        )?;
        self.edit(rw, number, &from, Op::Rename(to))
    }
    pub fn delete(
        &self,
        rw: &mut (impl Read + Write + Seek + Send),
        number: u32,
        path: &str,
    ) -> Result<()> {
        self.edit(rw, number, path, Op::Delete)
    }

    fn edit<R: Read + Write + Seek + Send>(
        &self,
        rw: &mut R,
        number: u32,
        path: &str,
        op: Op<'_>,
    ) -> Result<()> {
        let path = normalize(path)?;
        let (p, offset, len) = self.writable(number)?;
        if let Op::Write(_, bytes, _) = &op {
            ensure(*bytes <= len, "源文件大于分区容量")?
        }
        let sig = probe_volume(rw, offset + len, self.sector_size, p.start)?
            .ok_or_else(|| bad("未识别的文件系统"))?;
        ensure(
            sig.fs == p.fs && sig.fs_bytes.is_some_and(|n| n <= len),
            "分区与文件系统信息不一致，请重新读取镜像",
        )?;
        match p.fs.as_str() {
            "FAT12" | "FAT16" | "FAT32" => {
                let new_directory = matches!(op, Op::Mkdir);
                let region = Region::new(&mut *rw, offset, len);
                let fs = fatfs::FileSystem::new(region, fatfs::FsOptions::new())?;
                {
                    let root = fs.root_dir();
                    let missing = |name: &str| -> Result<()> {
                        if root.open_dir(name).is_ok() {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "目录已存在",
                            ));
                        }
                        match root.open_file(name) {
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                            Err(e) => Err(e),
                            Ok(_) => Err(std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "文件已存在",
                            )),
                        }
                    };
                    match op {
                        Op::Write(src, bytes, cb) => {
                            ensure(
                                bytes <= u64::from(u32::MAX),
                                "FAT 单文件最大为 4 GiB 减 1 字节",
                            )?;
                            missing(&path)?;
                            let mut dst = root.create_file(&path)?;
                            transfer(src, bytes, cb, |_, data| dst.write_all(data))?;
                            dst.flush()?
                        }
                        Op::Mkdir => {
                            missing(&path)?;
                            root.create_dir(&path)?;
                        }
                        Op::Rename(to) => {
                            if parent(&path).0 != parent(&to).0 && root.open_dir(&path).is_ok() {
                                return Err(bad("FAT 目录仅支持同一父目录内改名"));
                            }
                            missing(&to)?;
                            root.rename(&path, &root, &to)?
                        }
                        Op::Delete => root.remove(&path)?,
                    }
                }
                fs.unmount()?;
                if new_directory {
                    normalize_fat_directory(&mut Region::new(rw, offset, len), &path)?;
                }
            }
            "NTFS" => {
                use fs_ntfs::write as w;
                let mut dev = NtDisk {
                    region: Region::new(rw, offset, len),
                    bytes: len,
                };
                crate::ntfs::check_edit(&mut dev, self.sector_size)?;
                let (dir, name) = parent(&path);
                match op {
                    Op::Write(src, bytes, cb) => {
                        w::create_file_io(&mut dev, dir, name).map_err(fail)?;
                        transfer(src, bytes, cb, |off, data| {
                            let n = w::write_at_io(&mut dev, &path, off, data).map_err(fail)?;
                            ensure(n == data.len() as u64, "文件写入长度不完整")
                        })?
                    }
                    Op::Mkdir => {
                        w::mkdir_io(&mut dev, dir, name).map_err(fail)?;
                    }
                    Op::Rename(to) => {
                        let (target, new_name) = parent(&to);
                        if target == dir {
                            w::rename_io(&mut dev, &path, new_name)
                        } else {
                            w::move_to_io(&mut dev, &path, target, new_name)
                        }
                        .map_err(fail)?
                    }
                    Op::Delete => w::remove_io(&mut dev, &path).map_err(fail)?,
                }
            }
            "exFAT" => {
                let dev = ExDisk {
                    inner: Mutex::new(&mut *rw),
                    offset,
                    len,
                };
                let mut v = fs_exfat::write::WriteVolume::mount(dev).map_err(fail)?;
                match op {
                    Op::Write(src, bytes, cb) => {
                        v.create(&path).map_err(fail)?;
                        transfer(src, bytes, cb, |off, data| {
                            v.pwrite(&path, off, data).map_err(fail)
                        })?
                    }
                    Op::Mkdir => v.mkdir(&path).map_err(fail)?,
                    Op::Rename(to) => v.rename(&path, &to).map_err(fail)?,
                    Op::Delete => if v.reader().lookup(&path).map_err(fail)?.is_directory() {
                        v.rmdir(&path)
                    } else {
                        v.unlink(&path)
                    }
                    .map_err(fail)?,
                }
                v.unmount().map_err(fail)?
            }
            "ext2" | "ext3" | "ext4" => {
                let mut region = Region::new(&mut *rw, offset, len);
                let mut vol = crate::extwrite::ExtVol::open(&mut region, len)?;
                match op {
                    Op::Write(src, bytes, cb) => vol.write_file(&path, src, bytes, cb)?,
                    Op::Mkdir => vol.mkdir(&path)?,
                    Op::Rename(to) => vol.rename(&path, &to)?,
                    Op::Delete => vol.delete(&path)?,
                }
            }
            _ => return Err(bad("仅支持 FAT12/16/32、exFAT、NTFS、ext2/3/4 的文件写入")),
        }
        rw.flush()
    }

    pub fn set_label(
        &mut self,
        rw: &mut (impl Read + Write + Seek + Send),
        number: u32,
        label: &str,
    ) -> Result<()> {
        let (p, offset, len) = self.writable(number)?;
        ensure(!label.chars().any(char::is_control), "卷标含控制字符")?;
        match p.fs.as_str() {
            "FAT12" | "FAT16" | "FAT32" => {
                fat_label(&mut Region::new(rw, offset, len), self.sector_size, label)?
            }
            "exFAT" => {
                let dev = ExDisk {
                    inner: Mutex::new(&mut *rw),
                    offset,
                    len,
                };
                let mut v = fs_exfat::write::WriteVolume::mount(dev).map_err(fail)?;
                v.set_label(label).map_err(fail)?;
                v.unmount().map_err(fail)?
            }
            "NTFS" => {
                ensure(
                    label.encode_utf16().count() <= 32,
                    "NTFS 卷标最多为 32 个 UTF-16 单元",
                )?;
                let mut dev = NtDisk {
                    region: Region::new(rw, offset, len),
                    bytes: len,
                };
                crate::ntfs::check_edit(&mut dev, self.sector_size)?;
                fs_ntfs::write::set_volume_label_io(&mut dev, label).map_err(fail)?
            }
            "ext2" | "ext3" | "ext4" => {
                let mut change = ext::IdentityChange::new();
                change.volume_name = Some(ext_label(label)?);
                ext::rewrite_identity(&mut Region::new(rw, offset, len), &change).map_err(fail)?;
            }
            _ => return Err(bad("支持修改 FAT、exFAT、NTFS 和 ext 卷标")),
        }
        rw.flush()?;
        let updated = probe_volume(rw, offset + len, self.sector_size, p.start)?
            .ok_or_else(|| bad("修改卷标后未识别到文件系统"))?;
        ensure(
            updated.label == label
                || (p.fs.starts_with("FAT") && updated.label.eq_ignore_ascii_case(label)),
            "修改后的卷标校验失败",
        )?;
        self.partition_mut(number)?.label = updated.label;
        Ok(())
    }
}

fn fat_label(rw: &mut (impl Read + Write + Seek), ss: u32, label: &str) -> Result<()> {
    use ferrosys::fat::VolumeLabel;
    let value = if label.is_empty() {
        VolumeLabel::NO_NAME
    } else {
        VolumeLabel::new(label).map_err(fail)?
    };
    let mut boot = get(rw, 0, ss as usize)?;
    let (fs, _, cluster_size) = crate::probe::fat(&boot).ok_or_else(|| bad("FAT 引导参数无效"))?;
    ensure(u32::from(u16le(&boot, 11)) == ss, "卷扇区尺寸与磁盘不符")?;
    let fat32 = fs == "FAT32";
    let s = u64::from(ss);
    let fat = u64::from(u16le(&boot, 14)) * s;
    let size = if fat32 {
        u64::from(u32le(&boot, 36))
    } else {
        u64::from(u16le(&boot, 22))
    } * s;
    let area = fat + size * u64::from(boot[16]);
    let mut cluster = if fat32 {
        u64::from(u32le(&boot, 44))
    } else {
        2
    };
    let len = if fat32 {
        cluster_size as usize
    } else {
        u16le(&boot, 17) as usize * 32
    };
    let mut seen = HashSet::new();
    let mut existing = None;
    let mut free = None;
    'root: loop {
        ensure(
            seen.len() < 4096 && seen.insert(cluster),
            "FAT 根目录簇链异常",
        )?;
        let start = area + (cluster - 2) * u64::from(cluster_size);
        let dir = get(rw, start, len)?;
        for (i, e) in dir.as_chunks::<32>().0.iter().enumerate() {
            let pos = start + i as u64 * 32;
            if matches!(e[0], 0 | 0xe5) {
                free.get_or_insert(pos);
                if e[0] == 0 {
                    break 'root;
                }
            } else if e[11] & 0x3f == 8 {
                existing = Some(pos);
                break 'root;
            }
        }
        if !fat32 {
            break;
        }
        ensure(cluster * 4 + 4 <= size, "FAT 根目录簇编号越界")?;
        cluster = u64::from(u32le(&get(rw, fat + cluster * 4, 4)?, 0) & 0x0fffffff);
        if cluster >= 0x0ffffff8 {
            break;
        }
        ensure((2..0x0ffffff0).contains(&cluster), "FAT 根目录链已损坏")?;
    }
    if label.is_empty() {
        if let Some(pos) = existing {
            put(rw, pos, &[0xe5])?
        }
    } else {
        let pos = existing.or(free).ok_or_else(|| bad("FAT 根目录已满"))?;
        let mut e = [0; 32];
        e[..11].copy_from_slice(value.as_bytes());
        e[11] = 8;
        put(rw, pos, &e)?
    }
    let off = if fat32 { 71 } else { 43 };
    if boot[off - 5] == 0x29 {
        boot[off..off + 11].copy_from_slice(value.as_bytes());
        if fat32 {
            let copy = u16le(&boot, 50);
            if !matches!(copy, 0 | 0xffff) {
                ensure(copy < u16le(&boot, 14), "FAT32 引导备份位置越界")?;
                put(rw, u64::from(copy) * s, &boot)?
            }
        }
        put(rw, 0, &boot)?
    }
    Ok(())
}

/// FAT drivers expect . and .. as the first two physical slots, with parent
/// cluster 0 for a root child (also on FAT32). The fatfs 0.3 writer prepends
/// long entries even for these special names. Locate the newly created directory
/// with an independent reader and normalize its empty initial entries only.
fn normalize_fat_directory(rw: &mut (impl Read + Write + Seek), path: &str) -> Result<()> {
    use ferrosys::fat::{Reader, Storage};
    let b = get(rw, 0, 512)?;
    let (fs, _, cluster_size) = crate::probe::fat(&b).ok_or_else(|| bad("FAT 引导参数无效"))?;
    let ss = u64::from(u16le(&b, 11));
    let fat_size = if fs == "FAT32" {
        u64::from(u32le(&b, 36))
    } else {
        u64::from(u16le(&b, 22))
    };
    let first = (u64::from(u16le(&b, 14)) + u64::from(b[16]) * fat_size) * ss
        + align(u64::from(u16le(&b, 17)) * 32, ss);
    let (cluster, parent_cluster) = {
        let mut reader = Reader::open(&mut *rw).map_err(fail)?;
        let mut directory = |s: &str| -> Result<u32> {
            let n = reader.lookup(s.as_bytes()).map_err(fail)?;
            if n.is_dir()
                && let Storage::Chain(c) = n.storage
                && c >= 2
            {
                return Ok(c);
            }
            Err(bad("目录没有有效的起始簇"))
        };
        let par = parent(path).0;
        (
            directory(path)?,
            if par == "/" { 0 } else { directory(par)? },
        )
    };
    let at = first + (u64::from(cluster) - 2) * u64::from(cluster_size);
    let old = get(rw, at, 160)?;
    let (dot, dotdot, after) = if old[11] == 15 && old[75] == 15 {
        (32, 96, 128)
    } else {
        (0, 32, 64)
    };
    ensure(
        &old[dot..dot + 11] == b".          "
            && old[dot + 11] == 16
            && &old[dotdot..dotdot + 11] == b"..         "
            && old[dotdot + 11] == 16
            && old[after] == 0,
        "新建 FAT 目录的入口结构不完整",
    )?;
    let mut fresh = [0u8; 128];
    fresh[..32].copy_from_slice(&old[dot..dot + 32]);
    fresh[32..64].copy_from_slice(&old[dotdot..dotdot + 32]);
    w16(&mut fresh, 20, (cluster >> 16) as u16);
    w16(&mut fresh, 26, cluster as u16);
    w16(&mut fresh, 52, (parent_cluster >> 16) as u16);
    w16(&mut fresh, 58, parent_cluster as u16);
    put(rw, at, &fresh)
}
