use crate::{parallels, qcow, util::*, vdi, vhd, vhdx, vmdk, Disk, Format};
use std::{
    fs::File,
    io::{self, Read, Seek},
};

trait Input: Read + Seek {}
impl<T: Read + Seek + ?Sized> Input for T {}

/// This operation never opens or overwrites an existing destination. The caller
/// supplies a freshly created file and owns cleanup on cancellation/failure.
pub fn create(
    out: &mut File,
    len: u64,
    format: Format,
    progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    create_named(out, len, format, "disk.vmdk", progress)
}
/// Use the final basename in a self-contained VMDK descriptor.
pub fn create_named(
    out: &mut File,
    len: u64,
    format: Format,
    name: &str,
    progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    create_with_sector(out, len, format, name, 512, progress)
}
/// Use 4096 for a native 4Kn VHDX. Raw bytes do not store a sector-size tag.
pub fn create_with_sector(
    out: &mut File,
    len: u64,
    format: Format,
    name: &str,
    sector: u32,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    Job {
        src: None,
        source_len: 0,
        out,
        len,
        name,
        sector,
        progress: &mut progress,
    }
    .run(format)
}
/// Convert exactly the first len guest bytes, from logical offset zero.
pub fn convert(
    src: &mut (impl Read + Seek + ?Sized),
    len: u64,
    out: &mut File,
    format: Format,
    progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    convert_named(src, len, out, format, "disk.vmdk", progress)
}
pub fn convert_named(
    src: &mut (impl Read + Seek + ?Sized),
    len: u64,
    out: &mut File,
    format: Format,
    name: &str,
    progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    convert_with_sector(src, len, out, format, name, 512, progress)
}
/// Preserve 4Kn input geometry rather than silently changing LBA units.
pub fn convert_with_sector(
    mut src: &mut (impl Read + Seek + ?Sized),
    len: u64,
    out: &mut File,
    format: Format,
    name: &str,
    sector: u32,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    Job {
        src: Some(&mut src),
        source_len: len,
        out,
        len,
        name,
        sector,
        progress: &mut progress,
    }
    .run(format)
}

/// Compact (same capacity) or expand (zero tail) into an independent new file.
/// Only the source prefix is read. No partitions, boot sectors, GPT backup
/// headers or filesystems are moved. A sparse output skips all-zero blocks,
/// but contains the exact old bytes, including unallocated guest space.
pub fn resize(
    src: &mut Disk,
    out: &mut File,
    format: Format,
    name: &str,
    target_len: u64,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    let source_len = src.len();
    let sector = src.sector_size();
    if source_len == 0 || target_len < source_len {
        return Err(arg("源盘为空或目标容量小于源盘。重建仅支持原容量或扩容"));
    }
    Job {
        src: Some(src),
        source_len,
        out,
        len: target_len,
        name,
        sector,
        progress: &mut progress,
    }
    .run(format)
}

/// Create a standalone QCOW2 file with raw DEFLATE clusters, using plain
/// clusters when compression would take more space. Never modifies the source.
pub fn compress_qcow2(
    src: &mut Disk,
    out: &mut File,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    let len = src.len();
    let sector = src.sector_size();
    Job {
        src: Some(src),
        source_len: len,
        out,
        len,
        name: "disk.qcow2",
        sector,
        progress: &mut progress,
    }
    .run_selected(Format::Qcow2, true)
}

pub(crate) struct Job<'a> {
    src: Option<&'a mut dyn Input>,
    source_len: u64,
    pub out: &'a mut File,
    pub len: u64,
    pub name: &'a str,
    pub sector: u32,
    progress: &'a mut dyn FnMut(u64, u64) -> bool,
}
impl Job<'_> {
    fn run(&mut self, fmt: Format) -> io::Result<()> {
        self.run_selected(fmt, false)
    }
    fn run_selected(&mut self, fmt: Format, compress: bool) -> io::Result<()> {
        let dest = self.out.metadata()?;
        if !dest.is_file() || dest.len() != 0 {
            return Err(arg("目标必须是新建的空文件，已保留原文件"));
        }
        if !matches!(self.sector, 512 | 4096) {
            return Err(arg("逻辑扇区需为 512 或 4096 字节"));
        }
        if self.sector == 4096 && !matches!(fmt, Format::Raw | Format::Vhdx) {
            return Err(arg("4Kn 源盘请选择 VHDX 或 RAW，以保留原始逻辑扇区地址"));
        }
        if self.len == 0
            || self.len > i64::MAX as u64
            || (fmt != Format::Raw && self.len % u64::from(self.sector) != 0)
        {
            return Err(arg("容量需为正数，虚拟磁盘需按逻辑扇区大小对齐"));
        }
        self.report(0)?;
        if let Some(src) = self.src.as_mut() {
            src.rewind()?
        }
        match fmt {
            Format::Raw => self.flat(),
            Format::VhdFixed => vhd::write(self, true),
            Format::VhdDynamic => vhd::write(self, false),
            Format::Vhdx => vhdx::write(self),
            Format::Vdi => vdi::write(self),
            Format::Vmdk => vmdk::write(self),
            Format::Qcow2 if compress => qcow::write_compressed(self),
            Format::Qcow2 => qcow::write(self),
            Format::Parallels => parallels::write(self),
            Format::Raid | Format::Lvm | Format::Ldm => {
                Err(arg("逻辑卷或阵列需要选择具体的导出格式"))
            }
        }?;
        self.out.sync_all()?;
        self.report(self.len)
    }
    pub fn report(&mut self, n: u64) -> io::Result<()> {
        if (self.progress)(n, self.len) {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::Interrupted, "任务已取消"))
        }
    }
    pub fn flat(&mut self) -> io::Result<()> {
        self.out.set_len(self.len)?;
        let len = self.len;
        self.blocks(MIB, |f, i, buf| {
            let at = i * MIB;
            put_file(f, at, &buf[..MIB.min(len - at) as usize])
        })
    }
    /// Visit nonzero blocks; the final short block is zero-extended.
    pub fn blocks(
        &mut self,
        block: u64,
        mut emit: impl FnMut(&mut File, u64, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.src.is_none() {
            return Ok(());
        }
        ensure(block > 0 && block <= 16 * MIB, "分块大小无效")?;
        let mut buf = vec![0; block as usize];
        let mut done = 0;
        while done < self.source_len {
            let n = block.min(self.source_len - done) as usize;
            self.src.as_mut().unwrap().read_exact(&mut buf[..n])?;
            if !zeros(&buf[..n]) {
                buf[n..].fill(0);
                emit(self.out, done / block, &buf)?;
            }
            done += n as u64;
            if done < self.len {
                self.report(done)?
            }
        }
        Ok(())
    }
}
