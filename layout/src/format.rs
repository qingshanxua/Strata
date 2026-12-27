//! Format bounded views. Only metadata areas are initialized for FAT and NTFS.
//! ext and Btrfs stream full zero initialization to satisfy sparse-writer contracts.
use crate::{
    BASIC, Disk, ESP, HFS, LINUX, MSR, Partition, Scheme, probe_volume, types::mbr_kind, util::*,
};
use ferrosys::{Timestamp, TreeBuilder, btrfs, exfat, ext, fat};
use std::io::{Read, Result, Seek, SeekFrom, Write};
use uuid::Uuid;

pub(crate) fn fail(e: impl std::fmt::Display) -> std::io::Error {
    bad(e.to_string())
}
fn stamp() -> Timestamp {
    Timestamp::from_secs(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64,
    )
}

pub(crate) struct NtDisk<'a, R> {
    pub region: Region<'a, R>,
    pub bytes: u64,
}
impl<R: Read + Write + Seek> fs_ntfs::block_io::BlockIo for NtDisk<'_, R> {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), String> {
        self.region
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.region.read_exact(buf))
            .map_err(|e| e.to_string())
    }
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> std::result::Result<(), String> {
        put(&mut self.region, offset, buf).map_err(|e| e.to_string())
    }
    fn size(&self) -> u64 {
        self.bytes
    }
    fn sync(&mut self) -> std::result::Result<(), String> {
        self.region.flush().map_err(|e| e.to_string())
    }
    fn can_sync(&self) -> bool {
        false
    }
}
pub(crate) fn ext_label(label: &str) -> Result<[u8; 16]> {
    ensure(
        label.len() <= 16 && !label.contains('\0'),
        "ext 卷标最多 16 个 UTF-8 字节",
    )?;
    let mut raw = [0; 16];
    raw[..label.len()].copy_from_slice(label.as_bytes());
    Ok(raw)
}

pub(crate) fn zero(
    rw: &mut (impl Write + Seek),
    pos: u64,
    bytes: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    let zeros = vec![0; bytes.min(1024 * 1024) as usize];
    rw.seek(SeekFrom::Start(pos))?;
    let mut done = 0;
    while done < bytes {
        progress(cb, done, bytes)?;
        let n = (bytes - done).min(zeros.len() as u64) as usize;
        rw.write_all(&zeros[..n])?;
        done += n as u64;
    }
    Ok(())
}
pub(crate) fn exfat_checksum(region: &[u8]) -> u32 {
    region
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 106 | 107 | 112))
        .fold(0u32, |v, (_, b)| {
            v.rotate_right(1).wrapping_add(u32::from(*b))
        })
}
/// Rewrite a moved partition's hidden-sector fields and both boot copies.
/// Never guess a backup address outside the bounded volume.
pub(crate) fn fix_offset(
    rw: &mut (impl Read + Write + Seek),
    ss: u32,
    start: u64,
    fs: &str,
) -> Result<()> {
    let s = u64::from(ss);
    match fs {
        "FAT12" | "FAT16" | "FAT32" | "NTFS" => {
            let mut b = get(rw, 0, ss as usize)?;
            ensure(
                u32::from(u16le(&b, 11)) == ss && u16le(&b, 510) == 0xaa55,
                "文件系统与磁盘扇区尺寸不一致",
            )?;
            let value =
                u32::try_from(start).map_err(|_| bad("卷起点超出 BPB 隐藏扇区字段的上限"))?;
            w32(&mut b, 28, value);
            if fs == "FAT32" {
                let copy = u16le(&b, 50);
                let info = u16le(&b, 48);
                let reserved = u16le(&b, 14);
                if !matches!(copy, 0 | 0xffff) {
                    ensure(copy < reserved, "FAT32 备份引导扇区位置无效")?;
                    put(rw, u64::from(copy) * s, &b)?;
                    if !matches!(info, 0 | 0xffff)
                        && info < reserved
                        && u32::from(copy) + u32::from(info) < u32::from(reserved)
                    {
                        let fsi = get(rw, u64::from(info) * s, ss as usize)?;
                        if u32le(&fsi, 0) == 0x4161_5252 && u32le(&fsi, 484) == 0x6141_7272 {
                            put(rw, u64::from(copy + info) * s, &fsi)?;
                        }
                    }
                }
            } else if fs == "NTFS" {
                let copy = u64le(&b, 40)
                    .checked_mul(s)
                    .ok_or_else(|| bad("NTFS 引导备份位置溢出"))?;
                ensure(copy >= s, "NTFS 备份引导扇区位置无效")?;
                put(rw, copy, &b)?
            }
            put(rw, 0, &b)
        }
        "exFAT" => {
            for pos in [12 * s, 0] {
                let mut region = get(rw, pos, 12 * ss as usize)?;
                ensure(
                    &region[3..11] == b"EXFAT   " && region[108] == ss.trailing_zeros() as u8,
                    "exFAT 启动区域无效",
                )?;
                let (body, checksum) = region.split_at_mut(11 * ss as usize);
                let crc = exfat_checksum(body);
                ensure(
                    checksum
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|v| u32le(v, 0) == crc),
                    "exFAT 启动区域校验失败",
                )?;
                w64(body, 64, start);
                let crc = exfat_checksum(body);
                for w in checksum.as_chunks_mut::<4>().0 {
                    w32(w, 0, crc)
                }
                put(rw, pos, &region)?
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

impl Disk {
    pub(crate) fn writable(&self, number: u32) -> Result<(Partition, u64, u64)> {
        self.validate()?;
        let p = self.partition(number)?;
        ensure(
            !(self.scheme == Scheme::Gpt
                && p.kind.eq_ignore_ascii_case(BASIC)
                && p.attrs & crate::READ_ONLY != 0),
            "分区带只读属性",
        )?;
        let ss = u64::from(self.sector_size);
        Ok((p.clone(), p.start * ss, p.sectors * ss))
    }

    /// Format an existing partition (in a new image copy); units are chosen automatically.
    pub fn format(
        &mut self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
        fs: &str,
        label: &str,
        cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        self.format_with_cluster(rw, number, fs, label, 0, cb)
    }

    /// Optional explicit allocation-unit size in bytes; 0 selects the format's default.
    pub fn format_with_cluster(
        &mut self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
        fs: &str,
        label: &str,
        cluster: u32,
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        let (p, offset, bytes) = self.writable(number)?;
        let ss = self.sector_size;
        ensure(
            cluster == 0 || (cluster.is_power_of_two() && cluster >= ss),
            "分配单元应为不小于扇区的 2 次幂",
        )?;
        let fs = fs.trim().to_ascii_uppercase();
        ensure(
            !label.contains('\0') && !label.chars().any(char::is_control),
            "卷标含控制字符",
        )?;
        ensure(
            !p.kind.eq_ignore_ascii_case(MSR),
            "Microsoft 保留分区无需格式化",
        )?;
        let esp = p.kind.eq_ignore_ascii_case(ESP) || p.kind.eq_ignore_ascii_case("EF");
        ensure(!esp || fs == "FAT32", "EFI 系统分区请使用 FAT32")?;
        let mut region = Region::new(rw, offset, bytes);
        let source = TreeBuilder::new();
        progress(&mut cb, 0, bytes)?;
        match fs.as_str() {
            "FAT" | "FAT12" | "FAT16" | "FAT32" => {
                use fat::{FatType as T, FatTypeRequest as F};
                let mut opt = fat::FormatOptions::new(serial(), stamp());
                opt.hidden_sectors = p
                    .start
                    .try_into()
                    .map_err(|_| bad("FAT 卷起点超过 32 位限制"))?;
                if !label.is_empty() {
                    opt.label = Some(fat::VolumeLabel::new(label).map_err(fail)?)
                }
                opt.plan.bytes_per_sector = ss;
                opt.plan.fat_type = match fs.as_str() {
                    "FAT32" => F::Exactly(T::Fat32),
                    "FAT16" => F::Exactly(T::Fat16),
                    "FAT12" => F::Exactly(T::Fat12),
                    _ => F::Auto,
                };
                opt.plan.volume_bytes = bytes;
                if cluster != 0 {
                    opt.plan.sectors_per_cluster = fat::ClusterSize::Sectors(cluster / ss)
                } else if fat::plan_layout(&opt.plan).is_err() {
                    // The conventional cluster size can be too large on small 4Kn volumes.
                    // Try each legal allocation unit while retaining the requested FAT width.
                    for spc in [1, 2, 4, 8, 16, 32, 64, 128] {
                        let mut explicit = opt.plan;
                        explicit.sectors_per_cluster = fat::ClusterSize::Sectors(spc);
                        if fat::plan_layout(&explicit).is_ok() {
                            opt.plan = explicit;
                            break;
                        }
                    }
                }
                let plan = fat::FormatPlan::new(source, bytes, opt).map_err(fail)?;
                let l = plan.layout();
                let prefix = (u64::from(l.first_data_sector) + u64::from(l.sectors_per_cluster))
                    * u64::from(ss);
                zero(&mut region, 0, prefix.max(69632).min(bytes), &mut |a, b| {
                    cb(a.saturating_mul(bytes / b.max(1)) / 2, bytes)
                })?;
                plan.write_to(&mut region).map_err(fail)?;
            }
            "EXFAT" => {
                let mut opt = exfat::FormatOptions::new(serial());
                opt.plan.bytes_per_sector = ss;
                if cluster != 0 {
                    opt.plan.cluster_size = exfat::ClusterSize::Bytes(cluster)
                }
                if !label.is_empty() {
                    opt.label = exfat::VolumeLabel::new(label).map_err(fail)?
                }
                let plan = exfat::FormatPlan::new(source, bytes, opt).map_err(fail)?;
                region.observe(&mut cb);
                plan.write_to(&mut region).map_err(fail)?;
                fix_offset(&mut region, ss, p.start, "exFAT")?;
            }
            "NTFS" => {
                ensure(ss == 512, "NTFS 格式化仅支持 512 字节逻辑扇区")?;
                ensure(
                    label.encode_utf16().count() <= 32,
                    "NTFS 卷标最多 32 个 UTF-16 单元",
                )?;
                ensure(p.start <= u64::from(u32::MAX), "NTFS 卷起点超过 32 位限制")?;
                let cluster = if cluster == 0 { 4096 } else { cluster };
                let serial = u64le(Uuid::new_v4().as_bytes(), 0);
                let plan =
                    fs_ntfs::mkfs::plan_format(bytes, cluster, 1024, Some(label), Some(serial))
                        .map_err(fail)?;
                let mut device = NtDisk { region, bytes };
                device.region.observe(&mut cb);
                zero(&mut device.region, 0, bytes.min(69632), &mut |_, _| true)?;
                fs_ntfs::mkfs::format_with_plan(&mut device, &plan).map_err(fail)?;
                fix_offset(&mut device.region, ss, p.start, "NTFS")?;
                // The upstream builder rounds down to whole clusters. A GPT
                // partition ending at the last usable LBA often has a partial
                // cluster. Expand into it with our NTFS metadata writer, moving
                // the alternate boot sector and resizing both $BadClus and the
                // allocation bitmap. Never change the user's partition length.
                let initial = (plan.total_sectors + 1) * u64::from(ss);
                ensure(initial <= bytes, "初始 NTFS 范围超出分区")?;
                if initial != bytes || !plan.clusters.is_multiple_of(64) {
                    crate::ntfs::resize(&mut device.region, ss, initial, bytes, &mut |_, _| true)?;
                }
                let head = get(&mut device.region, 0, ss as usize)?;
                let last = get(&mut device.region, bytes - u64::from(ss), ss as usize)?;
                ensure(
                    head == last && u64le(&head, 40) == bytes / u64::from(ss) - 1,
                    "NTFS 主引导区与分区末扇区未对齐",
                )?;
            }
            "EXT2" | "EXT3" | "EXT4" => {
                ensure(
                    cluster == 0 || cluster == 4096,
                    "ext 格式化采用 4096 字节块",
                )?;
                let id = *Uuid::new_v4().as_bytes();
                let seed = *Uuid::new_v4().as_bytes();
                let mut opt = match fs.as_str() {
                    "EXT2" => ext::ext2(id, stamp(), seed),
                    "EXT3" => ext::ext3(id, stamp(), seed),
                    _ => ext::ext4(id, stamp(), seed),
                };
                opt.volume_name = ext_label(label)?;
                let plan = ext::FormatPlan::new(source, bytes, opt).map_err(fail)?;
                zero(&mut region, 0, bytes, &mut |a, b| cb(a / 10 * 9, b))?;
                plan.write_to(&mut region).map_err(fail)?;
            }
            "BTRFS" => {
                ensure(
                    cluster == 0 || cluster == 4096,
                    "Btrfs 格式化采用 4096 字节扇区",
                )?;
                let mut opt = btrfs::FormatOptions::new(*Uuid::new_v4().as_bytes(), stamp());
                opt.chunk_tree_uuid = *Uuid::new_v4().as_bytes();
                opt.device_uuid = *Uuid::new_v4().as_bytes();
                opt.label = btrfs::VolumeLabel::new(label).map_err(fail)?;
                let plan = btrfs::FormatPlan::new(source, bytes, opt).map_err(fail)?;
                zero(&mut region, 0, bytes, &mut |a, b| cb(a / 10 * 9, b))?;
                plan.write_to(&mut region).map_err(fail)?;
            }
            "HFS+" | "HFSX" => {
                crate::hfsfmt::format_hfs(
                    &mut region,
                    bytes,
                    ss,
                    label,
                    cluster,
                    fs == "HFSX",
                    &mut cb,
                )?;
            }
            "XFS" => {
                crate::xfsfmt::format_xfs(&mut region, bytes, ss, label, cluster, &mut cb)?;
            }
            _ => {
                return Err(bad(
                    "支持 FAT、FAT12、FAT16、FAT32、exFAT、NTFS、ext2、ext3、ext4、Btrfs、XFS、HFS+ 或 HFSX",
                ));
            }
        }
        rw.flush()?;
        let detected = probe_volume(rw, offset + bytes, ss, p.start)?
            .ok_or_else(|| bad("格式化后未识别到文件系统"))?;
        ensure(
            detected.fs.eq_ignore_ascii_case(&fs)
                || (fs == "FAT" && detected.fs.starts_with("FAT")),
            format!("格式化后的类型不符，读回 {}", detected.fs),
        )?;
        ensure(
            detected.fs_bytes.is_some_and(|n| n <= bytes),
            "格式化后声明容量超出分区",
        )?;
        let scheme = self.scheme;
        let part = self.partition_mut(number)?;
        if !esp {
            if scheme == Scheme::Mbr {
                let hidden = part.hidden();
                part.kind = mbr_kind(&detected.fs).to_owned();
                if hidden {
                    part.set_hidden(true)?
                }
            } else if scheme == Scheme::Gpt
                && (part.kind.eq_ignore_ascii_case(BASIC)
                    || part.kind.eq_ignore_ascii_case(LINUX)
                    || part.kind.eq_ignore_ascii_case(HFS))
            {
                part.kind = match mbr_kind(&detected.fs) {
                    "83" => LINUX,
                    "AF" => HFS,
                    _ => BASIC,
                }
                .to_owned()
            }
        }
        part.fs = detected.fs;
        part.label = detected.label;
        part.fs_bytes = detected.fs_bytes;
        part.cluster_size = detected.cluster_size;
        progress(&mut cb, bytes, bytes)
    }
}
