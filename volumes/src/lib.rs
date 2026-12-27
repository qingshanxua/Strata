//! Filesystem catalogue and read-only file recovery for disk images.
//!
//! The caller supplies a seekable input stream and a partition **byte** range.
//! All offsets returned in entries are absolute image offsets. Reads never
//! mutate input and extraction never interprets discovered names as host paths.
//! Pass the same, unchanged source to scan, preview and export.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

mod allocation;
mod apfs;
mod btrfs;
mod common;
mod decoded;
mod ext;
mod fat;
mod hfs;
mod iso;
mod ntfs;
mod refs;
mod stream;
mod udf;
mod xfs;
use allocation::Collector;
pub use allocation::{allocation, allocation_with_progress, Allocation};
use common::*;
pub use ntfs::{scan_ntfs_indexed, scan_ntfs_remnants, RemnantIndex};
use stream::*;

#[derive(Clone, Debug)]
pub struct ScanOptions {
    /// Search deleted metadata as well as current files.
    pub include_deleted: bool,
    /// Include named NTFS streams and HFS+ resource forks, e.g. /name:rsrc.
    pub include_streams: bool,
    /// Include NTFS internal files and HFS+ private hard-link data.
    pub include_system: bool,
    /// Limit catalogue rows, including directories and streams.
    pub max_entries: usize,
    /// Maximum tree depth (clamped to 512).
    pub max_depth: usize,
    /// Metadata read limit, including repeated reads of damaged structures.
    pub max_metadata_bytes: u64,
    /// Maximum NTFS records, ext orphan slots or records per HFS+ B-tree.
    pub max_records: u64,
    /// Maximum non-contiguous ranges per file.
    pub max_fragments: usize,
    /// Approximate cap on catalogue path strings and retained mappings.
    pub max_catalog_bytes: usize,
    /// Interpret FAT short names as GBK (otherwise CP437).
    pub fat_gbk: bool,
    /// Retain data mappings for deleted entries whose clusters/blocks conflict
    /// with active allocations so callers can salvage unoverwritten regions.
    pub allow_overwritten: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            include_deleted: false,
            include_streams: true,
            include_system: false,
            max_entries: 100_000,
            max_depth: 128,
            max_metadata_bytes: 2 << 30,
            max_records: 2_000_000,
            max_fragments: 131_072,
            max_catalog_bytes: 256 << 20,
            fat_gbk: true,
            allow_overwritten: false,
        }
    }
}

/// Recovery confidence and overwrite risk level for a catalog entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryLevel {
    /// Active (non-deleted) entry in the live filesystem.
    Active,
    /// Deleted entry with intact resident/inline data or 0% cluster/block conflict.
    Good,
    /// Deleted entry with partial allocation conflict (some clusters/blocks reused).
    PartialOverwrite,
    /// Deleted entry with heavy/complete allocation conflict.
    HighRisk,
    /// Metadata-only, zero-length, or missing usable extent/data stream.
    MetadataOnly,
    /// Allocation bitmap unavailable or volume geometry unknown.
    Unknown,
}

impl RecoveryLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "正常",
            Self::Good => "良好",
            Self::PartialOverwrite => "可能部分覆盖",
            Self::HighRisk => "高覆盖风险",
            Self::MetadataOnly => "仅元数据",
            Self::Unknown => "未知",
        }
    }
    pub fn is_recoverable(self) -> bool {
        matches!(self, Self::Active | Self::Good | Self::PartialOverwrite)
    }
}

/// Structured overwrite-risk and recoverability assessment.
#[derive(Clone, Debug, PartialEq)]
pub struct RecoveryHealth {
    pub level: RecoveryLevel,
    /// Physical clusters/blocks covered by this file (0 if resident/inline/unknown).
    pub total_units: u64,
    /// Clusters/blocks currently marked allocated in the volume bitmap or FAT.
    pub conflicted_units: u64,
    /// Conflicted fraction in 0.0..=1.0.
    pub conflict_ratio: f32,
    /// True if data clusters were inferred contiguous (e.g. cleared FAT chain).
    pub inferred_contiguous: bool,
    /// Human-readable Chinese reason.
    pub reason: String,
}

impl RecoveryHealth {
    pub fn active() -> Self {
        Self {
            level: RecoveryLevel::Active,
            total_units: 0,
            conflicted_units: 0,
            conflict_ratio: 0.0,
            inferred_contiguous: false,
            reason: String::new(),
        }
    }
    pub fn resident(reason: impl Into<String>) -> Self {
        Self {
            level: RecoveryLevel::Good,
            total_units: 0,
            conflicted_units: 0,
            conflict_ratio: 0.0,
            inferred_contiguous: false,
            reason: reason.into(),
        }
    }
    pub fn metadata_only(reason: impl Into<String>) -> Self {
        Self {
            level: RecoveryLevel::MetadataOnly,
            total_units: 0,
            conflicted_units: 0,
            conflict_ratio: 0.0,
            inferred_contiguous: false,
            reason: reason.into(),
        }
    }
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            level: RecoveryLevel::Unknown,
            total_units: 0,
            conflicted_units: 0,
            conflict_ratio: 0.0,
            inferred_contiguous: false,
            reason: reason.into(),
        }
    }
    pub fn from_conflicts(
        total_units: u64,
        conflicted_units: u64,
        first_conflicted: bool,
        inferred_contiguous: bool,
        unit_name: &str,
    ) -> Self {
        if total_units == 0 {
            return Self::metadata_only("文件长度为零或无物理数据段");
        }
        let conflicted = conflicted_units.min(total_units);
        let ratio = (conflicted as f64 / total_units as f64) as f32;
        if conflicted == 0 {
            let reason = if inferred_contiguous {
                format!("连续 {total_units} 个空闲{unit_name}均未冲突（按连续推测）")
            } else {
                format!("全部 {total_units} 个{unit_name}均未与当前分配冲突")
            };
            Self {
                level: RecoveryLevel::Good,
                total_units,
                conflicted_units: 0,
                conflict_ratio: 0.0,
                inferred_contiguous,
                reason,
            }
        } else if conflicted == total_units
            || ratio >= 0.5
            || (first_conflicted && total_units <= 2)
        {
            let pct = (ratio * 100.0).round() as u32;
            let head = if first_conflicted { "含首块，" } else { "" };
            Self {
                level: RecoveryLevel::HighRisk,
                total_units,
                conflicted_units: conflicted,
                conflict_ratio: ratio,
                inferred_contiguous,
                reason: format!("{conflicted}/{total_units} 个{unit_name}已被复用（{head}冲突 {pct}%）"),
            }
        } else {
            let pct = (ratio * 100.0).round().max(1.0) as u32;
            let head = if first_conflicted { "含首块，" } else { "" };
            Self {
                level: RecoveryLevel::PartialOverwrite,
                total_units,
                conflicted_units: conflicted,
                conflict_ratio: ratio,
                inferred_contiguous,
                reason: format!("{conflicted}/{total_units} 个{unit_name}已被复用（{head}冲突 {pct}%）"),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoverySummary {
    pub total: usize,
    pub deleted: usize,
    pub good: usize,
    pub partial_overwrite: usize,
    pub high_risk: usize,
    pub metadata_only: usize,
    pub unknown: usize,
}

#[derive(Clone, Debug, Default)]
pub struct VolumeInfo {
    pub fs: String,
    pub label: String,
    /// Bytes declared by the filesystem (may exclude trailing reserved sectors).
    pub bytes: u64,
    /// Allocation unit in bytes.
    pub block_size: u32,
    pub details: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// Display path, not a host path. Deleted names can match current names.
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub deleted: bool,
    pub size: u64,
    pub modified: String,
    /// Empty if the filesystem has no reliable creation time.
    pub created: String,
    /// FAT may store only the last access date.
    pub accessed: String,
    /// Windows attribute letters or POSIX permissions, if available.
    pub attributes: String,
    /// A stored 8.3 name. Empty when unavailable or ambiguous.
    pub short_name: String,
    /// Location of the first data byte where directly mappable.
    pub offset: Option<u64>,
    /// Location of the directory slot, inode or MFT record.
    pub metadata_offset: Option<u64>,
    /// Known limitations and recovery context in Chinese.
    pub note: String,
    /// Structured recovery confidence and overwrite risk evaluation.
    pub recovery: RecoveryHealth,
    data: Option<Arc<Map>>,
    decoded: Option<Arc<decoded::Stored>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub file_offset: u64,
    /// Absolute input offset, absent for inline buffers and sparse runs.
    pub offset: Option<u64>,
    pub len: u64,
    pub kind: &'static str,
}

impl Entry {
    /// A usable mapping exists. Deleted content may still have been overwritten.
    pub fn readable(&self) -> bool {
        !self.is_dir
            && (self.data.as_ref().is_some_and(|m| m.size == self.size)
                || self.decoded.as_ref().is_some_and(|v| v.size() == self.size))
    }
    /// On-disk runs. For compressed files these are the backing storage runs.
    pub fn fragments(&self) -> Vec<Fragment> {
        self.data.as_ref().map_or_else(Vec::new, |m| m.fragments())
    }
    pub fn fragment_count(&self) -> usize {
        self.data.as_ref().map_or(0, |m| m.parts.len())
    }
    fn new(path: String, dir: bool, deleted: bool, size: u64, meta: Option<u64>) -> Self {
        let name = path.rsplit('/').next().unwrap_or("").to_string();
        Self {
            path,
            name,
            is_dir: dir,
            deleted,
            size,
            modified: String::new(),
            created: String::new(),
            accessed: String::new(),
            attributes: String::new(),
            short_name: String::new(),
            offset: None,
            metadata_offset: meta,
            note: String::new(),
            recovery: if deleted {
                RecoveryHealth::unknown("尚未完成分配位图冲突核查")
            } else {
                RecoveryHealth::active()
            },
            data: None,
            decoded: None,
        }
    }
    fn set_recovery(&mut self, health: RecoveryHealth) {
        self.recovery = health;
    }
    fn annotate(&mut self, s: impl AsRef<str>) {
        let s = s.as_ref();
        if s.is_empty() {
            return;
        }
        if !self.note.is_empty() {
            self.note.push_str(" · ");
        }
        self.note.push_str(s);
    }
    fn set_data(&mut self, map: Arc<Map>) {
        self.offset = map.absolute_at(0);
        self.data = Some(map);
    }
    fn map(&self) -> io::Result<&Map> {
        if self.is_dir {
            return Err(invalid("目录请逐项导出"));
        }
        self.data
            .as_deref()
            .filter(|m| m.size == self.size)
            .ok_or_else(|| {
                invalid(if self.note.is_empty() {
                    "缺少可读的数据映射"
                } else {
                    self.note.as_str()
                })
            })
    }
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub info: VolumeInfo,
    pub entries: Vec<Entry>,
    pub warnings: Vec<String>,
    /// True if a requested scan was cut short by a bound or skipped corruption.
    pub truncated: bool,
    root_data: Option<Arc<Map>>,
}

impl Catalog {
    /// Aggregate recovery confidence counts across all entries.
    pub fn recovery_summary(&self) -> RecoverySummary {
        let mut s = RecoverySummary {
            total: self.entries.len(),
            ..Default::default()
        };
        for e in &self.entries {
            if e.deleted {
                s.deleted += 1;
            }
            match e.recovery.level {
                RecoveryLevel::Active => {}
                RecoveryLevel::Good => s.good += 1,
                RecoveryLevel::PartialOverwrite => s.partial_overwrite += 1,
                RecoveryLevel::HighRisk => s.high_risk += 1,
                RecoveryLevel::MetadataOnly => s.metadata_only += 1,
                RecoveryLevel::Unknown => s.unknown += 1,
            }
        }
        s
    }
    /// Validate all known file and directory references before returning a
    /// FAT file's full cluster ranges. Call on a fresh catalogue of the same
    /// immutable snapshot. Any overlap or incomplete walk rejects the plan.
    pub fn fat_file_ranges(&self, path: &str) -> io::Result<Vec<Fragment>> {
        require(
            matches!(self.info.fs.as_str(), "FAT12" | "FAT16" | "FAT32"),
            "操作限 FAT12、FAT16、FAT32",
        )?;
        require(
            !self.truncated && self.warnings.is_empty(),
            "目录或分配表检查未通过",
        )?;
        let root = self
            .root_data
            .as_ref()
            .ok_or_else(|| invalid("缺少根目录映射"))?;
        let key = path.to_uppercase();
        let mut names = self
            .entries
            .iter()
            .filter(|e| !e.deleted && e.path.to_uppercase() == key);
        let e = names.next().ok_or_else(|| invalid("请使用完整文件路径"))?;
        require(
            names.next().is_none() && e.path == path && e.readable(),
            "路径有歧义或映射不完整",
        )?;
        let map = e.map()?;
        let mut spans: Vec<_> = map.ranges().collect();
        require(spans.len() == map.parts.len(), "文件包含非物理区段")?;
        spans.sort_unstable();
        require(
            spans.windows(2).all(|p| p[0].0 + p[0].1 <= p[1].0),
            "文件内部数据簇重叠",
        )?;
        let check_map = |m: &Map| -> io::Result<()> {
            for (start, len) in m.ranges() {
                let n = spans.partition_point(|(other, _)| *other < start + len);
                require(
                    n == 0 || spans[n - 1].0 + spans[n - 1].1 <= start,
                    "与另一文件或目录共用数据簇",
                )?;
            }
            Ok(())
        };
        check_map(root)?;
        for other in &self.entries {
            if !other.deleted && !std::ptr::eq(e, other) {
                let m = other
                    .data
                    .as_ref()
                    .ok_or_else(|| invalid("存在未知文件或目录映射"))?;
                check_map(m)?;
            }
        }
        Ok(e.fragments())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Progress {
    pub entries: usize,
    pub metadata_bytes: u64,
    /// Present during sequential table scans, otherwise zero.
    pub records: u64,
    pub total_records: u64,
}

enum Filesystem {
    Fat(fat::Fat),
    Ext(ext::Ext),
    Ntfs(ntfs::Ntfs),
    Refs(refs::Refs),
    Iso(iso::Iso),
    Udf(udf::Udf),
    Xfs(xfs::Xfs),
    Btrfs(btrfs::Btrfs),
    Apfs(apfs::Apfs),
    Hfs(hfs::Hfs),
}
impl Filesystem {
    fn open<R: Read + Seek>(s: &mut Source<'_, R>) -> io::Result<(Self, VolumeInfo)> {
        let b = s.read(0, 512)?;
        if &b[32..36] == b"NXSB" {
            return apfs::open(s, &b).map(|(v, i)| (Self::Apfs(v), i));
        }
        if &b[..4] == b"XFSB" {
            return xfs::open(s, &b).map(|(v, i)| (Self::Xfs(v), i));
        }
        match &b[3..11] {
            b"NTFS    " => return ntfs::open(s, &b).map(|(v, i)| (Self::Ntfs(v), i)),
            b"ReFS\0\0\0\0" => return refs::open(s, &b).map(|(v, i)| (Self::Refs(v), i)),
            b"EXFAT   " => return fat::open(s, &b).map(|(v, i)| (Self::Fat(v), i)),
            b"-FVE-FS-" => return Err(unsupported("BitLocker 卷请先由系统解锁后读取解锁卷")),
            _ => {}
        }
        if s.part.len >= 2048 {
            let sb = s.read(1024, 1024)?;
            if matches!(&sb[..2], b"H+" | b"HX") || (&sb[..2] == b"BD" && &sb[124..126] == b"H+") {
                return hfs::open(s, &sb).map(|(v, i)| (Self::Hfs(v), i));
            }
            if le16(&sb, 56) == 0xef53 {
                return ext::open(s, &sb).map(|(v, i)| (Self::Ext(v), i));
            }
        }
        if s.part.len >= 17 * 2048 {
            let lead = s.read(16 * 2048, 7)?;
            let iso = &lead[1..6] == b"CD001";
            if (iso || matches!(&lead[1..6], b"BEA01" | b"BOOT2" | b"NSR02" | b"NSR03"))
                && udf::recognized(s)?
            {
                match udf::open(s) {
                    Ok((v, info)) => return Ok((Self::Udf(v), info)),
                    Err(e) if iso && !s.stopped && e.kind() != io::ErrorKind::Interrupted => {
                        let (v, mut info) = iso::open(s)?;
                        info.details.push((
                            "混合光盘".into(),
                            format!("UDF 视图读取失败，显示 ISO 目录 · {e}"),
                        ));
                        return Ok((Self::Iso(v), info));
                    }
                    Err(e) => return Err(e),
                }
            }
            if iso {
                return iso::open(s).map(|(v, i)| (Self::Iso(v), i));
            }
        }
        if s.part.len >= 65536 + 4096 && &s.read(65536 + 64, 8)?[..] == b"_BHRfS_M" {
            return btrfs::open(s).map(|(v, i)| (Self::Btrfs(v), i));
        }
        fat::open(s, &b).map(|(v, i)| (Self::Fat(v), i))
    }
}

pub fn inspect<R: Read + Seek>(r: &mut R, start: u64, len: u64) -> io::Result<VolumeInfo> {
    let opt = ScanOptions::default();
    let stop = AtomicBool::new(false);
    let mut notify = |_: Progress| {};
    let mut s = Source::new(r, start, len, &opt, &stop, &mut notify)?;
    Filesystem::open(&mut s).map(|(_, i)| i)
}

pub fn scan<R: Read + Seek>(
    r: &mut R,
    start: u64,
    len: u64,
    opt: &ScanOptions,
    cancel: &AtomicBool,
) -> io::Result<Catalog> {
    scan_with_progress(r, start, len, opt, cancel, |_| {})
}

pub fn scan_with_progress<R: Read + Seek, F: FnMut(Progress)>(
    r: &mut R,
    start: u64,
    len: u64,
    opt: &ScanOptions,
    cancel: &AtomicBool,
    mut notify: F,
) -> io::Result<Catalog> {
    let mut s = Source::new(r, start, len, opt, cancel, &mut notify)?;
    let (fs, info) = Filesystem::open(&mut s)?;
    s.catalog.info = info;
    let result = match fs {
        Filesystem::Fat(mut f) => f.scan(&mut s),
        Filesystem::Ntfs(mut f) => f.scan(&mut s),
        Filesystem::Refs(f) => f.scan(&mut s),
        Filesystem::Ext(mut f) => f.scan(&mut s),
        Filesystem::Iso(mut f) => f.scan(&mut s),
        Filesystem::Udf(f) => f.scan(&mut s),
        Filesystem::Xfs(f) => f.scan(&mut s),
        Filesystem::Btrfs(f) => f.scan(&mut s),
        Filesystem::Apfs(f) => f.scan(&mut s),
        Filesystem::Hfs(mut f) => f.scan(&mut s),
    };
    if let Err(e) = result {
        if e.kind() == io::ErrorKind::Interrupted || !s.stopped {
            return Err(e);
        }
        s.truncate(e.to_string());
    }
    s.progress.entries = s.catalog.entries.len();
    (s.notify)(s.progress);
    check(cancel)?;
    Ok(s.catalog)
}

pub fn preview<R: Read + Seek>(
    r: &mut R,
    e: &Entry,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> io::Result<Vec<u8>> {
    read_range(r, e, 0, max_bytes, cancel)
}

/// Return at most 64 MiB in one call. Use export for larger outputs.
pub fn read_range<R: Read + Seek>(
    r: &mut R,
    e: &Entry,
    file_offset: u64,
    max_bytes: usize,
    cancel: &AtomicBool,
) -> io::Result<Vec<u8>> {
    check(cancel)?;
    let len = (e.size.saturating_sub(file_offset)).min(max_bytes as u64);
    if len > 64 << 20 {
        return Err(invalid("单次预览最多读取 64 MiB，请分段读取或导出"));
    }
    if let Some(v) = &e.decoded {
        require(e.readable(), "卷内文件信息不完整")?;
        let mut result = Vec::with_capacity(len as usize);
        if len > 0 {
            v.copy(r, &mut result, file_offset, len, cancel, |_, _| {})?;
        }
        return Ok(result);
    }
    let m = e.map()?;
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0; len as usize];
    m.read(r, file_offset, &mut buf, cancel)?;
    Ok(buf)
}

pub fn export<R: Read + Seek, W: Write>(
    r: &mut R,
    e: &Entry,
    w: &mut W,
    cancel: &AtomicBool,
) -> io::Result<u64> {
    export_with_progress(r, e, w, cancel, |_, _| {})
}

/// A cancelled or failed export can leave partial output. The caller owns the
/// destination and should commit the new file only once this returns success.
pub fn export_with_progress<R: Read + Seek, W: Write, F: FnMut(u64, u64)>(
    r: &mut R,
    e: &Entry,
    w: &mut W,
    cancel: &AtomicBool,
    mut notify: F,
) -> io::Result<u64> {
    check(cancel)?;
    if let Some(v) = &e.decoded {
        require(e.readable(), "卷内文件信息不完整")?;
        return v.copy(r, w, 0, e.size, cancel, notify);
    }
    let m = e.map()?;
    let mut buf = vec![0; e.size.min(1 << 20) as usize];
    let mut done = 0;
    notify(0, e.size);
    while done < e.size {
        let n = (e.size - done).min(buf.len() as u64) as usize;
        m.read(r, done, &mut buf[..n], cancel)?;
        check(cancel)?;
        w.write_all(&buf[..n])?;
        done += n as u64;
        notify(done, e.size);
    }
    check(cancel)?;
    w.flush()?;
    Ok(done)
}

/// Sanitize one Windows filename component. The caller should still create a
/// fresh destination (no overwrites or symlink traversal), and disambiguate
/// duplicate names, stream names and deleted candidates.
pub fn safe_filename(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if out.len() + c.len_utf8() > 220 {
            break;
        }
        if c.is_control()
            || r#"\/:*?"<>|"#.contains(c)
            || matches!(c,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    out.truncate(out.trim_end_matches([' ', '.']).len());
    let upper = out
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if out.is_empty()
        || matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || ["COM", "LPT"].iter().any(|p| {
            upper
                .strip_prefix(p)
                .is_some_and(|n| n.chars().count() == 1 && "0123456789¹²³".contains(n))
        })
    {
        out.insert(0, '_');
    }
    out
}
