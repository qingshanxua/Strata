//! Windows inventory and bounded, aligned, read-only device access.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    mem::{offset_of, size_of},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Storage::FileSystem::*,
    System::{IO::DeviceIoControl, Ioctl::*},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Area {
    pub number: u32,
    pub start: u64,
    pub bytes: u64,
    pub name: String,
    pub fs: String,
    pub kind: String,
    pub label: String,
    pub letter: String,
    pub free: Option<u64>,
    pub attrs: u64,
    pub active: bool,
    pub logical: bool,
    pub id: String,
}
impl Area {
    pub fn title(&self) -> String {
        let n = if !self.label.is_empty() {
            self.label.clone()
        } else if !self.name.is_empty() {
            self.name.clone()
        } else if self.number > 0 {
            format!("分区 {}", self.number)
        } else {
            "整盘".into()
        };
        if self.letter.is_empty() {
            n
        } else {
            format!("{}  {}", self.letter, n)
        }
    }
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.bytes)
    }
}
#[derive(Clone, Default, Debug)]
pub struct Physical {
    pub n: u32,
    pub model: String,
    pub len: u64,
    pub sector: u32,
    pub physical: u32,
    pub bus: String,
    pub scheme: String,
    pub parts: Vec<Area>,
    pub removable: bool,
    pub trim: Option<bool>,
    pub disk_id: String,
    pub firmware: String,
    pub warnings: Vec<String>,
    device_id: String,
}
fn wide(v: &std::ffi::OsStr) -> Vec<u16> {
    v.encode_wide().chain([0]).collect()
}
fn unpack(s: &[u16]) -> String {
    String::from_utf16_lossy(s.split(|&v| v == 0).next().unwrap_or_default())
        .trim()
        .into()
}
fn ascii(d: &[u8], p: u32) -> String {
    if p == 0 {
        return String::new();
    }
    let s = d
        .get(p as usize..)
        .unwrap_or_default()
        .split(|&b| b == 0)
        .next()
        .unwrap_or_default();
    String::from_utf8_lossy(&s[..s.len().min(120)])
        .trim()
        .into()
}
pub fn le32(d: &[u8], p: usize) -> u32 {
    d.get(p..p.saturating_add(4))
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .unwrap_or(0)
}
fn open_handle(name: &str, read: bool) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(if read { 0x80000000 } else { 0 })
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(name)
}
fn handle(n: u32, read: bool) -> io::Result<File> {
    open_handle(&format!(r"\\.\PhysicalDrive{n}"), read)
}
fn ioctl(f: &File, code: u32, inb: &[u8], cap: usize) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; cap];
    let mut n = 0;
    // All buffers remain live for this synchronous request. No device write IOCTL is exposed.
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            if inb.is_empty() {
                std::ptr::null()
            } else {
                inb.as_ptr().cast()
            },
            inb.len() as u32,
            b.as_mut_ptr().cast(),
            cap as u32,
            &mut n,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    b.truncate(n as usize);
    Ok(b)
}
fn get<T: Copy>(b: &[u8], at: usize) -> Option<T> {
    let s = b.get(at..at.checked_add(size_of::<T>())?)?;
    // Used only with Windows structures written by the OS.
    Some(unsafe { std::ptr::read_unaligned(s.as_ptr().cast()) })
}
fn property(f: &File, prop: i32) -> io::Result<Vec<u8>> {
    let mut q = [0; 12];
    q[..4].copy_from_slice(&prop.to_le_bytes());
    ioctl(f, IOCTL_STORAGE_QUERY_PROPERTY, &q, 4096)
}
fn guid(g: windows_sys::core::GUID) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}
fn extents(f: &File) -> Result<Vec<DISK_EXTENT>> {
    let b = ioctl(f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 65536)?;
    let n = le32(&b, 0) as usize;
    ensure!((1..=2048).contains(&n), "存储卷映射无效");
    (0..n)
        .map(|i| {
            get(
                &b,
                offset_of!(VOLUME_DISK_EXTENTS, Extents) + i * size_of::<DISK_EXTENT>(),
            )
            .context("卷映射不完整")
        })
        .collect()
}
fn drive_letters() -> Vec<(u32, Area)> {
    let mut out = vec![];
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i) as char);
        let root = wide(format!("{letter}\\").as_ref());
        if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
            continue;
        }
        let Ok(f) = open_handle(&format!(r"\\.\{letter}"), false) else {
            continue;
        };
        let Ok(v) = extents(&f) else { continue };
        let mut vol = [0; 260];
        let mut fs = [0; 128];
        let mut free = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                vol.as_mut_ptr(),
                260,
                null_mut(),
                null_mut(),
                null_mut(),
                fs.as_mut_ptr(),
                128,
            )
        };
        let has_free = ok != 0
            && unsafe { GetDiskFreeSpaceExW(root.as_ptr(), null_mut(), null_mut(), &mut free) }
                != 0;
        for e in &v {
            if e.StartingOffset < 0 || e.ExtentLength <= 0 {
                continue;
            }
            out.push((
                e.DiskNumber,
                Area {
                    start: e.StartingOffset as u64,
                    bytes: e.ExtentLength as u64,
                    label: unpack(&vol),
                    letter: letter.clone(),
                    fs: unpack(&fs),
                    free: (has_free && v.len() == 1).then_some(free),
                    ..Default::default()
                },
            ));
        }
    }
    out
}
fn probe(f: &File, n: u32) -> Result<Physical> {
    let data = ioctl(f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 4096)?;
    ensure!(data.len() >= 32, "设备没有介质");
    let len = u64::from_le_bytes(data[24..32].try_into()?);
    let sector = le32(&data, 20);
    ensure!(
        len > 0 && (512..=65536).contains(&sector) && sector.is_power_of_two(),
        "无法获取扇区大小"
    );
    let d = property(f, 0).unwrap_or_default();
    let model = ascii(&d, le32(&d, 16));
    let bus = match le32(&d, 28) {
        1 => "SCSI",
        2 => "ATAPI",
        3 => "ATA",
        4 => "1394",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 => "虚拟",
        15 => "VHD",
        16 => "存储空间",
        17 => "NVMe",
        18 => "SCM",
        19 => "UFS",
        _ => "磁盘",
    };
    let physical = property(f, StorageAccessAlignmentProperty)
        .map(|b| le32(&b, 20))
        .unwrap_or(0)
        .max(sector);
    Ok(Physical {
        n,
        model: if model.is_empty() {
            format!("物理磁盘 {n}")
        } else {
            model
        },
        len,
        sector,
        physical,
        bus: bus.into(),
        removable: d.get(10) == Some(&1),
        device_id: ascii(&d, le32(&d, 24)),
        firmware: ascii(&d, le32(&d, 20)),
        trim: property(f, StorageDeviceTrimProperty)
            .ok()
            .and_then(|d| d.get(8).map(|v| *v != 0)),
        ..Default::default()
    })
}
fn os_layout(f: &File, info: &mut Physical) -> Result<()> {
    let d = ioctl(f, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], 1024 * 1024)?;
    let n = le32(&d, 4) as usize;
    ensure!(d.len() >= 48 && n < 7000, "系统分区表响应无效");
    info.scheme = match le32(&d, 0) {
        1 => {
            let g = get::<DRIVE_LAYOUT_INFORMATION_GPT>(&d, 8).context("GUID 不完整")?;
            info.disk_id = guid(g.DiskId);
            "GPT"
        }
        0 => {
            info.disk_id = format!("{:08X}", le32(&d, 8));
            "MBR"
        }
        _ => "RAW",
    }
    .into();
    for i in 0..n {
        let p = get::<PARTITION_INFORMATION_EX>(
            &d,
            offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry)
                + i * size_of::<PARTITION_INFORMATION_EX>(),
        )
        .context("分区条目截断")?;
        if p.PartitionLength <= 0 || p.StartingOffset < 0 {
            continue;
        }
        let mut a = Area {
            number: p.PartitionNumber,
            start: p.StartingOffset as u64,
            bytes: p.PartitionLength as u64,
            ..Default::default()
        };
        if a.end() > info.len {
            info.warnings.push("存在超出设备容量的分区".into());
            continue;
        }
        match p.PartitionStyle {
            PARTITION_STYLE_GPT => {
                let g = unsafe { p.Anonymous.Gpt };
                a.name = unpack(&g.Name);
                a.kind = guid(g.PartitionType);
                a.attrs = g.Attributes as u64;
                a.id = guid(g.PartitionId)
            }
            PARTITION_STYLE_MBR => {
                let m = unsafe { p.Anonymous.Mbr };
                if matches!(m.PartitionType, 0 | 5 | 0xf | 0x85) {
                    continue;
                }
                a.kind = format!("{:02X}", m.PartitionType);
                a.active = m.BootIndicator;
                a.logical = i >= 4
            }
            _ => continue,
        }
        info.parts.push(a)
    }
    Ok(())
}
pub fn inventory() -> Vec<Physical> {
    let letters = drive_letters();
    let mut all = vec![];
    for n in 0..=127 {
        let Ok(f) = handle(n, false) else { continue };
        let Ok(mut p) = probe(&f, n) else { continue };
        if let Err(e) = os_layout(&f, &mut p) {
            p.warnings.push(format!("系统仅返回卷信息 · {e}"));
            p.scheme = "未知".into()
        }
        for (_, a) in letters.iter().filter(|x| x.0 == n) {
            if let Some(b) = p.parts.iter_mut().find(|b| b.start == a.start) {
                b.letter.clone_from(&a.letter);
                b.free = a.free;
                b.fs.clone_from(&a.fs);
                b.label.clone_from(&a.label);
            } else if a.end() <= p.len {
                let mut b = a.clone();
                b.number = p.parts.iter().map(|a| a.number).max().unwrap_or(0) + 1;
                p.parts.push(b)
            }
        }
        p.parts.sort_by_key(|p| p.start);
        all.push(p);
    }
    all
}
pub fn output_disk(path: &Path) -> Result<Vec<u32>> {
    let dir = path.parent().unwrap_or(path).canonicalize()?;
    let name = wide(dir.as_os_str());
    let mut root = vec![0; 32768];
    let mut vol = vec![0; 1024];
    if unsafe { GetVolumePathNameW(name.as_ptr(), root.as_mut_ptr(), 32768) } == 0
        || unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), vol.as_mut_ptr(), 1024) } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let f = open_handle(unpack(&vol).trim_end_matches('\\'), false)?;
    Ok(extents(&f)?.into_iter().map(|d| d.DiskNumber).collect())
}
impl Physical {
    pub fn recheck(&self) -> Result<()> {
        self.checked(false)?;
        Ok(())
    }
    fn checked(&self, read: bool) -> Result<File> {
        let f = handle(self.n, read).context(if read {
            "读取物理扇区需要以管理员身份运行，亦可打开镜像"
        } else {
            "设备已断开"
        })?;
        let again = probe(&f, self.n)?;
        ensure!(
            again.model == self.model
                && again.len == self.len
                && again.sector == self.sector
                && again.device_id == self.device_id,
            "设备已更换，请刷新后重新选择"
        );
        Ok(f)
    }
    pub fn open(&self) -> Result<RawDisk> {
        Ok(RawDisk {
            f: self.checked(true)?,
            pos: 0,
            len: self.len,
            sector: self.sector as u64,
            buf: vec![0; self.sector as usize],
        })
    }
    pub(crate) fn recovery_identity(&self) -> Result<String> {
        self.verify_identity()?;
        Ok(format!(
            "{:?}",
            (
                &self.device_id,
                &self.model,
                self.len,
                self.sector,
                &self.bus,
                &self.disk_id
            )
        ))
    }
    pub(crate) fn verify_identity(&self) -> Result<()> {
        ensure!(
            !self.device_id.trim().is_empty(),
            "缺少可复核的设备标识，已禁止直接操作"
        );
        self.recheck()
    }
    /// Open a separate offline destination only after the interactive plan is bound.
    pub(crate) fn offline_destination(&self, write: bool) -> Result<File> {
        self.verify_identity()?;
        let f = if write {
            OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_WRITE_THROUGH)
                .open(format!(r"\\.\PhysicalDrive{}", self.n))
                .context("无法独占目标的写入权限，停止操作")?
        } else {
            self.checked(false)?
        };
        let again = probe(&f, self.n)?;
        ensure!(
            again.model == self.model
                && again.len == self.len
                && again.sector == self.sector
                && again.device_id == self.device_id
                && again.bus == self.bus,
            "写入句柄的目标身份不符"
        );
        require_offline(&f)?;
        Ok(f)
    }
    pub fn health(&self) -> Result<Vec<(String, String)>> {
        let f = self.checked(false)?;
        if self.bus == "NVMe" {
            for prop in [
                StorageDeviceProtocolSpecificProperty,
                StorageAdapterProtocolSpecificProperty,
            ] {
                let mut q = [0u8; 48];
                for (i, v) in [
                    (0, prop),
                    (8, ProtocolTypeNvme),
                    (12, NVMeDataTypeLogPage),
                    (16, 2),
                    (24, 40),
                    (28, 512),
                ] {
                    q[i..i + 4].copy_from_slice(&v.to_le_bytes())
                }
                if let Ok(b) = ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &q, 560) {
                    let off = le32(&b, 24) as usize;
                    if off >= 40
                        && le32(&b, 28) >= 512
                        && let Some(d) = b.get((8 + off)..(520 + off))
                    {
                        return nvme_health(d);
                    }
                }
            }
        }
        if let Ok(data) = ioctl(&f, IOCTL_STORAGE_PREDICT_FAILURE, &[], 516)
            && data.len() >= 516
        {
            return ata_health(&data);
        }
        bail!("系统未返回自监测日志。USB 桥接、驱动或权限可能限制访问，未据此判定健康。")
    }
}
pub(crate) fn require_offline(f: &File) -> Result<()> {
    let data = ioctl(
        f,
        IOCTL_DISK_GET_DISK_ATTRIBUTES,
        &[],
        size_of::<GET_DISK_ATTRIBUTES>(),
    )?;
    let attr: GET_DISK_ATTRIBUTES = get(&data, 0).context("设备未提供完整的脱机属性")?;
    ensure!(
        attr.Attributes & DISK_ATTRIBUTE_OFFLINE != 0
            && attr.Attributes & DISK_ATTRIBUTE_READ_ONLY == 0,
        "目标设备必须脱机且可写"
    );
    Ok(())
}
fn nvme_health(d: &[u8]) -> Result<Vec<(String, String)>> {
    ensure!(
        d.len() >= 512 && d.iter().any(|b| *b != 0) && d.iter().any(|b| *b != 255),
        "NVMe 日志内容无效"
    );
    let k = u16::from_le_bytes([d[1], d[2]]);
    let mut v = vec![
        ("严重警告位".into(), format!("0x{:02X}", d[0])),
        (
            "温度".into(),
            if (150..=650).contains(&k) {
                format!("{} °C", k as i32 - 273)
            } else {
                "未报告".into()
            },
        ),
        ("可用备用空间".into(), format!("{} %", d[3])),
        ("备用空间阈值".into(), format!("{} %", d[4])),
        ("寿命已用估计".into(), format!("{} %", d[5])),
    ];
    for (p, name) in [
        (32, "累计读取"),
        (48, "累计写入"),
        (112, "开机次数"),
        (128, "通电小时"),
        (144, "非正常关机"),
        (160, "介质与数据完整性错误"),
        (176, "错误日志条目"),
    ] {
        let num = u128::from_le_bytes(d[p..p + 16].try_into()?);
        v.push((
            name.into(),
            if p < 64 {
                format!("{:.2} TB", num as f64 * 512000. / 1e12)
            } else {
                num.to_string()
            },
        ));
    }
    Ok(v)
}
fn ata_health(d: &[u8]) -> Result<Vec<(String, String)>> {
    ensure!(
        d.len() >= 516 && d[4..].iter().any(|x| *x != 0),
        "设备没有提供可解析的 ATA 属性"
    );
    let mut v = vec![(
        "驱动预测故障".into(),
        if le32(d, 0) == 0 {
            "未触发"
        } else {
            "已触发"
        }
        .into(),
    )];
    for a in d[6..366].as_chunks::<12>().0 {
        if a[0] == 0 || a[0] == 255 {
            continue;
        }
        let tag = match a[0] {
            1 => "原始读取错误",
            5 => "重映射扇区",
            9 => "通电计数",
            12 => "启停次数",
            187 => "报告不可纠正",
            188 => "命令超时",
            190 | 194 => "温度",
            196 => "重映射事件",
            197 => "待处理扇区",
            198 => "脱机不可纠正",
            199 => "接口 CRC",
            _ => "厂商属性",
        };
        let mut raw = [0; 8];
        raw[..6].copy_from_slice(&a[5..11]);
        v.push((
            format!("{:02X} · {tag}", a[0]),
            format!(
                "当前 {}  最差 {}  原始 {}",
                a[3],
                a[4],
                u64::from_le_bytes(raw)
            ),
        ));
    }
    ensure!(v.len() > 1, "驱动没有返回 ATA 属性");
    Ok(v)
}
pub struct RawDisk {
    f: File,
    pos: u64,
    len: u64,
    sector: u64,
    buf: Vec<u8>,
}
pub(crate) fn shadow_reader(id: u32, length: u64) -> Result<RawDisk> {
    ensure!(
        id > 0 && length >= 1 << 20 && length.is_multiple_of(512),
        "快照编号或容量无效"
    );
    let f = open_handle(
        &format!(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy{id}"),
        true,
    )?;
    let mut r = RawDisk {
        f,
        pos: 0,
        len: length,
        sector: 512,
        buf: vec![0; 512],
    };
    let mut b = [0u8; 512];
    r.read_exact(&mut b)?;
    ensure!(
        &b[3..11] == b"NTFS    " && u16::from_le_bytes([b[11], b[12]]) == 512,
        "当前系统迁移需 512 B 逻辑扇区的 NTFS"
    );
    let reported = u64::from_le_bytes(b[40..48].try_into()?);
    ensure!(
        reported.checked_add(1).and_then(|n| n.checked_mul(512)) == Some(length),
        "快照与系统卷容量不匹配"
    );
    r.rewind()?;
    Ok(r)
}
impl Read for RawDisk {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        let size = (self.len.saturating_sub(self.pos))
            .min(to.len() as u64)
            .min(4 * 1024 * 1024);
        if size == 0 {
            return Ok(0);
        }
        let offset = self.pos % self.sector;
        self.f.seek(SeekFrom::Start(self.pos - offset))?;
        let got = if offset != 0 || size < self.sector {
            self.f.read_exact(&mut self.buf)?;
            let n = size.min(self.sector - offset) as usize;
            to[..n].copy_from_slice(&self.buf[offset as usize..offset as usize + n]);
            n
        } else {
            self.f
                .read(&mut to[..(size - size % self.sector) as usize])?
        };
        self.pos += got as u64;
        Ok(got)
    }
}
impl Seek for RawDisk {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nvme_counters() {
        let mut d = [0u8; 512];
        d[1..3].copy_from_slice(&303u16.to_le_bytes());
        d[128] = 35;
        d[160] = 8;
        let h = nvme_health(&d).unwrap();
        assert_eq!(h[1].1, "30 °C");
        assert_eq!(h.iter().find(|t| t.0 == "通电小时").unwrap().1, "35");
        assert!(nvme_health(&[0; 512]).is_err());
    }
    #[test]
    fn ata_counters() {
        let mut d = [0; 516];
        d[6] = 197;
        d[11] = 3;
        assert!(ata_health(&d).unwrap()[1].1.ends_with("原始 3"));
    }
}
