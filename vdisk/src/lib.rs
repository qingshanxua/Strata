//! Offline image I/O. Container paths embedded in an image are never opened.
//! Readers address *guest* bytes. Writers take an empty, caller-created file.
//! Progress callbacks receive (bytes_done, total_bytes). Return false to cancel.
#![forbid(unsafe_code)]

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

mod array;
mod inspect;
mod ldm;
mod lvm;
mod mapped;
mod md;
mod parallels;
mod qcow;
mod util;
mod vdi;
mod vhd;
mod vhdx;
mod vmdk;
mod writer;
pub use array::{auto_detect_raid, guess_raid, verify_raid, RaidAutoGuess, RaidCheck, RaidGuess};
pub use array::{raid, raid_delayed, rebuild_member, rebuild_member_delayed, RaidLevel};
pub use inspect::{
    flatten_chain, inspect_file, resolve_chain, ChainNode, ContainerInfo, FlattenReport,
    ResolvedChain, SnapshotInfo,
};
pub use ldm::{
    ldm_linear_volumes, ldm_simple_ranges, ldm_volumes, open_ldm, LdmLinear, LdmRange, LdmVolume,
};
pub use lvm::{lvm_volumes, open_lvm, LvmVolume};
use mapped::Source;
pub use md::{detect_md, open_md, MdConfig};
use util::*;
pub use vmdk::{vmdk_parts, VmdkPart};
pub use writer::compress_qcow2;
pub use writer::{
    convert, convert_named, convert_with_sector, create, create_named, create_with_sector, resize,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Raw,
    VhdFixed,
    VhdDynamic,
    Vhdx,
    Vdi,
    Vmdk,
    Qcow2,
    Parallels,
    Raid,
    Lvm,
    Ldm,
}
impl Format {
    pub const OUTPUTS: [Self; 8] = [
        Self::Raw,
        Self::VhdFixed,
        Self::VhdDynamic,
        Self::Vhdx,
        Self::Vdi,
        Self::Vmdk,
        Self::Qcow2,
        Self::Parallels,
    ];
    pub fn extension(self) -> &'static str {
        match self {
            Self::Raw | Self::Raid | Self::Lvm | Self::Ldm => "img",
            Self::VhdFixed | Self::VhdDynamic => "vhd",
            Self::Vhdx => "vhdx",
            Self::Vdi => "vdi",
            Self::Vmdk => "vmdk",
            Self::Qcow2 => "qcow2",
            Self::Parallels => "hdd",
        }
    }
}
impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Raw => "RAW",
            Self::VhdFixed => "VHD 固定",
            Self::VhdDynamic => "VHD 动态",
            Self::Vhdx => "VHDX",
            Self::Vdi => "VirtualBox VDI",
            Self::Vmdk => "VMware VMDK",
            Self::Qcow2 => "QCOW2",
            Self::Parallels => "Parallels HDD",
            Self::Raid => "虚拟 RAID",
            Self::Lvm => "LVM2",
            Self::Ldm => "Windows 动态卷",
        })
    }
}

type Reader = dyn FnMut(u64, &mut [u8]) -> io::Result<()> + Send;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Identity {
    Vhd([u8; 16]),
    Vhdx([u8; 16]),
    Vdi([u8; 16], [u8; 16]),
    Vmdk(u32),
}

/// A byte-seekable, read-only logical image. No path resolution on access.
pub struct Disk {
    read_at: Box<Reader>,
    size: u64,
    pos: u64,
    sector: u32,
    kind: Format,
    about: String,
    identity: Option<Identity>,
    depth: u8,
}
impl fmt::Debug for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Disk")
            .field("format", &self.kind)
            .field("size", &self.size)
            .field("sector_size", &self.sector)
            .field("position", &self.pos)
            .field("description", &self.about)
            .finish()
    }
}
impl Disk {
    fn new(
        kind: Format,
        size: u64,
        sector: u32,
        about: impl Into<String>,
        handler: impl FnMut(u64, &mut [u8]) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        ensure(size <= i64::MAX as u64, "逻辑磁盘超过寻址上限")?;
        ensure(
            matches!(sector, 512 | 4096),
            "仅支持 512 或 4096 字节逻辑扇区",
        )?;
        Ok(Self {
            read_at: Box::new(handler),
            size,
            pos: 0,
            sector,
            kind,
            about: about.into(),
            identity: None,
            depth: 0,
        })
    }
    pub fn len(&self) -> u64 {
        self.size
    }
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }
    pub fn sector_size(&self) -> u32 {
        self.sector
    }
    pub fn format(&self) -> Format {
        self.kind
    }
    pub fn description(&self) -> String {
        self.about.clone()
    }

    /// Open just this local file. Reject device namespaces and UNC path prefixes.
    /// Files with known virtual-disk extensions must have valid format headers.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        #[cfg(windows)]
        {
            use std::path::{Component, Prefix};
            if let Some(Component::Prefix(pre)) = path.components().next() {
                if !matches!(pre.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                    return Err(arg("请选择本地镜像文件，设备和网络路径不可用"));
                }
            }
        }
        let disk = Self::from_file(File::open(path)?)?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if disk.kind == Format::Raw
            && matches!(
                ext.as_str(),
                "vhd"
                    | "avhd"
                    | "vhdx"
                    | "avhdx"
                    | "vdi"
                    | "vmdk"
                    | "qcow"
                    | "qcow2"
                    | "hdd"
                    | "hds"
            )
        {
            return Err(bad(
                "未找到有效的虚拟磁盘头。确认是裸镜像后再强制按 RAW 打开",
            ));
        }
        Ok(disk)
    }
    /// Identify a container by its magic, not a suggested filename.
    pub fn from_file(file: File) -> io::Result<Self> {
        Self::probe(file, None)
    }
    /// Explicitly bind one already-open parent. No path from the child header
    /// is followed. QCOW2 has no stable parent UUID; the caller chooses its base.
    pub fn with_parent(child: File, parent: Disk) -> io::Result<Self> {
        ensure(parent.depth < 32, "差分链超过 32 层")?;
        Self::probe(child, Some(parent))
    }
    fn probe(file: File, parent: Option<Disk>) -> io::Result<Self> {
        let mut src = Source::new(file)?;
        let front = src.get(0, src.len.min(512))?;
        let end = if src.len >= 512 {
            src.get(src.len - 512, 512)?
        } else {
            Vec::new()
        };
        // A fixed VHD may contain *any* first sector, even another file header.
        if end.starts_with(b"conectix") && vhd::valid_footer(&end) {
            return vhd::open(src, &end, parent);
        }
        if front.starts_with(b"vhdxfile") {
            return vhdx::open(src, parent);
        }
        if front.starts_with(b"QFI\xfb") {
            return qcow::open(src, parent);
        }
        if front.starts_with(b"KDMV") {
            return vmdk::open(src, parent);
        }
        if front.starts_with(b"# Disk DescriptorFile") || front.starts_with(b"COWD") {
            return Err(unsupported(
                "分片描述符或旧版 VMDK 需要单独选择数据片，未读取外部路径",
            ));
        }
        if front.starts_with(b"WithouFreSpacExt") || front.starts_with(b"WithoutFreeSpace") {
            ensure(parent.is_none(), "此 Parallels 布局没有父盘")?;
            return parallels::open(src);
        }
        if front.len() >= 68 && le32(&front, 64) == 0xbeda107f {
            return vdi::open(src, parent);
        }
        if front.starts_with(b"conectix") && vhd::valid_footer(&front) && be32(&front, 60) != 2 {
            // A dynamic disk duplicates the footer at offset zero.
            return vhd::open(src, &front, parent);
        }
        if end.starts_with(b"conectix") || front.starts_with(b"conectix") {
            return Err(bad("VHD 页脚损坏或文件截断"));
        }
        ensure(parent.is_none(), "未识别有效的差分镜像")?;
        Self::from_raw(src, 512)
    }
    /// Explicit raw mode ignores container signatures. Regular files only.
    pub fn raw(file: File) -> io::Result<Self> {
        Self::raw_sector(file, 512)
    }
    pub fn raw_sector(file: File, sector: u32) -> io::Result<Self> {
        Self::from_raw(Source::new(file)?, sector)
    }
    fn from_raw(mut src: Source, sector: u32) -> io::Result<Self> {
        Self::new(
            Format::Raw,
            src.len,
            sector,
            "原始扇区镜像",
            move |at, buf| src.read(at, buf),
        )
    }
    /// Limit access to one partition or component data area.
    pub fn slice(mut self, offset: u64, len: u64) -> io::Result<Self> {
        range(offset, len, self.size)?;
        Self::new(
            self.kind,
            len,
            self.sector,
            format!("{} · 起点 {} B", self.about, offset),
            move |at, buf| self.exact(offset + at, buf),
        )
    }
    pub(crate) fn exact(&mut self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        range(at, buf.len() as u64, self.size)?;
        (self.read_at)(at, buf)
    }
}
impl Read for Disk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (buf.len() as u64).min(self.size.saturating_sub(self.pos)) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.exact(self.pos, &mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Disk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let np = match pos {
            SeekFrom::Start(x) => Some(x),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| arg("定位超出地址范围"))?;
        self.pos = np;
        Ok(np)
    }
    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.pos)
    }
}
