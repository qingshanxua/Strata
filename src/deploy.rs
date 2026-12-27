//! Build a VHDX file privately, then service only its verified ESP and NTFS volume.
//! Host firmware, host BCD, and physical partition tables are never destinations.
use crate::{
    device,
    flow::*,
    media::{Media, Stamp},
    scan::Span,
    winops,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
};
use uuid::Uuid;
const MIB: u64 = 1 << 20;
const ESP: u64 = MIB;
const SYSTEM: u64 = 277 * MIB;
const FINALIZE: &str = include_str!("windows/finalize_vhd.ps1");
const CREATE: &str = include_str!("windows/shadow_create.ps1");
const RELEASE: &str = include_str!("windows/shadow_drop.ps1");
#[derive(Clone)]
pub enum Source {
    Installation {
        file: Stamp,
        index: u32,
        size_gib: u32,
    },
    Windows {
        media: Box<Media>,
        part: usize,
    },
    Running,
}
#[derive(serde::Deserialize)]
struct Snapshot {
    id: String,
    number: u32,
    length: u64,
}
impl Snapshot {
    fn create(m: &Meter) -> Result<Self> {
        m.begin("为当前 Windows 卷创建临时 VSS 快照", 0, false);
        let text = winops::script(CREATE, &[], m, false)?;
        let snap: Self = serde_json::from_str(&text).context("快照服务未返回预期元数据")?;
        ensure!(
            Uuid::parse_str(&snap.id).is_ok_and(|i| !i.is_nil()) && snap.number > 0,
            "快照身份无效"
        );
        Ok(snap)
    }
    fn release(&mut self) -> Result<()> {
        if self.id.is_empty() {
            return Ok(());
        }
        let msg = winops::script(
            RELEASE,
            &[
                ("STRATA_OWN_SHADOW", self.id.clone().into()),
                ("STRATA_OWN_NUMBER", self.number.to_string().into()),
            ],
            &Meter::default(),
            false,
        )
        .with_context(|| {
            format!(
                "未能释放本次创建的 VSS 快照 {}。请在 Windows 中核实。",
                self.id
            )
        })?;
        ensure!(
            msg.contains("STRATA_SNAPSHOT_RELEASED"),
            "未能确认本次快照 {} 已释放",
            self.id
        );
        self.id.clear();
        Ok(())
    }
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            let _ = self.release();
        }
    }
}
fn bounded_local(path: &Path) -> Result<OsString> {
    let raw = path.to_str().context("路径不是可显示的 Unicode")?;
    let s = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    ensure!(
        s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && s.get(1..3) == Some(":\\")
            && s.encode_utf16().count() < 240,
        "此操作要求本地盘符路径，路径须短于 240 个字符"
    );
    Ok(s.into())
}
/// The sparse flag is only requested for an empty anonymous staging file.
pub(crate) fn sparse(h: &File) -> Result<()> {
    use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
    ensure!(
        h.metadata()?.len() == 0 && h.metadata()?.is_file(),
        "临时文件必须为空"
    );
    let mut n = 0;
    let ok = unsafe {
        DeviceIoControl(
            h.as_raw_handle(),
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut n,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("请选择支持稀疏临时文件的本地 NTFS 卷");
    }
    Ok(())
}
fn make_base(h: &mut File, os_size: u64, blank: bool, m: &Meter) -> Result<u64> {
    ensure!(
        (32 * MIB..=2u64 << 40).contains(&os_size) && os_size.is_multiple_of(512),
        "Windows 分区容量无效"
    );
    let len = (SYSTEM + os_size + MIB).div_ceil(MIB) * MIB;
    sparse(h)?;
    h.set_len(len)?;
    let mut d = layout::Disk::new(len, 512, layout::Scheme::Gpt)?;
    d.add(ESP / 512, (260 * MIB) / 512, layout::ESP, "EFI System")?;
    d.add(
        261 * MIB / 512,
        (16 * MIB) / 512,
        layout::MSR,
        "Microsoft reserved",
    )?;
    d.add(SYSTEM / 512, os_size / 512, layout::BASIC, "Windows")?;
    d.save(h)?;
    m.begin("准备 EFI 系统分区", 0, true);
    d.format(h, 1, "FAT32", "SYSTEM", |a, b| m.progress(a, b))?;
    if blank {
        m.begin("准备 Windows 分区", 0, true);
        d.format(h, 3, "NTFS", "Windows", |a, b| m.progress(a, b))?;
    }
    d.save(h)?;
    m.check()?;
    Ok(len)
}
fn copy_ntfs(h: &mut File, source: &mut Reader, r: Span, m: &Meter) -> Result<()> {
    ensure!(
        r.len.is_multiple_of(512) && r.len >= 32 * MIB,
        "Windows 分区必须为 512 字节扇区的 NTFS"
    );
    let mut boot = read_at(source, r.start, 512)?;
    ensure!(
        &boot[3..11] == b"NTFS    " && boot[510..] == [85, 170] && boot[11..13] == [0, 2],
        "未识别受支持的 NTFS 引导记录"
    );
    let n = u64::from_le_bytes(boot[40..48].try_into()?);
    ensure!(
        n.checked_add(1).and_then(|k| k.checked_mul(512)) == Some(r.len),
        "NTFS 容量与分区范围不一致"
    );
    ensure!(
        boot == read_at(source, r.start + r.len - 512, 512)?,
        "NTFS 主备引导扇区不一致，先检查来源"
    );
    m.begin("读取 NTFS 已分配区段", 0, true);
    let a = volumes::allocation_with_progress(source, r.start, r.len, 64, &m.stop, |x, y| {
        m.progress(x, y);
    })?;
    ensure!(
        a.fs.eq_ignore_ascii_case("NTFS") && a.used_bytes > 0 && a.used_bytes <= r.len,
        "NTFS 分配信息无效"
    );
    let mut buffer = vec![0; 2 << 20];
    let mut done = 0;
    let mut prev = r.start;
    m.begin("迁移 Windows 卷和文件系统元数据", a.used_bytes, true);
    for (at, n) in a.ranges {
        ensure!(
            at >= prev
                && at
                    .checked_add(n)
                    .is_some_and(|last| last <= r.start + r.len),
            "NTFS 区段重叠或越界"
        );
        prev = at + n;
        source.seek(SeekFrom::Start(at))?;
        h.seek(SeekFrom::Start(SYSTEM + at - r.start))?;
        let mut rem = n;
        while rem > 0 {
            m.check()?;
            let size = buffer.len().min(rem as usize);
            source.read_exact(&mut buffer[..size])?;
            if buffer[..size].iter().any(|x| *x != 0) {
                h.write_all(&buffer[..size])?;
            } else {
                h.seek(SeekFrom::Current(size as i64))?;
            }
            done += size as u64;
            rem -= size as u64;
            m.progress(done, a.used_bytes);
        }
    }
    ensure!(done == a.used_bytes, "已分配区段总长与位图不符");
    boot[28..32].copy_from_slice(&((SYSTEM / 512) as u32).to_le_bytes());
    for at in [SYSTEM, SYSTEM + r.len - 512] {
        h.seek(SeekFrom::Start(at))?;
        h.write_all(&boot)?;
        ensure!(read_at(h, at, 512)? == boot, "引导扇区写入核对失败");
    }
    m.check()
}
fn validate(d: &Media) -> Result<()> {
    let table = d.table.as_ref().context("缺少分区信息")?;
    ensure!(
        d.sector == 512
            && table.primary_valid
            && table.backup_valid
            && d.areas.len() == 3
            && Uuid::parse_str(d.id.trim_matches(['{', '}'])).is_ok(),
        "新 VHDX 的 GPT 校验失败"
    );
    let a = &d.areas;
    ensure!(
        a[0].start == ESP
            && a[0].kind == layout::ESP
            && a[0].fs == "FAT32"
            && a[1].kind == layout::MSR
            && a[2].start == SYSTEM
            && a[2].fs == "NTFS"
            && a[2].kind == layout::BASIC,
        "新磁盘分区布局不符"
    );
    Ok(())
}
fn pack(h: &mut File, len: u64, vhd: &Path, m: &Meter) -> Result<Media> {
    h.flush()?;
    h.rewind()?;
    m.begin("生成独立 VHDX 容器", len, true);
    new_file(vhd, |f| {
        vdisk::convert_with_sector(
            h,
            len,
            f,
            vdisk::Format::Vhdx,
            "Windows.vhdx",
            512,
            |a, b| m.progress(a, b),
        )?;
        m.check()
    })?;
    let disk = Media::image(vhd, None, None, m)?;
    validate(&disk)?;
    Ok(disk)
}
fn safe_target(dest: &Path) -> Result<PathBuf> {
    let p = check_dest(dest)?;
    ensure!(
        p.extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("vhdx")),
        "请另存为新的 .vhdx 文件"
    );
    bounded_local(&p)?;
    Ok(p)
}
pub fn create(source: &Source, dest: &Path, m: &Meter) -> Result<String> {
    let final_path = safe_target(dest)?;
    let dir = final_path.parent().context("缺少输出目录")?;
    if let Source::Windows { media, .. } = source {
        media.source.protect(&final_path)?;
    }
    if matches!(source, Source::Running) {
        let sys = device::output_disk(&winops::system32()?.join("kernel32.dll"))?;
        let output = device::output_disk(&final_path)?;
        ensure!(
            !sys.is_empty() && !output.is_empty() && sys.iter().all(|i| !output.contains(i)),
            "当前系统快照请输出到另一块本地物理磁盘"
        );
    }
    if !winops::elevated() {
        bail!("部署需要管理员权限。请手动以管理员身份运行盘序。")
    }
    m.check()?;
    let work = tempfile::Builder::new()
        .prefix(".strata-windows-")
        .tempdir_in(dir)?;
    let vhd = work.path().join("Windows.vhdx");
    let mut stage = tempfile::tempfile_in(work.path())?;
    let mut wim = OsString::new();
    let mut image_index = 1u32;
    let len = match source {
        Source::Installation {
            file,
            index,
            size_gib,
        } => {
            ensure!(
                (32..=2048).contains(size_gib) && *index >= 1,
                "请选择 32–2048 GiB 的容量和有效映像索引"
            );
            ensure!(file.path.extension().is_some_and(|s|s.eq_ignore_ascii_case("wim")||s.eq_ignore_ascii_case("esd")),"请选择 WIM 或 ESD");
            ensure!(
                read_at(&mut file.open()?, 0, 8)? == b"MSWIM\0\0\0",
                "WIM 文件头无效"
            );
            wim = bounded_local(&file.path)?;
            image_index = *index;
            make_base(
                &mut stage,
                ((*size_gib as u64) << 30) - SYSTEM - MIB,
                true,
                m,
            )?
        }
        Source::Windows { media, part } => {
            ensure!(
                media.source.physical().is_none() && media.sector == 512,
                "请选择静态系统镜像中的 NTFS 分区"
            );
            let r = media.range(Some(*part))?;
            let mut f = media.source.open(m)?;
            let len = make_base(&mut stage, r.len, false, m)?;
            copy_ntfs(&mut stage, &mut f, r, m)?;
            len
        }
        Source::Running => {
            let mut snap = Snapshot::create(m)?;
            let staged = (|| -> Result<u64> {
                let r = Span::new(0, snap.length, snap.length)?;
                let mut f: Reader = Box::new(device::shadow_reader(snap.number, snap.length)?);
                let len = make_base(&mut stage, r.len, false, m)?;
                copy_ntfs(&mut stage, &mut f, r, m)?;
                Ok(len)
            })();
            snap.release()?;
            staged?
        }
    };
    let target = pack(&mut stage, len, &vhd, m)?;
    drop(stage);
    if let Source::Installation { file, .. } = source {
        file.open()?;
    }
    let parameters = [
        ("STRATA_VHD", bounded_local(&vhd)?),
        ("STRATA_ESP", ESP.to_string().into()),
        ("STRATA_WINDOWS", SYSTEM.to_string().into()),
        ("STRATA_DISK_GUID", target.id.clone().into()),
        ("STRATA_DISK_LEN", len.to_string().into()),
        ("STRATA_WIM", wim),
        ("STRATA_INDEX", image_index.to_string().into()),
    ];
    m.check()?;
    m.begin("Windows 正在服务离线 VHDX。请等待卸载完成", 0, false);
    let reply = winops::script(FINALIZE, &parameters, m, false);
    if let Err(err) = reply {
        // An unmount failure must never be followed by cleanup while in use.
        let p = work.keep();
        bail!(
            "部署中止。已保留工作目录供核查，请确认虚拟磁盘已卸载后再处置。{}\n{err:#}",
            p.display()
        )
    }
    ensure!(reply?.contains("STRATA_UEFI_READY"), "离线部署未返回确认");
    let fresh = Media::image(&vhd, None, None, &Meter::default())?;
    validate(&fresh)?;
    ensure!(
        fresh.id == target.id && !final_path.try_exists()?,
        "虚拟盘标识或目标路径已变化"
    );
    publish(&vhd, &final_path)?;
    Ok("已检查 GPT、EFI 文件系统、Windows 分区和离线引导数据库。未改动本机引导顺序，尚需在目标虚拟机验证开机。".to_owned())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_gpt_without_mounting() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut f = tempfile::tempfile_in(tmp.path())?;
        let m = Meter::default();
        let n = make_base(&mut f, 96 * MIB, true, &m)?;
        let vhd = tmp.path().join("Windows.vhdx");
        let disk = pack(&mut f, n, &vhd, &m)?;
        assert_eq!(disk.areas[2].bytes, 96 * MIB);
        assert_eq!(disk.areas[0].bytes, 260 * MIB);
        let mut h = tempfile::tempfile_in(tmp.path())?;
        let n2 = make_base(&mut h, 96 * MIB, false, &m)?;
        copy_ntfs(&mut h, &mut disk.source.open(&m)?, disk.range(Some(2))?, &m)?;
        pack(&mut h, n2, &tmp.path().join("migrated.vhdx"), &m)?;
        Ok(())
    }
    #[test]
    fn privileged_actions_are_scoped() {
        assert!(FINALIZE.contains(" /s ($E+':') /f UEFI"));
        assert!(FINALIZE.contains("Dismount-DiskImage -ImagePath $path"));
        assert!(FINALIZE.contains("/store $bcd"));
        assert!(!FINALIZE.contains("Format-Volume") && !FINALIZE.contains("Clear-Disk"));
        assert!(!CREATE.contains("Remove-Partition"));
        assert!(RELEASE.contains("STRATA_OWN_SHADOW"));
    }
}
