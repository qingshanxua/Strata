//! Read-only comparison and one-way repair of supported redundant volume
//! boot areas. The chosen locations must agree with the candidate's own BPB,
//! the stream boundaries and independent filesystem metadata.
use crate::{Disk, Partition, format::exfat_checksum, probe::fat, probe_volume, util::*};
use std::{
    collections::BTreeSet,
    io::{Read, Result, Seek, Write},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootReport {
    pub fs: String,
    /// Both LBAs are absolute, in the disk's own logical sectors.
    pub primary_lba: u64,
    pub backup_lba: u64,
    /// Number of contiguous sectors in each copy.
    pub sectors: u32,
    pub primary_valid: bool,
    pub backup_valid: bool,
    pub identical: bool,
    pub conflict: bool,
    pub issues: Vec<String>,
}
impl BootReport {
    /// Both copies must agree before considering a change in effective length.
    pub fn short_ntfs(&self, total_sectors: u64) -> Option<u64> {
        if self.fs != "NTFS"
            || !self.primary_valid
            || !self.backup_valid
            || !self.identical
            || self.conflict
        {
            return None;
        }
        let used = self
            .backup_lba
            .checked_sub(self.primary_lba)?
            .checked_add(1)?;
        total_sectors
            .checked_sub(used)
            .filter(|gap| *gap > 0 && *gap < 128)
    }
    pub fn repairable(&self) -> bool {
        !self.conflict && (self.primary_valid ^ self.backup_valid)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Fat32,
    Exfat,
    Ntfs,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Fat32 => "FAT32",
            Self::Exfat => "exFAT",
            Self::Ntfs => "NTFS",
        }
    }
    fn count(self) -> u32 {
        match self {
            Self::Fat32 => 3,
            Self::Exfat => 12,
            Self::Ntfs => 1,
        }
    }
}
struct Pair {
    report: BootReport,
    first: Vec<u8>,
    second: Vec<u8>,
}
#[derive(Clone, Copy)]
struct Location {
    kind: Kind,
    backup: u64,
    sectors: u64,
    sector: u64,
}

type Status = Result<Option<&'static str>>;
// Structural rejection is distinct from an actual read error. Any I/O failure
// propagates instead of making that area an automatic overwrite candidate.
macro_rules! require {
    ($condition:expr,$why:literal) => {
        if !($condition) {
            return Ok(Some($why));
        }
    };
}
fn fat32(r: &mut (impl Read + Seek), b: &[u8], loc: Location) -> Status {
    let s = loc.sector;
    let Some(("FAT32", length, _)) = fat(b) else {
        return Ok(Some("FAT32 引导签名或 BPB 几何无效"));
    };
    require!(
        u64::from(u16le(b, 11)) == s && length <= loc.sectors * s,
        "FAT32 卷容量或逻辑扇区不符"
    );
    let reserve = u64::from(u16le(b, 14));
    let fat_size = u64::from(u32le(b, 36));
    let copies = u64::from(b[16]);
    require!(
        u16le(b, 48) == 1
            && u64::from(u16le(b, 50)) == loc.backup
            && loc.backup >= 3
            && loc.backup + 3 <= reserve,
        "FAT32 备份、FSInfo 或保留扇区位置不符"
    );
    let clusters = (length / s - reserve - copies * fat_size) / u64::from(b[13]);
    let fsi = &b[s as usize..];
    require!(
        u32le(fsi, 0) == 0x41615252
            && u32le(fsi, 484) == 0x61417272
            && u32le(fsi, 508) == 0xaa550000,
        "FSInfo 签名异常"
    );
    let free = u32le(fsi, 488);
    let hint = u32le(fsi, 492);
    require!(
        (free == u32::MAX || u64::from(free) <= clusters)
            && (hint == u32::MAX || (2..clusters + 2).contains(&u64::from(hint))),
        "FSInfo 剩余簇数或搜索起点越界"
    );
    let third = &b[(2 * s) as usize..];
    require!(
        third.iter().all(|&x| x == 0)
            || u16le(third, 510) == 0xaa55
            || u16le(third, third.len() - 2) == 0xaa55,
        "FAT32 第三个引导扇区异常"
    );
    let flags = u16le(b, 40);
    let active = if flags & 0x80 == 0 {
        0
    } else {
        u64::from(flags & 15)
    };
    require!(active < copies, "FAT32 活动表编号无效");
    let address = (reserve + active * fat_size) * s;
    let head = get(r, address, 8)?;
    require!(
        head[0] == b[21]
            && u32le(&head, 0) & 0x0fffff00 == 0x0fffff00
            && u32le(&head, 4) & 0x03ffffff == 0x03ffffff,
        "FAT32 分配表头与 BPB 不符"
    );
    let root = u64::from(u32le(b, 44));
    let next = u32le(&get(r, address + root * 4, 4)?, 0) & 0x0fffffff;
    require!(
        next >= 0x0ffffff8 || (2..clusters + 2).contains(&u64::from(next)),
        "FAT32 根目录簇未分配"
    );
    Ok(None)
}

fn exfat(r: &mut (impl Read + Seek), b: &[u8], loc: Location) -> Status {
    let s = loc.sector;
    require!(
        b[..3] == [0xeb, 0x76, 0x90]
            && &b[3..11] == b"EXFAT   "
            && u16le(b, 510) == 0xaa55
            && b[11..64].iter().all(|&x| x == 0),
        "exFAT 跳转或引导标识无效"
    );
    require!(
        b[108] == s.trailing_zeros() as u8
            && b[109] <= 25 - b[108]
            && b[110] == 1
            && u16le(b, 104) == 0x100
            && u16le(b, 106) & !0x0e == 0
            && (b[112] == 0xff || b[112] <= 100),
        "仅支持有效 exFAT 1.0 单表主备区域"
    );
    for i in 2..=9 {
        require!(
            u32le(b, (s * i - 4) as usize) == 0xaa550000,
            "exFAT 扩展引导扇区签名无效"
        );
    }
    let (body, tail) = b.split_at((11 * s) as usize);
    let crc = exfat_checksum(body);
    require!(
        tail.as_chunks::<4>().0.iter().all(|x| u32le(x, 0) == crc),
        "exFAT 引导校验和不一致"
    );
    let sectors = u64le(b, 72);
    let fat = u64::from(u32le(b, 80));
    let span = u64::from(u32le(b, 84));
    let heap = u64::from(u32le(b, 88));
    let count = u64::from(u32le(b, 92));
    let root = u64::from(u32le(b, 96));
    require!(
        sectors <= loc.sectors
            && sectors >= 1_048_576 / s
            && fat >= 24
            && fat + span <= heap
            && heap < sectors
            && (1..=0xfffffff5).contains(&count)
            && count == (sectors - heap) >> b[109]
            && (2..count + 2).contains(&root)
            && (count + 2) * 4 <= span * s,
        "exFAT 簇堆或文件分配表边界不符"
    );
    let head = get(r, fat * s, 8)?;
    require!(
        u32le(&head, 0) == 0xfffffff8 && u32le(&head, 4) == u32::MAX,
        "exFAT 文件分配表头无效"
    );
    let next = u32le(&get(r, fat * s + root * 4, 4)?, 0);
    require!(
        next == u32::MAX || (2..count + 2).contains(&u64::from(next)),
        "exFAT 根目录簇未分配"
    );
    Ok(None)
}

fn ntfs(r: &mut (impl Read + Seek), b: &[u8], loc: Location, reading: bool) -> Status {
    let s = loc.sector;
    require!(
        matches!(b[0], 0xeb | 0xe9)
            && &b[3..11] == b"NTFS    "
            && u16le(b, 510) == 0xaa55
            && u64::from(u16le(b, 11)) == s,
        "NTFS 跳转、逻辑扇区或引导签名不符"
    );
    require!(
        b[14..21].iter().all(|&x| x == 0)
            && u16le(b, 22) == 0
            && u32le(b, 32) == 0
            && u32le(b, 80) == 0,
        "NTFS 保留字段异常或包含非标准引导校验和"
    );
    let spc = match b[13] {
        x if x.is_power_of_two() => u64::from(x),
        244..=255 => 1u64 << (256 - u32::from(b[13])),
        _ => return Ok(Some("NTFS 每簇扇区数无效")),
    };
    let sector_count = u64le(b, 40);
    let cluster = s * spc;
    require!(
        cluster <= 65536
            && sector_count == loc.backup
            && sector_count >= 16
            && loc.sectors - sector_count - 1 < spc,
        "NTFS 备份位置与卷长度不符"
    );
    let record_size = match b[64] as i8 {
        x @ 1..=64 => x as u64 * cluster,
        x @ -16..=-9 => 1u64 << (-x as u32),
        _ => return Ok(Some("NTFS 文件记录长度异常")),
    };
    require!(
        record_size.is_power_of_two() && (512..=65536).contains(&record_size),
        "NTFS 文件记录长度异常"
    );
    let mft = u64le(b, 48);
    let mirror = u64le(b, 56);
    require!(mft != mirror, "NTFS 文件表与镜像重叠");
    let mut records = 0;
    for lcn in [mft, mirror] {
        require!(
            lcn > 0 && lcn < sector_count / spc && record_size <= sector_count * s - lcn * cluster,
            "NTFS 文件表位置越界"
        );
        let f = get(r, lcn * cluster, 48)?;
        if &f[..4] == b"FILE"
            && u16le(&f, 6) >= 1
            && u64::from(u32le(&f, 28)) == record_size
            && u32le(&f, 24) <= u32le(&f, 28)
        {
            records += 1;
        }
    }
    // Only a transient, read-only catalogue may fall back to a surviving MFT.
    // Boot verification and any operation returning a repair plan require both.
    require!(
        records == 2 || (reading && records == 1),
        "NTFS 文件表记录或镜像与引导参数不符"
    );
    Ok(None)
}

fn inspect_pair(
    r: &mut (impl Read + Seek),
    loc: Location,
    start: u64,
    reading: bool,
) -> Result<Pair> {
    let n = (loc.sector * u64::from(loc.kind.count())) as usize;
    let first = get(r, 0, n)?;
    let second = get(r, loc.sector * loc.backup, n)?;
    let mut check = |area: &[u8]| match loc.kind {
        Kind::Fat32 => fat32(r, area, loc),
        Kind::Exfat => exfat(r, area, loc),
        Kind::Ntfs => ntfs(r, area, loc, reading),
    };
    let a = check(&first)?;
    let b = check(&second)?;
    let mut issues = Vec::new();
    if loc.kind == Kind::Ntfs && loc.backup < loc.sectors - 1 {
        issues.push(format!("NTFS 声明的备用引导扇区比实际分区末尾提前 {} 个扇区，外部工具可能报告位置异常。检查不会自动调整原卷长度。",loc.sectors-1-loc.backup));
    }
    if let Some(e) = a {
        issues.push(format!("主引导区，{e}"))
    }
    if let Some(e) = b {
        issues.push(format!("备用引导区，{e}"))
    }
    let identical = first == second;
    let mut conflict = a.is_none() && b.is_none() && !identical;
    if conflict {
        issues.push("两个引导区均有效但内容不同，保留两侧原值".into());
        let mut normalized = second.clone();
        if loc.kind == Kind::Fat32 {
            let i = loc.sector as usize + 488;
            normalized[i..i + 8].copy_from_slice(&first[i..i + 8]);
            if normalized == first {
                issues.push("差异仅在 FSInfo 空闲计数及分配提示，备份值可能未同步".into())
            }
        } else if loc.kind == Kind::Exfat {
            normalized[106..108].copy_from_slice(&first[106..108]);
            normalized[112] = first[112];
            if normalized == first {
                issues.push("差异仅在 exFAT 卷标志和已使用百分比，这些字段允许不同步".into())
            }
        }
    }
    if loc.kind == Kind::Exfat
        && a.is_some()
        && b.is_none()
        && &first[3..11] == b"EXFAT   "
        && first[106] & 6 != second[106] & 6
    {
        conflict = true;
        issues.push("原主引导区与备份的未正常卸载或介质错误标志不同，保留现场".into())
    }
    let report = BootReport {
        fs: loc.kind.name().into(),
        primary_lba: start,
        backup_lba: start + loc.backup,
        sectors: loc.kind.count(),
        primary_valid: a.is_none(),
        backup_valid: b.is_none(),
        identical,
        conflict,
        issues,
    };
    Ok(Pair {
        first,
        second,
        report,
    })
}

fn inspect(r: &mut (impl Read + Seek), p: &Partition, ss: u32, reading: bool) -> Result<Pair> {
    let s = u64::from(ss);
    let n = p.sectors;
    ensure(n >= 9, "分区过小，缺少冗余引导区")?;
    ensure(
        matches!(p.fs.as_str(), "" | "FAT32" | "NTFS" | "exFAT"),
        "检查支持 FAT32、NTFS 和 exFAT 冗余引导区",
    )?;
    let mut region = Region::new(r, p.start * s, n * s);
    let prefix = get(&mut region, 0, (n.min(24) * s) as usize)?;
    let at = |i: u64| &prefix[(i * s) as usize..];
    let mut choices = BTreeSet::new();
    let mut standard = None;
    if p.fs == "FAT32"
        || &prefix[82..90] == b"FAT32   "
        || &at(6)[82..90] == b"FAT32   "
        || fat(at(6)).is_some_and(|x| x.0 == "FAT32")
    {
        let hinted = u64::from(u16le(&prefix, 50));
        if hinted >= 3 && hinted + 3 <= n && hinted + 3 <= u64::from(u16le(&prefix, 14)) {
            choices.insert((Kind::Fat32, hinted));
            standard = Some((Kind::Fat32, hinted));
        }
        choices.insert((Kind::Fat32, 6));
    }
    if n >= 24
        && (p.fs == "exFAT" || &prefix[3..11] == b"EXFAT   " || &at(12)[3..11] == b"EXFAT   ")
    {
        choices.insert((Kind::Exfat, 12));
        if p.fs == "exFAT" {
            standard = Some((Kind::Exfat, 12))
        }
    }
    if n >= 17 {
        let window = n.min(65536 / s);
        let tail = get(&mut region, (n - window) * s, (window * s) as usize)?;
        for (i, sector) in tail.chunks_exact(ss as usize).enumerate() {
            let relative = n - window + i as u64;
            if &sector[3..11] == b"NTFS    " && u64le(sector, 40) == relative && relative >= 16 {
                choices.insert((Kind::Ntfs, relative));
            }
        }
        if p.fs == "NTFS" || &prefix[3..11] == b"NTFS    " {
            let declared = u64le(&prefix, 40);
            let base = if declared >= 16 && declared < n && n - declared <= window {
                declared
            } else {
                n - 1
            };
            choices.insert((Kind::Ntfs, base));
            standard = Some((Kind::Ntfs, base))
        }
    }
    ensure(!choices.is_empty(), "未检测到可靠的主备引导区位置")?;
    let mut best: Option<Pair> = None;
    let mut accepted = 0;
    let mut rank = 0;
    for (kind, backup) in choices {
        let pair = inspect_pair(
            &mut region,
            Location {
                kind,
                backup,
                sectors: n,
                sector: s,
            },
            p.start,
            reading,
        )?;
        let valid = pair.report.primary_valid || pair.report.backup_valid;
        if valid {
            accepted += 1
        }
        let quality = 4 * u8::from(valid)
            + 2 * u8::from(standard == Some((kind, backup)))
            + u8::from(kind.name() == p.fs)
            + 1;
        if quality > rank {
            best = Some(pair);
            rank = quality
        }
    }
    let mut pair = best.ok_or_else(|| bad("未找到主备引导区"))?;
    // A valid primary may deliberately declare that it has no backup. An old
    // structure at LBA 6 then supplies no authority to replace the current BPB.
    if pair.report.fs == "FAT32"
        && fat(&prefix).is_some_and(|f| f.0 == "FAT32")
        && matches!(u16le(&prefix, 50), 0 | 0xffff)
    {
        pair.report.conflict = true;
        pair.report
            .issues
            .push("FAT32 主区明确标记无备份，保留已有布局".into());
    }
    if accepted > 1 || (!p.fs.is_empty() && p.fs != pair.report.fs) {
        pair.report.conflict = true;
        pair.report
            .issues
            .push("识别到多个卷布局或与分区记录不匹配，停止自动恢复".into())
    }
    Ok(pair)
}

/// The chosen copy is suitable only for an in-memory catalogue. It is not
/// proof of a consistent volume and cannot be submitted to the repair API.
pub struct CatalogueBoot {
    pub fs: String,
    pub data: Vec<u8>,
    pub primary_lba: u64,
    pub used_lba: u64,
    pub warnings: Vec<String>,
}
pub fn catalogue_boot(
    r: &mut (impl Read + Seek),
    disk_bytes: u64,
    ss: u32,
    start: u64,
    sectors: u64,
) -> Result<CatalogueBoot> {
    let n = geometry(disk_bytes, ss)?;
    ensure(
        start < n && sectors > 0 && sectors <= n - start,
        "分区超出镜像范围",
    )?;
    let p = Partition {
        start,
        sectors,
        ..Default::default()
    };
    let pair = inspect(r, &p, ss, true)?;
    let report = pair.report;
    ensure(!report.conflict, "存在冲突的引导记录，停止自动选择")?;
    ensure(
        report.primary_valid || report.backup_valid,
        "未找到可用的主备卷引导区",
    )?;
    let (used_lba, data) = if report.primary_valid {
        (report.primary_lba, pair.first)
    } else {
        (report.backup_lba, pair.second)
    };
    Ok(CatalogueBoot {
        fs: report.fs,
        primary_lba: report.primary_lba,
        used_lba,
        data,
        warnings: report.issues,
    })
}

impl Disk {
    fn checked_pair(&self, r: &mut (impl Read + Seek), number: u32) -> Result<Pair> {
        let n = geometry(self.size, self.sector_size)?;
        let p = self.partition(number)?;
        ensure(p.start < n && p.sectors <= n - p.start, "分区位置超出镜像")?;
        inspect(r, p, self.sector_size, false)
    }
    /// Check both redundant boot regions without writing to the stream.
    pub fn inspect_boot(&self, r: &mut (impl Read + Seek), number: u32) -> Result<BootReport> {
        Ok(self.checked_pair(r, number)?.report)
    }
    /// Fill a verified zero tail shorter than one cluster in a copy only.
    /// Never resize the partition or relocate a volume with a damaged BPB.
    pub fn align_ntfs_backup(
        &mut self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<BootReport> {
        let (p, offset, len) = self.writable(number)?;
        ensure(
            self.sector_size == 512
                && p.fs == "NTFS"
                && !p.active
                && !p.hidden()
                && p.attrs == 0
                && matches!(p.kind.as_str(), crate::BASIC | "07"),
            "限 512 B 逻辑扇区的普通 NTFS 数据分区",
        )?;
        let pair = self.checked_pair(rw, number)?;
        let gap = pair
            .report
            .short_ntfs(p.sectors)
            .ok_or_else(|| bad("不符合 NTFS 末尾小段对齐条件"))?;
        let free = gap * 512;
        let end = len - free;
        ensure(
            gap < u64::from(pair.first[13]) && end >= 512,
            "相差一个簇以上，保留原范围",
        )?;
        let mut region = Region::new(rw, offset, len);
        let suffix = get(&mut region, end, free as usize)?;
        ensure(
            suffix.iter().all(|v| *v == 0),
            "分区尾部存在数据，已保留现状",
        )?;
        crate::ntfs::resize(&mut region, 512, end, len, &mut cb)?;
        region.flush()?;
        let result = self.inspect_boot(rw, number)?;
        ensure(
            result.primary_valid
                && result.backup_valid
                && result.identical
                && !result.conflict
                && result.backup_lba == p.start + p.sectors - 1,
            "NTFS 分区末尾与主备引导区复核失败",
        )?;
        let volume =
            probe_volume(rw, offset + len, 512, p.start)?.ok_or_else(|| bad("对齐后卷识别失败"))?;
        ensure(volume.fs == "NTFS", "对齐后的卷类型不符")?;
        self.partition_mut(number)?.fs_bytes = volume.fs_bytes;
        Ok(result)
    }
    /// Re-check the stream, repair only the unique invalid side, then read back.
    pub fn repair_boot(
        &mut self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
    ) -> Result<BootReport> {
        let (_, start, len) = self.writable(number)?;
        let pair = self.checked_pair(rw, number)?;
        let info = pair.report;
        ensure(info.repairable(), "仅在一侧有效且布局明确时允许恢复引导区")?;
        let s = u64::from(self.sector_size);
        if info.primary_valid {
            put(rw, info.backup_lba * s, &pair.first)?;
        } else {
            put(rw, start, &pair.second)?;
        }
        rw.flush()?;
        let after = self.inspect_boot(rw, number)?;
        ensure(
            after.primary_valid && after.backup_valid && after.identical && !after.conflict,
            "修复后引导区未通过复核",
        )?;
        let volume = probe_volume(rw, start + len, self.sector_size, info.primary_lba)?
            .ok_or_else(|| bad("引导修复后仍未识别文件系统"))?;
        ensure(volume.fs == after.fs, "引导修复后文件系统类型异常")?;
        let p = self.partition_mut(number)?;
        p.fs = volume.fs;
        p.label = volume.label;
        p.cluster_size = volume.cluster_size;
        p.fs_bytes = volume.fs_bytes;
        Ok(after)
    }
}
