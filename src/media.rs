use crate::{
    device::{self, Area, Physical},
    flow::*,
    scan::Span,
    vault,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};
use vdisk::{Disk, Format, RaidLevel};

#[derive(Clone, Debug)]
pub struct Stamp {
    pub path: PathBuf,
    size: u64,
    mtime: Option<SystemTime>,
}
impl Stamp {
    pub fn capture(p: impl AsRef<Path>) -> Result<Self> {
        let path = p.as_ref().canonicalize()?;
        let f = regular(&path)?;
        let md = f.metadata()?;
        Ok(Self {
            path,
            size: md.len(),
            mtime: md.modified().ok(),
        })
    }
    pub fn open(&self) -> Result<File> {
        let f = regular(&self.path)?;
        let md = f.metadata()?;
        ensure!(
            self.size == md.len() && self.mtime == md.modified().ok(),
            "源文件已变化，请刷新后再操作"
        );
        Ok(f)
    }
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}
#[derive(Clone, Debug)]
pub struct Members {
    pub files: Vec<Option<Stamp>>,
    pub level: RaidLevel,
    pub stripe: u64,
    pub offset: u64,
    pub delay: u32,
    pub rebuild: Option<usize>,
}
impl Members {
    pub fn open(&self) -> Result<Disk> {
        let members = self
            .files
            .iter()
            .map(|s| {
                s.as_ref()
                    .map(|st| -> Result<Disk> { Ok(Disk::from_file(st.open()?)?) })
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(members.len() >= 2, "请按阵列顺序添加成员");
        if let Some(idx) = self.rebuild {
            Ok(vdisk::rebuild_member_delayed(
                members,
                self.level,
                self.stripe,
                self.offset,
                self.delay,
                idx,
            )?)
        } else {
            Ok(vdisk::raid_delayed(
                members,
                self.level,
                self.stripe,
                self.offset,
                self.delay,
            )?)
        }
    }
}
pub fn pvs(paths: &[Stamp]) -> Result<Vec<Disk>> {
    paths
        .iter()
        .map(|s| Ok(Disk::from_file(s.open()?)?))
        .collect()
}
#[derive(Clone, Debug)]
pub enum Source {
    Physical(Physical),
    Shared(std::sync::Arc<crate::share::Remote>),
    Image {
        file: Stamp,
        force: Option<u32>,
    },
    Archive {
        file: Stamp,
        base: Option<Stamp>,
    },
    Recovery {
        file: Stamp,
        index: std::sync::Arc<crate::rescue::Snapshot>,
    },
    Pool(std::sync::Arc<crate::pools::View>),
    Raid(Members),
    Chain(Vec<Stamp>),
    Parts {
        descriptor: Stamp,
        parts: Vec<Stamp>,
    },
    Lvm {
        files: Vec<Stamp>,
        name: String,
    },
    Md(Vec<Stamp>),
    Ldm {
        files: Vec<Stamp>,
        name: String,
    },
}
impl Source {
    pub fn file(&self) -> Option<&Path> {
        match self {
            Self::Image { file, .. } | Self::Archive { file, .. } | Self::Recovery { file, .. } => {
                Some(&file.path)
            }
            _ => None,
        }
    }
    pub fn physical(&self) -> Option<&Physical> {
        match self {
            Self::Physical(p) => Some(p),
            _ => None,
        }
    }
    pub fn disk(&self) -> Result<Disk> {
        Ok(match self {
            Self::Image { file, force } => {
                if let Some(sec) = force {
                    Disk::raw_sector(file.open()?, *sec)?
                } else {
                    Disk::from_file(file.open()?)?
                }
            }
            Self::Raid(members) => members.open()?,
            Self::Chain(files) => {
                ensure!(
                    (2..=16).contains(&files.len()),
                    "差分链需有 2 到 16 个镜像，最早的基准盘排在第一位"
                );
                let mut current = Disk::from_file(files[0].open()?)?;
                for child in &files[1..] {
                    current = Disk::with_parent(child.open()?, current)?
                }
                current
            }
            Self::Parts { descriptor, parts } => {
                let inputs = parts.iter().map(Stamp::open).collect::<Result<Vec<_>>>()?;
                Disk::from_vmdk_parts(descriptor.open()?, inputs)?
            }
            Self::Lvm { files, name } => vdisk::open_lvm(pvs(files)?, name)?,
            Self::Md(files) => vdisk::open_md(pvs(files)?)?,
            Self::Ldm { files, name } => vdisk::open_ldm(pvs(files)?, name)?,
            _ => bail!("此来源没有虚拟磁盘容器"),
        })
    }
    pub fn sdi(&self, m: &Meter) -> Result<vault::Archive> {
        let Self::Archive { file, base } = self else {
            bail!("请先打开 SDI 归档")
        };
        vault::Archive::open(
            file.open()?,
            base.as_ref().map(|s| vault::reference(s, m)).transpose()?,
            m,
        )
    }
    pub fn open(&self, m: &Meter) -> Result<Reader> {
        m.check()?;
        Ok(match self {
            Self::Physical(p) => Box::new(p.open()?),
            Self::Shared(remote) => remote.reader(),
            Self::Pool(view) => view.open(m)?,
            Self::Archive { .. } => Box::new(self.sdi(m)?),
            Self::Recovery { file, index } => {
                file.open()?;
                index.stream()?
            }
            _ => Box::new(self.disk()?),
        })
    }
    pub fn protect(&self, path: &Path) -> Result<()> {
        if let Self::Physical(p) = self {
            p.recheck()?;
            let targets = device::output_disk(path)
                .context("未能核实输出所在物理盘，请选择另一块本地硬盘")?;
            ensure!(
                !targets.contains(&p.n),
                "请把数据导出到另一块物理磁盘，避免覆盖待恢复的数据"
            );
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct Media {
    pub name: String,
    pub bus: String,
    pub len: u64,
    pub sector: u32,
    pub scheme: String,
    pub desc: String,
    pub areas: Vec<Area>,
    pub warnings: Vec<String>,
    pub table: Option<layout::Disk>,
    pub source: Source,
    pub id: String,
}
pub fn mapped(p: &layout::Partition, sec: u32) -> Area {
    Area {
        number: p.number,
        start: p.start.saturating_mul(sec as u64),
        bytes: p.sectors.saturating_mul(sec as u64),
        name: p.name.clone(),
        label: p.label.clone(),
        kind: p.kind.clone(),
        id: p.id.clone(),
        attrs: p.attrs,
        active: p.active,
        logical: p.logical,
        fs: p.fs.clone(),
        ..Default::default()
    }
}
pub fn type_name(kind: &str) -> &'static str {
    match kind {
        layout::ESP | "EF" => "EFI 系统",
        layout::MSR => "Microsoft 保留",
        layout::RECOVERY | "27" => "Windows 恢复",
        layout::BASIC | "07" => "基本数据",
        layout::LINUX | "83" => "Linux 数据",
        layout::LVM | "8E" => "Linux LVM",
        layout::SWAP | "82" => "Linux 交换",
        layout::HFS => "Apple HFS+",
        layout::APFS => "Apple APFS",
        "0C" | "0B" => "FAT32",
        "06" | "0E" => "FAT16",
        "42" => "动态卷",
        _ => "数据分区",
    }
}
impl Media {
    pub fn physical(p: Physical) -> Self {
        Self {
            name: p.model.clone(),
            bus: p.bus.clone(),
            len: p.len,
            sector: p.sector,
            scheme: p.scheme.clone(),
            desc: format!(
                "磁盘 {}   ·   {} 逻辑扇区   ·   {} 物理扇区",
                p.n,
                bytes(p.sector as u64),
                bytes(p.physical as u64)
            ),
            areas: p.parts.clone(),
            warnings: p.warnings.clone(),
            table: None,
            id: p.disk_id.clone(),
            source: Source::Physical(p),
        }
    }
    pub fn image(path: &Path, force: Option<u32>, base: Option<&Path>, m: &Meter) -> Result<Self> {
        let file = Stamp::capture(path)?;
        let mut f = file.open()?;
        let src = if force.is_none() && crate::rescue::recognized(&mut f)? {
            ensure!(base.is_none(), "救援分段不使用差异基准");
            let index = std::sync::Arc::new(crate::rescue::Snapshot::open(&file.path, m)?);
            Source::Recovery { file, index }
        } else if force.is_none() && vault::is_archive(&mut f)? {
            Source::Archive {
                file,
                base: base.map(Stamp::capture).transpose()?,
            }
        } else {
            Source::Image { file, force }
        };
        Self::load(src, m)
    }
    pub fn load(source: Source, m: &Meter) -> Result<Self> {
        m.check()?;
        let (name, bus, len, mut sector, desc, mut r): (String, String, u64, u32, String, Reader) =
            match &source {
                Source::Physical(p) => {
                    let mut f = source.open(m)?;
                    let mut out = Self::physical(p.clone());
                    out.parse(&mut f, true)?;
                    return Ok(out);
                }
                Source::Shared(remote) => (
                    format!("共享镜像 · {}", remote.addr),
                    "TLS 1.3".into(),
                    remote.len,
                    remote.sector,
                    "只读连接 · 对方停止共享后，未读取的数据将不再可用".into(),
                    remote.reader(),
                ),
                Source::Pool(v) => {
                    let mut reader = v.open(m)?;
                    let sector = if read_at(&mut reader, 512, 8)? != b"EFI PART"
                        && read_at(&mut reader, 4096, 8)? == b"EFI PART"
                    {
                        4096
                    } else {
                        512
                    };
                    (
                        format!("存储空间 {} · {}", v.id, v.name),
                        "Space".into(),
                        v.len,
                        sector,
                        v.description(),
                        reader,
                    )
                }
                Source::Recovery { file, index } => {
                    let stats = index.status();
                    (
                        file.name(),
                        "SRS".into(),
                        stats.total,
                        stats.sector,
                        stats.describe(),
                        index.stream()?,
                    )
                }
                Source::Archive { file, .. } => {
                    let a = source.sdi(m)?;
                    let info = &a.info;
                    (
                        file.name(),
                        "SDI".into(),
                        info.len,
                        info.sector,
                        format!(
                            "已存储 {}   ·   压缩 {} 块   ·   零块 {}   ·   基准引用 {}",
                            bytes(info.saved),
                            info.packed,
                            info.zeros,
                            info.inherited
                        ),
                        Box::new(a),
                    )
                }
                _ => {
                    let disk = source.disk()?;
                    let name = match &source {
                        Source::Image { file, .. } => file.name(),
                        Source::Chain(v) => format!(
                            "{}  ·  {} 层",
                            v.last().context("缺少差分盘")?.name(),
                            v.len()
                        ),
                        Source::Parts { descriptor, .. } => {
                            format!("{}  ·  分片", descriptor.name())
                        }
                        Source::Lvm { name, .. } | Source::Ldm { name, .. } => name.clone(),
                        Source::Md(_) => "Linux md 阵列".into(),
                        Source::Raid(a) => {
                            if let Some(i) = a.rebuild {
                                format!("{} · 重建成员 {}", a.level, i + 1)
                            } else {
                                format!("{} · {} 位", a.level, a.files.len())
                            }
                        }
                        _ => String::new(),
                    };
                    let fmt = disk.format();
                    if fmt == Format::Raw
                        && matches!(&source, Source::Image { force: None, .. })
                        && source
                            .file()
                            .and_then(Path::extension)
                            .and_then(|p| p.to_str())
                            .is_some_and(|p| {
                                matches!(
                                    p.to_ascii_lowercase().as_str(),
                                    "pmf"
                                        | "dgi"
                                        | "e01"
                                        | "vmdk"
                                        | "vhd"
                                        | "vhdx"
                                        | "vdi"
                                        | "qcow2"
                                        | "sdi"
                                        | "srs"
                                        | "srb"
                                )
                            })
                    {
                        bail!(
                            "未识别此容器，已停止按普通镜像解析。需要查看原始字节时请在虚拟磁盘页手动指定 RAW"
                        )
                    }
                    (
                        name,
                        fmt.to_string(),
                        disk.len(),
                        disk.sector_size(),
                        disk.description(),
                        Box::new(disk),
                    )
                }
            };
        ensure!(len > 0, "空文件没有可读取的数据");
        if bus == "RAW"
            && matches!(&source, Source::Image { force: None, .. })
            && len >= 8192
            && read_at(&mut r, 512, 8)? != b"EFI PART"
            && read_at(&mut r, 4096, 8)? == b"EFI PART"
        {
            sector = 4096
        }
        let mut media = Self {
            name,
            bus,
            len,
            sector,
            desc,
            areas: vec![],
            warnings: vec![],
            table: None,
            source,
            id: String::new(),
            scheme: "RAW".into(),
        };
        if let Err(e) = media.parse(&mut r, false) {
            media
                .warnings
                .push(format!("分区表无法解析，仍可查看原始数据。{e}"))
        }
        if let Source::Recovery { index, .. } = &media.source {
            let missing = index.status().missing;
            if missing > 0 {
                media.warnings.push(format!(
                    "救援镜像中有 {} 读取失败，暂以零填充。可在断点克隆里查看缺失范围。",
                    bytes(missing)
                ));
            }
        }
        if matches!(media.source, Source::Pool(_)) {
            media
                .warnings
                .push("实验性存储空间映射。请核对分区、已知文件与备份，再使用导出的内容。".into());
        }
        if !matches!(media.source, Source::Shared(_))
            && media.len <= 1 << 30
            && media.areas.len() <= 12
            && media.warnings.is_empty()
        {
            for a in &mut media.areas {
                m.check()?;
                if a.fs.is_empty() || a.bytes == 0 {
                    continue;
                }
                if let Ok(info) = volumes::allocation_with_progress(
                    &mut r,
                    a.start,
                    a.bytes,
                    1,
                    &m.stop,
                    |_, _| {},
                ) && info.warnings.is_empty()
                    && info.free_bytes <= a.bytes
                {
                    a.free = Some(info.free_bytes)
                }
            }
        }
        m.check()?;
        Ok(media)
    }
    fn parse(&mut self, r: &mut Reader, merge: bool) -> Result<()> {
        let disk = layout::read(r, self.len, self.sector)?;
        self.scheme = disk.scheme.to_string();
        self.id.clone_from(&disk.disk_id);
        let mut areas = vec![];
        for p in &disk.partitions {
            let mut a = mapped(p, self.sector);
            if a.start
                .checked_add(a.bytes)
                .is_none_or(|end| end > self.len)
            {
                self.warnings.push("已忽略越界分区".into());
                continue;
            }
            if merge && let Some(prior) = self.areas.iter().find(|x| x.start == a.start) {
                a.letter.clone_from(&prior.letter);
                a.free = prior.free;
                if a.fs.is_empty() {
                    a.fs.clone_from(&prior.fs)
                }
                if a.label.is_empty() {
                    a.label.clone_from(&prior.label)
                }
            }
            areas.push(a);
        }
        areas.sort_by_key(|a| a.start);
        self.areas = areas;
        self.warnings.extend_from_slice(&disk.issues);
        self.table = Some(disk);
        Ok(())
    }
    pub fn range(&self, part: Option<usize>) -> Result<Span> {
        if let Some(i) = part {
            let a = self.areas.get(i).context("分区已变更，请重新选择")?;
            Span::new(a.start, a.bytes, self.len)
        } else {
            Span::new(0, self.len, self.len)
        }
    }
    pub fn scope(&self, part: Option<usize>) -> String {
        part.and_then(|i| self.areas.get(i))
            .map(|a| format!("{}  ·  {}", a.title(), bytes(a.bytes)))
            .unwrap_or_else(|| format!("整盘  ·  {}", bytes(self.len)))
    }
    pub fn used(&self) -> Option<u64> {
        let mut used = 0u64;
        let mut any = false;
        for a in self.areas.iter() {
            if let Some(free) = a.free {
                used = used.saturating_add(a.bytes.saturating_sub(free));
                any = true
            }
        }
        any.then_some(used)
    }
    pub fn unallocated(&self) -> u64 {
        self.table
            .as_ref()
            .map(|d| {
                d.free_ranges()
                    .iter()
                    .map(|v| v.1)
                    .sum::<u64>()
                    .saturating_mul(self.sector as u64)
            })
            .unwrap_or_else(|| {
                self.len.saturating_sub(
                    self.areas
                        .iter()
                        .fold(0u64, |acc, a| acc.saturating_add(a.bytes)),
                )
            })
    }
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.name,
            self.len,
            self.sector,
            self.id,
            self.source
                .physical()
                .map(|d| d.n.to_string())
                .or_else(|| self.source.file().map(|p| p.display().to_string()))
                .unwrap_or_else(|| self.desc.clone())
        )
    }
}
pub fn create(path: &Path, len: u64, format: Format, m: &Meter) -> Result<()> {
    ensure!(
        len >= 512 && len.is_multiple_of(512),
        "容量必须是 512 字节的整倍数"
    );
    let name = path.file_name().context("缺少文件名")?.to_string_lossy();
    m.begin("新建虚拟磁盘", len, true);
    new_file(path, |w| {
        vdisk::create_named(w, len, format, &name, |a, b| m.progress(a, b))?;
        m.check()
    })
}
pub fn convert(source: &Media, path: &Path, format: Format, m: &Meter) -> Result<()> {
    source.source.protect(path)?;
    let mut r = source.source.open(m)?;
    let name = path.file_name().context("缺少文件名")?.to_string_lossy();
    m.begin("转换磁盘容器", source.len, true);
    new_file(path, |w| {
        vdisk::convert_with_sector(
            &mut r,
            source.len,
            w,
            format,
            &name,
            source.sector,
            |a, b| m.progress(a, b),
        )?;
        m.check()
    })
}
/// Rebuild a sparse virtual disk into a new file and verify the full logical source.
pub fn grow(
    src: &Media,
    dest: &Path,
    format: Format,
    target: u64,
    compress: bool,
    m: &Meter,
) -> Result<()> {
    ensure!(
        target >= src.len && target <= 128u64 << 40 && target.is_multiple_of(src.sector as u64),
        "容量应为源盘扇区的整倍数，介于源盘容量与 128 TiB 之间"
    );
    let mut input = src.source.disk()?;
    ensure!(
        input.sector_size() == src.sector,
        "请以正确的扇区大小重新打开此镜像"
    );
    let name = dest
        .file_name()
        .context("缺少目标文件名")?
        .to_string_lossy();
    m.begin("重建虚拟磁盘", src.len, true);
    new_file(dest, |w| {
        if compress {
            ensure!(
                format == Format::Qcow2 && target == src.len,
                "压缩只支持按原容量输出 QCOW2"
            );
            vdisk::compress_qcow2(&mut input, w, |a, b| m.progress(a, b))?;
        } else {
            vdisk::resize(&mut input, w, format, &name, target, |a, b| {
                m.progress(a, b)
            })?;
        }
        m.check()?;
        w.sync_all()?;
        let mut unpacked = if format == Format::Raw {
            Disk::raw_sector(w.try_clone()?, src.sector)?
        } else {
            Disk::from_file(w.try_clone()?)?
        };
        ensure!(unpacked.len() == target, "重建后容量不符");
        let cmp = crate::scan::compare(
            &mut input,
            &mut Slice::new(&mut unpacked, src.range(None)?),
            src.range(None)?,
            m,
        )?;
        ensure!(cmp.failed == 0, "新容器回读差异，已停止提交");
        if target > src.len {
            for at in [src.len, target - src.sector as u64] {
                ensure!(
                    read_at(&mut unpacked, at, src.sector as usize)?
                        .iter()
                        .all(|b| *b == 0),
                    "扩展区抽样非零"
                );
            }
        }
        m.check()
    })
}
/// Rebase a partition to stream offset zero when a consumer requires a whole disk.
pub struct Slice<R> {
    r: R,
    start: u64,
    len: u64,
    pos: u64,
}
impl<R: Read + Seek> Slice<R> {
    pub fn new(r: R, s: Span) -> Self {
        Self {
            r,
            start: s.start,
            len: s.len,
            pos: 0,
        }
    }
}
impl<R: Read + Seek> Read for Slice<R> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = (b.len() as u64).min(self.len.saturating_sub(self.pos)) as usize;
        if n == 0 {
            return Ok(0);
        }
        self.r.seek(SeekFrom::Start(self.start + self.pos))?;
        let n = self.r.read(&mut b[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}
impl<R: Read + Seek> Seek for Slice<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.pos = match pos {
            SeekFrom::Start(v) => Some(v),
            SeekFrom::Current(x) => self.pos.checked_add_signed(x),
            SeekFrom::End(x) => self.len.checked_add_signed(x),
        }
        .ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}
