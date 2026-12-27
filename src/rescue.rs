//! Resumable image acquisition and multi-phase bad-sector rescue engine.
//! Source is always opened read-only. No part is ever reopened for writing.
//! Each successful commit atomically publishes a new file, and only its parent
//! manifest is chosen by the user.
use crate::{
    flow::*,
    media::{Media, Source},
    scan::{self, Span},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use uuid::Uuid;
const MAGIC: &[u8; 8] = b"STRRES01";
const PART: &[u8; 8] = b"STRBLK01";
const PAGE: u64 = 1 << 20;
const BAND: u64 = 64 * PAGE;
const MAX_BANDS: u64 = 1 << 20;
const FOOT: u64 = 44;
const MAX_REV: u8 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    New,
    Continue,
    Retry,
}

/// Multi-phase bad-disk rescue stage (ddrescue-style industrial algorithm).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RescuePhase {
    CopyForward,
    CopyReverse,
    TrimSplit,
    ScrapeRetry,
    Completed,
}
impl RescuePhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::CopyForward => "阶段 1/4 · 正向大块快速拷贝（自适应跳错）",
            Self::CopyReverse => "阶段 2/4 · 逆向边缘抢救",
            Self::TrimSplit => "阶段 3/4 · 坏区二分细化修剪",
            Self::ScrapeRetry => "阶段 4/4 · 多轮扇区级深度重试",
            Self::Completed => "全部抢救阶段已完成",
        }
    }
}

/// Band scheduling priority for unstable disks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadPriority {
    #[default]
    Sequential,
    Reverse,
    MetadataFirst,
    EdgeFirst,
}
impl ReadPriority {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sequential => "顺序优先",
            Self::Reverse => "逆向优先",
            Self::MetadataFirst => "头尾元数据优先（MBR/GPT/首尾卷区）",
            Self::EdgeFirst => "坏区边缘优先",
        }
    }
}

/// Cell health level for UI bad-block heatmaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CellHealth {
    Pending = 0,
    Healthy = 1,
    Slow = 2,
    Trimming = 3,
    Bad = 4,
}

/// Exact error region record (used by UI map, CSV/JSON exports, and 2.15 reset workflow).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorRegion {
    pub start_byte: u64,
    pub len: u64,
    pub start_lba: u64,
    pub end_lba: u64,
    pub status: String,
    pub retry_attempts: u8,
}

/// Structured bad-block health distribution array for UI heatmaps and bad-sector maps.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Heatmap {
    pub total_bytes: u64,
    pub sector_size: u32,
    pub bins: usize,
    pub bin_bytes: u64,
    /// Per-bin health code: 0=Pending, 1=Healthy, 2=Slow/Recovered, 3=PartialBad, 4=Bad.
    pub cells: Vec<u8>,
    /// Fraction of bad/missing bytes in each bin in [0.0, 1.0].
    pub bad_ratio: Vec<f32>,
    pub good_bytes: u64,
    pub bad_bytes: u64,
    pub pending_bytes: u64,
    pub regions: Vec<ErrorRegion>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhaseStats {
    pub phase: RescuePhase,
    pub label: String,
    pub bytes_processed: u64,
    pub bytes_recovered: u64,
    pub bad_regions_after: usize,
    pub elapsed_secs: f64,
    pub avg_mib_s: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RescueOptions {
    pub priority: ReadPriority,
    /// Phase 1 forward read block size (default 1 MiB, sector-aligned).
    pub block_size: usize,
    /// Initial skip step when hitting a bad area (default 64 KiB).
    pub skip_size: usize,
    /// Maximum adaptive skip step during consecutive bad sectors (default 1 MiB).
    pub max_skip_size: usize,
    /// Number of sector-level retry passes in Phase 4 (1..=8, default 3).
    pub sector_retries: u8,
    /// Run all four phases automatically in one invocation (default true).
    pub run_all_phases: bool,
    /// Number of heatmap cells (16..=4096, default 1024).
    pub heatmap_bins: usize,
}
impl Default for RescueOptions {
    fn default() -> Self {
        Self {
            priority: ReadPriority::Sequential,
            block_size: 1 << 20,
            skip_size: 64 << 10,
            max_skip_size: 1 << 20,
            sector_retries: 3,
            run_all_phases: true,
            heatmap_bins: 1024,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RescueReport {
    pub stats: Stats,
    pub current_phase: RescuePhase,
    pub priority: ReadPriority,
    pub phases: Vec<PhaseStats>,
    pub heatmap: Heatmap,
    pub elapsed_secs: f64,
    pub speed_mib_s: f64,
    pub eta_secs: Option<f64>,
    pub speed_samples: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    id: [u8; 16],
    identity: String,
    total: u64,
    sector: u32,
    span: Span,
}
impl Header {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.id != [0u8; 16]
                && self.identity.len() == 64
                && self.identity.bytes().all(|b| b.is_ascii_hexdigit()),
            "救援记录标识无效"
        );
        Span::new(self.span.start, self.span.len, self.total)?;
        let s = self.sector as u64;
        ensure!(
            s.is_power_of_two()
                && (512..=65536).contains(&s)
                && self.span.start.is_multiple_of(s)
                && self.span.len.is_multiple_of(s),
            "断点克隆需要对齐到完整扇区"
        );
        ensure!(
            self.span.len.div_ceil(BAND) <= MAX_BANDS,
            "一次最多处理 64 TiB，请划分范围"
        );
        Ok(())
    }
    fn count(&self) -> usize {
        self.span.len.div_ceil(BAND) as usize
    }
    fn length(&self, i: usize) -> usize {
        (self.span.len - i as u64 * BAND).min(BAND) as usize
    }
    fn directory(&self, p: &Path) -> Result<PathBuf> {
        Ok(p.parent().context("请提供进度文件完整路径")?.join(format!(
            "Strata-{}.parts",
            Uuid::from_bytes(self.id).simple()
        )))
    }
    fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut data = MAGIC.to_vec();
        data.extend(serde_json::to_vec(self)?);
        data.extend(Sha256::digest(&data));
        Ok(data)
    }
    fn decode(f: &mut File) -> Result<Self> {
        let len = f.metadata()?.len();
        ensure!((42..=8192).contains(&len), "救援记录长度异常");
        let b = read_at(f, 0, len as usize)?;
        ensure!(
            b.starts_with(MAGIC) && Sha256::digest(&b[..b.len() - 32])[..] == b[b.len() - 32..],
            "救援记录签名或校验值不符"
        );
        let header: Self = serde_json::from_slice(&b[8..b.len() - 32])?;
        header.validate()?;
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, ErrorKind};
    struct Disk {
        bytes: Cursor<Vec<u8>>,
        bad: Option<u64>,
        offline: Option<u64>,
        reads: Vec<(u64, usize)>,
    }
    impl Seek for Disk {
        fn seek(&mut self, op: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(op)
        }
    }
    impl Read for Disk {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let at = self.bytes.position();
            self.reads.push((at, b.len()));
            if self.offline.is_some_and(|limit| at >= limit) {
                return Err(ErrorKind::NotConnected.into());
            }
            if self.bad.is_some_and(|p| p >= at && p < at + b.len() as u64) {
                return Err(io::Error::from_raw_os_error(23));
            }
            self.bytes.read(b)
        }
    }
    fn setup(span: Span, path: &Path) -> Result<Snapshot> {
        let h = Header {
            id: *Uuid::new_v4().as_bytes(),
            identity: "0".repeat(64),
            total: span.start + span.len,
            sector: 512,
            span,
        };
        fs::create_dir(h.directory(path)?)?;
        save(path, &h.encode()?)?;
        Snapshot::open(path, &Meter::default())
    }

    #[test]
    fn interruption_then_only_missing_ranges() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let plan = temp.path().join("进度.srs");
        let m = Meter::default();
        let start = 4096;
        let len = BAND + 3 * PAGE + 1536;
        let mut job = setup(Span { start, len }, &plan)?;
        let data = (0..len + start)
            .map(|x| ((x * 7 + (x >> 7)) ^ 0x35) as u8)
            .collect::<Vec<_>>();
        let first_bad = start + 400 * 512;
        let mut src = Disk {
            bytes: Cursor::new(data),
            bad: Some(first_bad),
            offline: Some(start + BAND),
            reads: vec![],
        };
        assert!(job.acquire(&mut src, Action::New, false, &m).is_err());
        let mut job = Snapshot::open(&plan, &m)?;
        assert_eq!(job.status().completed, BAND);
        assert_eq!(job.status().missing, 65536);
        assert!(Arc::new(job.clone()).stream().is_err());
        let missing = temp.path().join("未读.csv");
        job.csv(&missing, &m)?;
        let msg = fs::read_to_string(missing)?;
        assert!(msg.contains("未读取") && msg.contains("已补零"));
        src.reads.clear();
        src.offline = None;
        let s = job.acquire(&mut src, Action::Continue, true, &m)?;
        assert!(s.complete && s.missing == 65536 && s.newly_read == len - BAND);
        assert!(src.reads.iter().all(|&(pos, _)| pos >= start + BAND));
        assert_eq!(src.reads[0].0, start + BAND + 3 * PAGE);
        let before = Arc::new(job.clone());
        let mut reader = before.stream()?;
        assert_eq!(read_at(&mut reader, first_bad - start, 512)?, vec![0; 512]);
        src.reads.clear();
        let s = job.acquire(&mut src, Action::Retry, true, &m)?;
        assert_eq!((s.newly_read, s.recovered, s.missing), (65536, 65024, 512));
        let off = start + (first_bad - start) / 65536 * 65536;
        assert!(
            src.reads
                .iter()
                .all(|(pos, n)| *pos >= off && *pos + *n as u64 <= off + 65536)
        );
        src.bad = None;
        src.reads.clear();
        let s = job.acquire(&mut src, Action::Retry, false, &m)?;
        assert!(s.complete && s.missing == 0 && s.recovered == 512);
        assert_eq!(src.reads, [(first_bad, 512)]);
        // Old generation remains independently readable, new one is exact.
        assert_eq!(
            read_at(&mut before.stream()?, first_bad - start, 512)?,
            vec![0; 512]
        );
        let mut restored = Arc::new(Snapshot::open(&plan, &m)?).stream()?;
        assert_eq!(
            hash_range(&mut restored, 0, len, &m)?,
            hash_range(&mut src.bytes, start, len, &m)?
        );
        for pos in [0, PAGE - 27, BAND - 27, len - 64] {
            assert_eq!(
                read_at(&mut restored, pos, 64)?,
                read_at(&mut src.bytes, start + pos, 64)?
            );
        }
        restored.seek(SeekFrom::End(-8))?;
        assert_eq!(restored.read(&mut [0; 19])?, 8);
        assert_eq!(restored.read(&mut [0; 19])?, 0);
        assert!(restored.seek(SeekFrom::Current(-(len as i64) - 1)).is_err());
        Ok(())
    }
    #[test]
    fn bad_data_and_mismatched_sources_are_rejected() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let m = Meter::default();
        let path = root.join("原盘.img");
        let other = root.join("别的盘.img");
        save(&path, &vec![0x5a; 5 << 20])?;
        save(&other, &vec![0xa5; 5 << 20])?;
        let disk = Media::image(&path, None, None, &m)?;
        let wrong = Media::image(&other, None, None, &m)?;
        let manifest = root.join("救援.srs");
        let range = disk.range(None)?;
        let action = |d: &Media, stage| run(d, range.clone(), &manifest, stage, false, &m);
        assert!(action(&disk, Action::New)?.complete);
        assert!(action(&disk, Action::New).is_err());
        assert!(action(&wrong, Action::Continue).is_err());
        let fake = Span {
            start: 512,
            len: range.len - 512,
        };
        assert!(run(&disk, fake, &manifest, Action::Continue, false, &m).is_err());
        let saved = Media::image(&manifest, None, None, &m)?;
        assert_eq!((saved.bus.as_str(), saved.len), ("SRS", disk.len));
        let job = Snapshot::open(&manifest, &m)?;
        let part = job.root.join(filename(0, 0));
        let mut stream = saved.source.open(&m)?;
        let mut f = OpenOptions::new().write(true).open(&part)?;
        f.write_all(&[0xff])?;
        drop(f);
        assert!(read_at(&mut stream, 0, 1).is_err());
        // The active read handle excludes concurrent writers on Windows.
        assert!(OpenOptions::new().write(true).open(&part).is_err());
        drop(stream);
        assert!(action(&disk, Action::Continue).is_err());
        let mut f = OpenOptions::new().write(true).open(&part)?;
        f.seek(SeekFrom::End(-1))?;
        f.write_all(b"Z")?;
        drop(f);
        assert!(Snapshot::open(&manifest, &m).is_err());
        assert!(fs::read(path)?.iter().all(|b| *b == 0x5a));
        Ok(())
    }

    struct FlakyDisk {
        bytes: Cursor<Vec<u8>>,
        perm_bad: u64,
        transient_bad: u64,
        transient_failures_left: usize,
    }
    impl Seek for FlakyDisk {
        fn seek(&mut self, op: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(op)
        }
    }
    impl Read for FlakyDisk {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let at = self.bytes.position();
            let end = at + b.len() as u64;
            if self.perm_bad >= at && self.perm_bad < end {
                return Err(io::Error::from_raw_os_error(23));
            }
            if self.transient_bad >= at && self.transient_bad < end && self.transient_failures_left > 0
            {
                // Fail large reads and the first single-sector read so Phase 4 retries recover it.
                if b.len() == 512 {
                    self.transient_failures_left -= 1;
                }
                return Err(io::Error::from_raw_os_error(23));
            }
            self.bytes.read(b)
        }
    }

    #[test]
    fn multiphase_rescue_trims_bad_sectors_recovers_transient_and_builds_heatmap() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let plan = temp.path().join("四阶段抢救.srs");
        let m = Meter::default();
        let start = 4096u64;
        let len = 4 * PAGE;
        let mut job = setup(Span { start, len }, &plan)?;
        let data: Vec<u8> = (0..(start + len))
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 5)) & 0xFF) as u8)
            .collect();
        let perm_bad = start + 512 * 1024 + 3 * 512;
        let transient_bad = start + 2 * PAGE + 7 * 512;
        let mut src = FlakyDisk {
            bytes: Cursor::new(data.clone()),
            perm_bad,
            transient_bad,
            transient_failures_left: 2,
        };
        let opt = RescueOptions {
            priority: ReadPriority::MetadataFirst,
            block_size: 256 << 10,
            skip_size: 64 << 10,
            max_skip_size: 256 << 10,
            sector_retries: 4,
            run_all_phases: true,
            heatmap_bins: 64,
        };
        let report = job.acquire_multiphase(&mut src, Action::New, &opt, &m)?;
        assert!(report.stats.complete);
        // Binary trimming must isolate the permanent fault to the exact 512-byte sector,
        // and Phase 4 retries must fully recover the transient fault.
        assert_eq!(report.stats.missing, 512);
        assert_eq!(report.phases.len(), 4);
        assert_eq!(report.heatmap.bins, 64);
        assert_eq!(report.heatmap.bad_bytes, 512);
        assert_eq!(report.heatmap.good_bytes, len - 512);
        assert_eq!(report.heatmap.pending_bytes, 0);
        assert_eq!(report.heatmap.regions.len(), 1);
        assert_eq!(report.heatmap.regions[0].start_byte, perm_bad);
        assert_eq!(report.heatmap.regions[0].len, 512);
        assert_eq!(report.heatmap.regions[0].start_lba, perm_bad / 512);
        assert!(report.heatmap.cells.iter().any(|&c| c == CellHealth::Trimming as u8 || c == CellHealth::Bad as u8));

        // Verify transient bad sector was recovered verbatim and permanent bad sector is zero-filled.
        let mut stream = Arc::new(Snapshot::open(&plan, &m)?).stream()?;
        assert_eq!(
            read_at(&mut stream, transient_bad - start, 512)?,
            data[transient_bad as usize..transient_bad as usize + 512]
        );
        assert_eq!(read_at(&mut stream, perm_bad - start, 512)?, vec![0u8; 512]);
        assert_eq!(
            read_at(&mut stream, perm_bad - start - 512, 512)?,
            data[(perm_bad - 512) as usize..perm_bad as usize]
        );
        assert_eq!(
            read_at(&mut stream, perm_bad - start + 512, 512)?,
            data[(perm_bad + 512) as usize..(perm_bad + 1024) as usize]
        );

        // JSON report export & reload round-trip.
        let json_path = temp.path().join("坏块报告.json");
        let exported = job.export_report_json(&json_path, 64, &m)?;
        let reloaded = Snapshot::load_report_json(&json_path)?;
        assert_eq!(exported.bins, reloaded.bins);
        assert_eq!(exported.cells, reloaded.cells);
        assert_eq!(exported.regions, reloaded.regions);
        Ok(())
    }
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    job: [u8; 16],
    band: u32,
    rev: u8,
    hashes: Vec<String>,
    holes: Vec<(u32, u32)>,
}
#[derive(Clone, Copy, Debug)]
struct Reference {
    rev: u8,
    seal: [u8; 32],
    missing: u64,
}
impl Index {
    fn validate(&self, h: &Header, band: usize, rev: u8) -> Result<u64> {
        ensure!(
            self.job == h.id && self.band == band as u32 && self.rev == rev && rev <= MAX_REV,
            "分段不属于本次救援或编号不一致"
        );
        let len = h.length(band) as u64;
        ensure!(
            self.hashes.len() == len.div_ceil(PAGE) as usize
                && self
                    .hashes
                    .iter()
                    .all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
            "分段校验表不完整"
        );
        let mut end = 0;
        let mut sum = 0;
        for &(at, size) in &self.holes {
            let begin = at as u64;
            end = {
                ensure!(
                    size > 0
                        && at % h.sector == 0
                        && size % h.sector == 0
                        && begin >= end
                        && begin + size as u64 <= len,
                    "读错区间越界或重叠"
                );
                begin + size as u64
            };
            sum += size as u64;
        }
        Ok(sum)
    }
}
fn filename(band: usize, rev: u8) -> String {
    format!("{band:08x}-{rev:02}.srb")
}
fn unlinked_path(p: &Path, directory: bool) -> Result<()> {
    let data = p.symlink_metadata()?;
    ensure!(
        data.file_attributes() & 0x400 == 0
            && if directory {
                data.is_dir()
            } else {
                data.is_file()
            },
        "请使用普通文件及目录，拒绝链接与重解析点"
    );
    Ok(())
}
fn band_meta(root: &Path, h: &Header, i: usize, rev: u8) -> Result<(File, Index, Reference)> {
    let file = root.join(filename(i, rev));
    unlinked_path(root, true)?;
    unlinked_path(&file, false)?;
    let mut f = OpenOptions::new().read(true).share_mode(1).open(file)?;
    let len = f.metadata()?.len();
    let bytes = h.length(i) as u64;
    ensure!(
        len > bytes + FOOT && len <= bytes + FOOT + (2 << 20),
        "第 {} 段长度不符",
        i + 1
    );
    let trailer = read_at(&mut f, len - FOOT, FOOT as usize)?;
    ensure!(&trailer[36..] == PART, "救援数据段格式不符");
    let n = u32::from_le_bytes(trailer[32..36].try_into()?) as u64;
    ensure!(bytes + n + FOOT == len, "救援数据段索引越界");
    let raw = read_at(&mut f, bytes, n as usize)?;
    let seal: [u8; 32] = Sha256::digest(&raw).into();
    ensure!(seal[..] == trailer[..32], "第 {} 段索引校验失败", i + 1);
    let index: Index = serde_json::from_slice(&raw)?;
    let missing = index.validate(h, i, rev)?;
    Ok((f, index, Reference { rev, seal, missing }))
}
fn verify_data(buf: &[u8], ix: &Index) -> Result<()> {
    ensure!(
        buf.len().div_ceil(PAGE as usize) == ix.hashes.len(),
        "分段大小不符"
    );
    for (chunk, hash) in buf.chunks(PAGE as usize).zip(&ix.hashes) {
        ensure!(
            &hex(&Sha256::digest(chunk)) == hash,
            "第 {} 段内容校验失败",
            ix.band + 1
        );
    }
    for &(offset, size) in &ix.holes {
        ensure!(
            buf[offset as usize..(offset + size) as usize]
                .iter()
                .all(|b| *b == 0),
            "标记为缺失的数据区未补零"
        );
    }
    Ok(())
}
fn commit(
    root: &Path,
    h: &Header,
    band: usize,
    rev: u8,
    buf: &[u8],
    holes: Vec<(u32, u32)>,
    m: &Meter,
) -> Result<Reference> {
    let index = Index {
        job: h.id,
        band: band as u32,
        rev,
        holes,
        hashes: buf
            .chunks(PAGE as usize)
            .map(|data| hex(&Sha256::digest(data)))
            .collect(),
    };
    let missing = index.validate(h, band, rev)?;
    ensure!(buf.len() == h.length(band), "待写入长度不一致");
    let raw = serde_json::to_vec(&index)?;
    ensure!(raw.len() <= 2 << 20, "分段索引过大");
    let seal: [u8; 32] = Sha256::digest(&raw).into();
    unlinked_path(root, true)?;
    new_file(&root.join(filename(band, rev)), |f| {
        f.write_all(buf)?;
        f.write_all(&raw)?;
        f.write_all(&seal)?;
        f.write_all(&(raw.len() as u32).to_le_bytes())?;
        f.write_all(PART)?;
        f.sync_all()?;
        f.rewind()?;
        let mut data = vec![0; PAGE as usize];
        for chunk in buf.chunks(PAGE as usize) {
            m.check()?;
            f.read_exact(&mut data[..chunk.len()])?;
            ensure!(
                &data[..chunk.len()] == chunk,
                "第 {} 段回读不一致",
                band + 1
            );
        }
        let mut tail = Vec::new();
        f.read_to_end(&mut tail)?;
        ensure!(
            tail.len() == raw.len() + FOOT as usize
                && tail.starts_with(&raw)
                && tail[raw.len()..raw.len() + 32] == seal
                && tail[raw.len() + 32..raw.len() + 36] == (raw.len() as u32).to_le_bytes()
                && tail.ends_with(PART),
            "分段索引回读不一致"
        );
        Ok(())
    })?;
    Ok(Reference { rev, seal, missing })
}
#[derive(Clone)]
pub struct Snapshot {
    root: PathBuf,
    h: Header,
    bands: Vec<Option<Reference>>,
}
impl std::fmt::Debug for Snapshot {
    fn fmt(&self, t: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        t.debug_struct("Rescue")
            .field("job", &self.h.id)
            .field("count", &self.bands.len())
            .finish()
    }
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Stats {
    pub total: u64,
    pub sector: u32,
    pub start: u64,
    pub completed: u64,
    pub missing: u64,
    pub segments: usize,
    pub ready: usize,
    pub complete: bool,
    pub newly_read: u64,
    pub recovered: u64,
}
impl Stats {
    pub fn describe(&self) -> String {
        let status = if !self.complete {
            "尚有未读取的分段"
        } else if self.missing > 0 {
            "已完成首次读取，缺失区域补零"
        } else {
            "全部分段已完成"
        };
        format!(
            "{status}  ·  {}/{} 段  ·  已保存 {}  ·  读错 {}  ·  本轮补回 {}",
            self.ready,
            self.segments,
            bytes(self.completed),
            bytes(self.missing),
            bytes(self.recovered)
        )
    }
}
impl Snapshot {
    fn discover(path: &Path, h: Header, m: &Meter) -> Result<Self> {
        let dir = h.directory(path)?;
        unlinked_path(&dir, true)?;
        let root = dir.canonicalize()?;
        let mut revisions = vec![0u8; h.count()];
        m.begin("读取断点与分段索引", h.count() as u64, false);
        for item in fs::read_dir(&root)? {
            m.check()?;
            let name = item?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("分段名称无效"))?;
            if name.starts_with(".strata-") && name.ends_with(".part") {
                continue;
            }
            ensure!(
                name.is_ascii() && name.len() == 15 && name.ends_with(".srb"),
                "分段目录中存在其他文件"
            );
            let band = usize::from_str_radix(&name[..8], 16)?;
            let rev = name[9..11].parse::<u8>()?;
            ensure!(
                band < h.count() && rev <= MAX_REV && name == filename(band, rev),
                "分段文件名越界"
            );
            revisions[band] |= 1u8 << rev;
        }
        let mut bands = Vec::with_capacity(h.count());
        for (i, mask) in revisions.into_iter().enumerate() {
            m.check()?;
            ensure!(mask & (mask + 1) == 0, "第 {} 段缺少先前的记录", i + 1);
            bands.push(if mask == 0 {
                None
            } else {
                Some(band_meta(&root, &h, i, mask.count_ones() as u8 - 1)?.2)
            });
            m.progress((i + 1) as u64, h.count() as u64);
        }
        Ok(Self { root, h, bands })
    }
    pub fn open(path: &Path, m: &Meter) -> Result<Self> {
        let p = path.canonicalize()?;
        let h = Header::decode(&mut regular(&p)?)?;
        Self::discover(&p, h, m)
    }
    pub fn status(&self) -> Stats {
        let mut status = Stats {
            total: self.h.span.len,
            sector: self.h.sector,
            start: self.h.span.start,
            ready: 0,
            segments: self.bands.len(),
            completed: 0,
            missing: 0,
            newly_read: 0,
            recovered: 0,
            complete: false,
        };
        for (i, b) in self.bands.iter().enumerate() {
            if let Some(r) = b {
                status.missing += r.missing;
                status.ready += 1;
                status.completed += self.h.length(i) as u64;
            }
        }
        status.complete = status.ready == status.segments;
        status
    }
    fn checked_index(&self, i: usize) -> Result<(File, Index)> {
        let reference = self.bands[i].context("分段尚未完成")?;
        let (file, index, r) = band_meta(&self.root, &self.h, i, reference.rev)?;
        ensure!(reference.seal == r.seal, "分段自上次读取后已变化");
        Ok((file, index))
    }
    pub fn csv(&self, dest: &Path, m: &Meter) -> Result<()> {
        ensure!(
            check_dest(dest)?.parent() != Some(self.root.as_path()),
            "请将报告保存在分段目录之外"
        );
        new_file(dest, |f| {
            writeln!(
                f,
                "\u{feff}状态,来源起始字节,长度,来源起始 LBA,来源终止 LBA,镜像内偏移"
            )?;
            let s = self.h.sector as u64;
            for (i, part) in self.bands.iter().enumerate() {
                m.check()?;
                let mut row = |state: &str, off: u64, len: u64| -> Result<()> {
                    let rel = i as u64 * BAND + off;
                    let at = self.h.span.start + rel;
                    writeln!(
                        f,
                        "{state},{at},{len},{},{},{rel}",
                        at / s,
                        (at + len - 1) / s
                    )?;
                    Ok(())
                };
                match part {
                    None => row("未读取", 0, self.h.length(i) as u64)?,
                    Some(reference) if reference.missing != 0 => {
                        for (at, n) in self.checked_index(i)?.1.holes {
                            row("已补零", at as u64, n as u64)?;
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    }
    pub fn stream(self: &Arc<Self>) -> Result<Reader> {
        ensure!(
            self.bands.iter().all(Option::is_some),
            "救援镜像缺少分段，请先在“断点克隆”中继续未完成的读取"
        );
        Ok(Box::new(Stream {
            source: self.clone(),
            at: 0,
            active: None,
            pages: VecDeque::new(),
        }))
    }
}

struct Stream {
    source: Arc<Snapshot>,
    at: u64,
    active: Option<(usize, File, Index)>,
    pages: VecDeque<(u64, Vec<u8>)>,
}
impl Stream {
    fn page(&mut self, page: u64) -> io::Result<&[u8]> {
        if let Some(idx) = self.pages.iter().position(|b| b.0 == page) {
            return Ok(&self.pages[idx].1);
        }
        let band = (page / (BAND / PAGE)) as usize;
        let inner = page % (BAND / PAGE);
        if self.active.as_ref().is_none_or(|(i, ..)| *i != band) {
            let (file, ix) = self.source.checked_index(band).map_err(invalid)?;
            self.active = Some((band, file, ix));
        }
        let (_, f, ix) = self.active.as_mut().unwrap();
        let count = (self.source.h.span.len - page * PAGE).min(PAGE) as usize;
        let mut data = vec![0u8; count];
        f.seek(SeekFrom::Start(inner * PAGE))?;
        f.read_exact(&mut data)?;
        if hex(&Sha256::digest(&data)) != ix.hashes[inner as usize] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "救援数据页校验失败",
            ));
        }
        if self.pages.len() == 8 {
            self.pages.pop_front();
        }
        self.pages.push_back((page, data));
        Ok(&self.pages.back().unwrap().1)
    }
}
fn invalid(error: anyhow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.at >= self.source.h.span.len {
            return Ok(0);
        }
        let offset = (self.at % PAGE) as usize;
        let bytes = self.page(self.at / PAGE)?;
        let n = buf.len().min(bytes.len() - offset);
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        self.at += n as u64;
        Ok(n)
    }
}
impl Seek for Stream {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let next = match to {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(diff) => self.source.h.span.len.checked_add_signed(diff),
            SeekFrom::Current(diff) => self.at.checked_add_signed(diff),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        self.at = next;
        Ok(next)
    }
}
fn source_id(id: [u8; 16], source: &Source, total: u64, input: &mut Reader) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(id);
    if let Source::Physical(p) = source {
        // Do not probe additional sectors on an unstable device. Bind the
        // checkpoint to a re-read hardware identity, never to PhysicalDriveN.
        hash.update(p.recovery_identity()?.as_bytes());
    } else {
        hash.update(format!("{source:?}").as_bytes());
        hash.update(fingerprint(input, total)?.as_bytes());
    }
    Ok(hex(&hash.finalize()))
}
pub fn recognized(f: &mut File) -> Result<bool> {
    Ok(f.metadata()?.len() >= 8 && read_at(f, 0, 8)? == MAGIC)
}

pub fn run(
    media: &Media,
    span: Span,
    path: &Path,
    action: Action,
    reverse: bool,
    m: &Meter,
) -> Result<Stats> {
    m.check()?;
    let p = if action == Action::New {
        check_dest(path)?
    } else {
        unlinked_path(path, false)?;
        path.canonicalize()?
    };
    media.source.protect(&p)?;
    let mut r = media.source.open(m)?;
    let identity = |id, reader: &mut Reader| source_id(id, &media.source, media.len, reader);
    if action == Action::New {
        let id = *Uuid::new_v4().as_bytes();
        let h = Header {
            id,
            identity: identity(id, &mut r)?,
            total: media.len,
            sector: media.sector,
            span: span.clone(),
        };
        let data = h.encode()?;
        let folder = h.directory(&p)?;
        fs::create_dir(&folder)?;
        if let Err(e) = save(&p, &data) {
            // Remove only our empty directory. Never recursively remove data.
            let _ = fs::remove_dir(&folder);
            return Err(e);
        }
    }
    let mut lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&p)
        .context("记录可能正在使用，请关闭另一项任务")?;
    let h = Header::decode(&mut lock)?;
    ensure!(
        media.len == h.total
            && media.sector == h.sector
            && span.start == h.span.start
            && span.len == h.span.len,
        "克隆范围不符，请核对来源、分区与相对扇区"
    );
    if action != Action::New {
        ensure!(
            identity(h.id, &mut r)? == h.identity,
            "原始来源标识已变化，另建一项救援任务"
        );
    }
    let mut job = Snapshot::discover(&p, h, m)?;
    media.source.protect(&job.root.join("segment"))?;
    let result = job.acquire(&mut r, action, reverse, m);
    drop(lock);
    result
}

impl Snapshot {
    fn acquire<R: Read + Seek>(
        &mut self,
        input: &mut R,
        stage: Action,
        reverse: bool,
        m: &Meter,
    ) -> Result<Stats> {
        let initial = self.status();
        let retry = stage == Action::Retry;
        if retry {
            ensure!(initial.complete, "请先完成未读分段，再单独重试读错区域");
            if initial.missing == 0 {
                return Ok(initial);
            }
        }
        let mut buf = vec![0u8; BAND.min(initial.total) as usize];
        if stage == Action::Continue {
            m.begin("核对已保存分段 · 仅读取目标", initial.completed, true);
            let mut done = 0;
            for i in 0..self.bands.len() {
                m.check()?;
                if self.bands[i].is_some() {
                    let (mut file, index) = self.checked_index(i)?;
                    let data = &mut buf[..self.h.length(i)];
                    file.rewind()?;
                    file.read_exact(data)?;
                    verify_data(data, &index)?;
                    done += data.len() as u64;
                    m.progress(done, initial.completed);
                }
            }
        }
        let mut newly_read = 0u64;
        let goal = if retry {
            initial.missing
        } else {
            initial.total - initial.completed
        };
        m.begin(
            if retry {
                "重读缺失范围 · 保留原分段"
            } else {
                "分段克隆 · 已回读的部分可续传"
            },
            goal,
            true,
        );
        for step in 0..self.bands.len() {
            m.check()?;
            let i = if reverse {
                self.bands.len() - step - 1
            } else {
                step
            };
            let at = self.h.span.start + i as u64 * BAND;
            let bytes = &mut buf[..self.h.length(i)];
            let (rev, work, previous) = match self.bands[i] {
                Some(reference) if retry && reference.missing > 0 => {
                    ensure!(
                        reference.rev < MAX_REV,
                        "第 {} 段达到 {} 个修订版本，请保留当前结果",
                        i + 1,
                        MAX_REV
                    );
                    let (mut file, index) = self.checked_index(i)?;
                    file.rewind()?;
                    file.read_exact(bytes)?;
                    verify_data(bytes, &index)?;
                    (reference.rev + 1, index.holes, reference.missing)
                }
                Some(_) => continue,
                None if retry => bail!("发现未完成的分段"),
                None => (0, vec![(0, bytes.len() as u32)], 0),
            };
            let mut errors = Vec::new();
            let opt = scan::Options {
                skip: true,
                verify: false,
                sector: if retry { self.h.sector } else { 65536 },
                ..Default::default()
            };
            let mut tasks = Vec::new();
            for (pos, len) in work {
                let mut start = pos as usize;
                let end = start + len as usize;
                while start < end {
                    let limit = (start + PAGE as usize).min(end);
                    tasks.push((start, limit));
                    start = limit;
                }
            }
            if reverse {
                tasks.reverse();
            }
            for (first, last) in tasks {
                m.check()?;
                let mut report = scan::Report::default();
                scan::salvage(
                    input,
                    at + first as u64,
                    &mut bytes[first..last],
                    &opt,
                    m,
                    &mut report,
                    0,
                )
                .with_context(|| format!("第 {} 段中断，已完成的分段保留在目标目录", i + 1))?;
                ensure!(!report.overflow, "读错区间过多，停止并保留已完成的分段");
                for entry in report.failures {
                    errors.push(((entry.start - at) as u32, entry.len as u32));
                }
                newly_read += (last - first) as u64;
                m.progress(newly_read, goal);
            }
            errors.sort_unstable();
            let mut holes: Vec<(u32, u32)> = Vec::new();
            for (off, size) in errors {
                if let Some(last) = holes.last_mut()
                    && last.0 + last.1 == off
                {
                    last.1 += size;
                } else {
                    holes.push((off, size))
                }
            }
            if retry && holes.iter().map(|s| s.1 as u64).sum::<u64>() >= previous {
                continue;
            }
            m.check()?;
            self.bands[i] = Some(commit(&self.root, &self.h, i, rev, bytes, holes, m)?);
        }
        let mut status = self.status();
        status.newly_read = newly_read;
        status.recovered = initial.missing.saturating_sub(status.missing);
        m.check()?;
        Ok(status)
    }

    /// Build a structured bad-block heatmap and error region map from the current
    /// snapshot state (also callable offline after reopening an `.srs` manifest).
    pub fn heatmap(&self, bins: usize) -> Result<Heatmap> {
        self.heatmap_with_slow(bins, &[])
    }

    fn heatmap_with_slow(&self, bins: usize, slow_ranges: &[(u64, u64)]) -> Result<Heatmap> {
        let total = self.h.span.len;
        let sector = self.h.sector;
        let s = sector as u64;
        let bins = bins.clamp(16, 4096).min(total.div_ceil(s).max(1) as usize);
        let bin_bytes = total.div_ceil(bins as u64).max(1);
        let mut good_per_bin = vec![0u64; bins];
        let mut bad_per_bin = vec![0u64; bins];
        let mut pending_per_bin = vec![0u64; bins];
        let mut slow_flag = vec![false; bins];
        let mut regions = Vec::new();
        let mut good_bytes = 0u64;
        let mut bad_bytes = 0u64;
        let mut pending_bytes = 0u64;

        let accumulate = |arr: &mut [u64], start: u64, len: u64| {
            let end = (start + len).min(total);
            let mut pos = start;
            while pos < end {
                let idx = ((pos as u128 * bins as u128) / total as u128) as usize;
                let idx = idx.min(bins - 1);
                let next_boundary =
                    (((idx + 1) as u128 * total as u128).div_ceil(bins as u128)) as u64;
                let to = next_boundary.min(end).max(pos + 1).min(end);
                arr[idx] += to - pos;
                pos = to;
            }
        };

        for (i, part) in self.bands.iter().enumerate() {
            let band_rel = i as u64 * BAND;
            let band_len = self.h.length(i) as u64;
            match part {
                None => {
                    pending_bytes += band_len;
                    accumulate(&mut pending_per_bin, band_rel, band_len);
                    let start_byte = self.h.span.start + band_rel;
                    if regions.len() < 20_000 {
                        regions.push(ErrorRegion {
                            start_byte,
                            len: band_len,
                            start_lba: start_byte / s,
                            end_lba: (start_byte + band_len - 1) / s,
                            status: "未读取".into(),
                            retry_attempts: 0,
                        });
                    }
                }
                Some(reference) => {
                    if reference.missing == 0 {
                        good_bytes += band_len;
                        accumulate(&mut good_per_bin, band_rel, band_len);
                    } else {
                        let (_, ix) = self.checked_index(i)?;
                        let mut cursor = 0u64;
                        for &(hole_off, hole_len) in &ix.holes {
                            let h_start = hole_off as u64;
                            let h_len = hole_len as u64;
                            if h_start > cursor {
                                let g = h_start - cursor;
                                good_bytes += g;
                                accumulate(&mut good_per_bin, band_rel + cursor, g);
                            }
                            bad_bytes += h_len;
                            accumulate(&mut bad_per_bin, band_rel + h_start, h_len);
                            let start_byte = self.h.span.start + band_rel + h_start;
                            if regions.len() < 20_000 {
                                regions.push(ErrorRegion {
                                    start_byte,
                                    len: h_len,
                                    start_lba: start_byte / s,
                                    end_lba: (start_byte + h_len - 1) / s,
                                    status: "已补零".into(),
                                    retry_attempts: reference.rev,
                                });
                            }
                            cursor = h_start + h_len;
                        }
                        if cursor < band_len {
                            let g = band_len - cursor;
                            good_bytes += g;
                            accumulate(&mut good_per_bin, band_rel + cursor, g);
                        }
                    }
                }
            }
        }

        for &(rel_start, len) in slow_ranges {
            let end = (rel_start + len).min(total);
            let mut pos = rel_start;
            while pos < end {
                let idx = ((pos as u128 * bins as u128) / total as u128) as usize;
                slow_flag[idx.min(bins - 1)] = true;
                pos = pos.saturating_add(bin_bytes);
            }
        }

        let mut cells = Vec::with_capacity(bins);
        let mut bad_ratio = Vec::with_capacity(bins);
        for i in 0..bins {
            let width = good_per_bin[i] + bad_per_bin[i] + pending_per_bin[i];
            let ratio = if width == 0 {
                0.0
            } else {
                bad_per_bin[i] as f32 / width as f32
            };
            bad_ratio.push(ratio);
            let health = if bad_per_bin[i] > 0 {
                if ratio >= 0.5 || good_per_bin[i] == 0 {
                    CellHealth::Bad
                } else {
                    CellHealth::Trimming
                }
            } else if pending_per_bin[i] > 0 {
                CellHealth::Pending
            } else if slow_flag[i] {
                CellHealth::Slow
            } else {
                CellHealth::Healthy
            };
            cells.push(health as u8);
        }

        Ok(Heatmap {
            total_bytes: total,
            sector_size: sector,
            bins,
            bin_bytes,
            cells,
            bad_ratio,
            good_bytes,
            bad_bytes,
            pending_bytes,
            regions,
        })
    }

    /// Export structured JSON bad-block heatmap and error regions (for persistence & 2.15 reset workflow).
    pub fn export_report_json(&self, dest: &Path, bins: usize, m: &Meter) -> Result<Heatmap> {
        ensure!(
            check_dest(dest)?.parent() != Some(self.root.as_path()),
            "请将报告保存在分段目录之外"
        );
        m.check()?;
        let map = self.heatmap(bins)?;
        let encoded = serde_json::to_vec_pretty(&map)?;
        save(dest, &encoded)?;
        Ok(map)
    }

    /// Load a previously exported JSON bad-block heatmap report.
    pub fn load_report_json(path: &Path) -> Result<Heatmap> {
        let raw = read_limited(path, 32 << 20)?;
        let map: Heatmap = serde_json::from_slice(&raw).context("坏块报告 JSON 格式无效")?;
        ensure!(
            map.bins == map.cells.len() && map.bins == map.bad_ratio.len(),
            "坏块报告分格长度不一致"
        );
        Ok(map)
    }

    fn acquire_multiphase<R: Read + Seek>(
        &mut self,
        input: &mut R,
        stage: Action,
        opt: &RescueOptions,
        m: &Meter,
    ) -> Result<RescueReport> {
        let sector = self.h.sector as usize;
        let block_size = opt
            .block_size
            .clamp(sector, 4 << 20)
            / sector
            * sector;
        let skip_size = opt.skip_size.clamp(sector, block_size) / sector * sector;
        let max_skip = opt.max_skip_size.clamp(skip_size, 4 << 20) / sector * sector;
        let retries = opt.sector_retries.clamp(1, 8);
        let initial = self.status();
        let retry = stage == Action::Retry;
        if retry {
            ensure!(initial.complete, "请先完成未读分段，再单独重试读错区域");
            if initial.missing == 0 {
                let heatmap = self.heatmap(opt.heatmap_bins)?;
                return Ok(RescueReport {
                    stats: initial,
                    current_phase: RescuePhase::Completed,
                    priority: opt.priority,
                    phases: Vec::new(),
                    heatmap,
                    elapsed_secs: 0.0,
                    speed_mib_s: 0.0,
                    eta_secs: Some(0.0),
                    speed_samples: Vec::new(),
                });
            }
        }

        let mut buf = vec![0u8; BAND.min(initial.total) as usize];
        if stage == Action::Continue {
            m.begin("核对已保存分段 · 仅读取目标", initial.completed, true);
            let mut done = 0;
            for i in 0..self.bands.len() {
                m.check()?;
                if self.bands[i].is_some() {
                    let (mut file, index) = self.checked_index(i)?;
                    let data = &mut buf[..self.h.length(i)];
                    file.rewind()?;
                    file.read_exact(data)?;
                    verify_data(data, &index)?;
                    done += data.len() as u64;
                    m.progress(done, initial.completed);
                }
            }
        }

        let band_order = schedule_bands(&self.bands, opt.priority);
        let goal = if retry {
            initial.missing
        } else {
            initial.total - initial.completed
        };
        let started = Instant::now();
        let mut last_sample = Instant::now();
        let mut last_bytes = 0u64;
        let mut speed_samples = Vec::new();
        let mut newly_read = 0u64;
        let mut slow_ranges: Vec<(u64, u64)> = Vec::new();

        let mut p1_bytes = 0u64;
        let mut p1_time = 0.0f64;
        let mut p2_bytes = 0u64;
        let mut p2_recovered = 0u64;
        let mut p2_time = 0.0f64;
        let mut p3_bytes = 0u64;
        let mut p3_recovered = 0u64;
        let mut p3_time = 0.0f64;
        let mut p4_bytes = 0u64;
        let mut p4_recovered = 0u64;
        let mut p4_time = 0.0f64;

        let mut sample_speed = |m: &Meter, done: u64, phase: RescuePhase| {
            let dt = last_sample.elapsed().as_secs_f64();
            if dt >= 0.25 || done >= goal {
                let delta = done.saturating_sub(last_bytes);
                let spd = (delta as f64 / dt.max(1e-6) / 1_048_576.0) as f32;
                if speed_samples.len() < 256 {
                    speed_samples.push(spd);
                }
                m.sample(spd);
                let elapsed = started.elapsed().as_secs_f64().max(1e-6);
                let avg_bps = done as f64 / elapsed;
                let eta_text = if avg_bps > 1.0 && goal > done {
                    format!("ETA {:.0}s", (goal - done) as f64 / avg_bps)
                } else {
                    "即将完成".into()
                };
                m.begin(
                    format!("{} · {:.1} MiB/s · {eta_text}", phase.label(), avg_bps / 1_048_576.0),
                    goal,
                    true,
                );
                m.progress(done, goal);
                last_sample = Instant::now();
                last_bytes = done;
            } else {
                m.progress(done, goal);
            }
        };

        m.begin(RescuePhase::CopyForward.label(), goal, true);
        let mut current_phase = RescuePhase::CopyForward;

        for i in band_order {
            m.check()?;
            let at = self.h.span.start + i as u64 * BAND;
            let band_rel = i as u64 * BAND;
            let bytes = &mut buf[..self.h.length(i)];
            let (rev, work, previous) = match self.bands[i] {
                Some(reference) if retry && reference.missing > 0 => {
                    ensure!(
                        reference.rev < MAX_REV,
                        "第 {} 段达到 {} 个修订版本，请保留当前结果",
                        i + 1,
                        MAX_REV
                    );
                    let (mut file, index) = self.checked_index(i)?;
                    file.rewind()?;
                    file.read_exact(bytes)?;
                    verify_data(bytes, &index)?;
                    (reference.rev + 1, index.holes, reference.missing)
                }
                Some(_) => continue,
                None if retry => bail!("发现未完成的分段"),
                None => (0, vec![(0, bytes.len() as u32)], 0),
            };

            let mut untrimmed: Vec<(usize, usize)> = Vec::new();
            let mut bad_sectors: Vec<(usize, usize)> = Vec::new();

            if !retry {
                // Phase 1: Forward fast copy with adaptive skip backoff on media errors.
                current_phase = RescuePhase::CopyForward;
                let t1 = Instant::now();
                for &(w_off, w_len) in &work {
                    let mut pos = w_off as usize;
                    let end = pos + w_len as usize;
                    let mut current_skip = skip_size;
                    while pos < end {
                        m.check()?;
                        let n = (end - pos).min(block_size);
                        match read_exact_checked(input, at + pos as u64, &mut bytes[pos..pos + n]) {
                            Ok(()) => {
                                p1_bytes += n as u64;
                                newly_read += n as u64;
                                current_skip = skip_size;
                                pos += n;
                                sample_speed(m, newly_read, current_phase);
                            }
                            Err(e) if is_media_error(&e) => {
                                // Zero and mark this chunk + adaptive skip zone as untrimmed.
                                let skip_len = n.max(current_skip).min(end - pos);
                                bytes[pos..pos + skip_len].fill(0);
                                untrimmed.push((pos, skip_len));
                                pos += skip_len;
                                current_skip = (current_skip.saturating_mul(2)).min(max_skip);
                            }
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!(
                                        "第 {} 段在阶段 1 中断，已完成的分段保留在目标目录",
                                        i + 1
                                    )
                                });
                            }
                        }
                    }
                }
                p1_time += t1.elapsed().as_secs_f64();
            } else {
                // Retry mode starts directly from existing holes into Phase 2/3/4.
                for &(w_off, w_len) in &work {
                    untrimmed.push((w_off as usize, w_len as usize));
                }
            }

            if opt.run_all_phases || retry {
                // Phase 2: Reverse edge rescue from the tail of each untrimmed bad region.
                if !untrimmed.is_empty() {
                    current_phase = RescuePhase::CopyReverse;
                    let t2 = Instant::now();
                    let rev_step = skip_size.min(65536).max(sector);
                    let mut narrowed = Vec::new();
                    for (start, len) in untrimmed {
                        m.check()?;
                        let mut end = start + len;
                        while end > start {
                            let step = (end - start).min(rev_step);
                            let probe = end - step;
                            match read_exact_checked(
                                input,
                                at + probe as u64,
                                &mut bytes[probe..end],
                            ) {
                                Ok(()) => {
                                    p2_bytes += step as u64;
                                    p2_recovered += step as u64;
                                    if retry {
                                        newly_read += step as u64;
                                    }
                                    end = probe;
                                    sample_speed(m, newly_read, current_phase);
                                }
                                Err(e) if is_media_error(&e) => {
                                    bytes[probe..end].fill(0);
                                    break;
                                }
                                Err(e) => {
                                    return Err(e).with_context(|| {
                                        format!(
                                            "第 {} 段在阶段 2 中断，已完成的分段保留在目标目录",
                                            i + 1
                                        )
                                    });
                                }
                            }
                        }
                        if end > start {
                            narrowed.push((start, end - start));
                        }
                    }
                    p2_time += t2.elapsed().as_secs_f64();

                    // Phase 3: Binary split trimming down to sector granularity.
                    if !narrowed.is_empty() {
                        current_phase = RescuePhase::TrimSplit;
                        let t3 = Instant::now();
                        for (start, len) in narrowed {
                            trim_binary(
                                input,
                                at,
                                bytes,
                                start,
                                len,
                                sector,
                                m,
                                &mut bad_sectors,
                                &mut p3_bytes,
                                &mut p3_recovered,
                                0,
                            )
                            .with_context(|| {
                                format!(
                                    "第 {} 段在阶段 3 中断，已完成的分段保留在目标目录",
                                    i + 1
                                )
                            })?;
                        }
                        if retry {
                            newly_read += p3_recovered;
                        }
                        sample_speed(m, newly_read, current_phase);
                        p3_time += t3.elapsed().as_secs_f64();
                    }
                }

                // Phase 4: Multi-pass sector-level scrape & alternating-direction retries.
                if !bad_sectors.is_empty() {
                    current_phase = RescuePhase::ScrapeRetry;
                    let t4 = Instant::now();
                    let mut remaining = bad_sectors;
                    for pass in 0..retries {
                        if remaining.is_empty() {
                            break;
                        }
                        let mut next_round = Vec::new();
                        let iter_order: Vec<(usize, usize)> = if pass % 2 == 1 {
                            remaining.into_iter().rev().collect()
                        } else {
                            remaining
                        };
                        for (pos, len) in iter_order {
                            let mut cur = pos;
                            let end = pos + len;
                            while cur < end {
                                m.check()?;
                                let n = (end - cur).min(sector);
                                p4_bytes += n as u64;
                                match read_exact_checked(
                                    input,
                                    at + cur as u64,
                                    &mut bytes[cur..cur + n],
                                ) {
                                    Ok(()) => {
                                        p4_recovered += n as u64;
                                        slow_ranges.push((band_rel + cur as u64, n as u64));
                                    }
                                    Err(e) if is_media_error(&e) => {
                                        bytes[cur..cur + n].fill(0);
                                        next_round.push((cur, n));
                                    }
                                    Err(e) => {
                                        return Err(e).with_context(|| {
                                            format!(
                                                "第 {} 段在阶段 4 中断，已完成的分段保留在目标目录",
                                                i + 1
                                            )
                                        });
                                    }
                                }
                                cur += n;
                            }
                        }
                        remaining = next_round;
                    }
                    bad_sectors = remaining;
                    p4_time += t4.elapsed().as_secs_f64();
                }
            } else {
                // Single-phase mode: preserve untrimmed regions as holes for later retry.
                bad_sectors = untrimmed;
            }

            let holes = coalesce_holes(bad_sectors);
            let remaining_missing: u64 = holes.iter().map(|s| s.1 as u64).sum();
            if retry && remaining_missing >= previous {
                continue;
            }
            m.check()?;
            self.bands[i] = Some(commit(&self.root, &self.h, i, rev, bytes, holes, m)?);
        }

        let mut status = self.status();
        status.newly_read = newly_read;
        status.recovered = initial.missing.saturating_sub(status.missing);
        let elapsed_secs = started.elapsed().as_secs_f64();
        let speed_mib_s = if elapsed_secs > 1e-6 {
            (newly_read + p2_recovered + p3_recovered + p4_recovered) as f64
                / 1_048_576.0
                / elapsed_secs
        } else {
            0.0
        };
        let heatmap = self.heatmap_with_slow(opt.heatmap_bins, &slow_ranges)?;
        let bad_after = heatmap.regions.len();

        let mut phases = Vec::new();
        if p1_bytes > 0 || !retry {
            phases.push(PhaseStats {
                phase: RescuePhase::CopyForward,
                label: RescuePhase::CopyForward.label().into(),
                bytes_processed: p1_bytes,
                bytes_recovered: p1_bytes,
                bad_regions_after: bad_after,
                elapsed_secs: p1_time,
                avg_mib_s: if p1_time > 1e-6 {
                    p1_bytes as f64 / 1_048_576.0 / p1_time
                } else {
                    0.0
                },
            });
        }
        if opt.run_all_phases || retry {
            phases.push(PhaseStats {
                phase: RescuePhase::CopyReverse,
                label: RescuePhase::CopyReverse.label().into(),
                bytes_processed: p2_bytes,
                bytes_recovered: p2_recovered,
                bad_regions_after: bad_after,
                elapsed_secs: p2_time,
                avg_mib_s: if p2_time > 1e-6 {
                    p2_bytes as f64 / 1_048_576.0 / p2_time
                } else {
                    0.0
                },
            });
            phases.push(PhaseStats {
                phase: RescuePhase::TrimSplit,
                label: RescuePhase::TrimSplit.label().into(),
                bytes_processed: p3_bytes,
                bytes_recovered: p3_recovered,
                bad_regions_after: bad_after,
                elapsed_secs: p3_time,
                avg_mib_s: if p3_time > 1e-6 {
                    p3_bytes as f64 / 1_048_576.0 / p3_time
                } else {
                    0.0
                },
            });
            phases.push(PhaseStats {
                phase: RescuePhase::ScrapeRetry,
                label: RescuePhase::ScrapeRetry.label().into(),
                bytes_processed: p4_bytes,
                bytes_recovered: p4_recovered,
                bad_regions_after: bad_after,
                elapsed_secs: p4_time,
                avg_mib_s: if p4_time > 1e-6 {
                    p4_bytes as f64 / 1_048_576.0 / p4_time
                } else {
                    0.0
                },
            });
        }
        let final_phase = if status.complete && status.missing == 0 {
            RescuePhase::Completed
        } else {
            current_phase
        };
        m.check()?;
        Ok(RescueReport {
            stats: status,
            current_phase: final_phase,
            priority: opt.priority,
            phases,
            heatmap,
            elapsed_secs,
            speed_mib_s,
            eta_secs: Some(0.0),
            speed_samples,
        })
    }
}

fn read_exact_checked<R: Read + Seek>(r: &mut R, at: u64, buf: &mut [u8]) -> io::Result<()> {
    r.seek(SeekFrom::Start(at))?;
    r.read_exact(buf)
}

fn is_media_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Other
            | io::ErrorKind::InvalidData
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
    ) || matches!(
        error.raw_os_error(),
        Some(23 | 27 | 30 | 1117 | 121 | 483 | 1392 | 1393 | 323)
    )
}

fn schedule_bands(bands: &[Option<Reference>], priority: ReadPriority) -> Vec<usize> {
    let n = bands.len();
    match priority {
        ReadPriority::Sequential => (0..n).collect(),
        ReadPriority::Reverse => (0..n).rev().collect(),
        ReadPriority::MetadataFirst => {
            let mut order = Vec::with_capacity(n);
            if n > 0 {
                order.push(0);
            }
            if n > 1 {
                order.push(n - 1);
            }
            for i in 1..n.saturating_sub(1) {
                order.push(i);
            }
            order
        }
        ReadPriority::EdgeFirst => {
            let mut with_missing = Vec::new();
            let mut rest = Vec::new();
            for (i, b) in bands.iter().enumerate() {
                if b.is_some_and(|r| r.missing > 0) {
                    with_missing.push(i);
                } else {
                    rest.push(i);
                }
            }
            with_missing.extend(rest);
            with_missing
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn trim_binary<R: Read + Seek>(
    input: &mut R,
    band_start: u64,
    bytes: &mut [u8],
    offset: usize,
    len: usize,
    sector: usize,
    m: &Meter,
    bad_sectors: &mut Vec<(usize, usize)>,
    bytes_processed: &mut u64,
    bytes_recovered: &mut u64,
    depth: usize,
) -> Result<()> {
    m.check()?;
    *bytes_processed += len as u64;
    match read_exact_checked(
        input,
        band_start + offset as u64,
        &mut bytes[offset..offset + len],
    ) {
        Ok(()) => {
            *bytes_recovered += len as u64;
            return Ok(());
        }
        Err(e) if !is_media_error(&e) => return Err(e.into()),
        Err(_) => {}
    }
    if len <= sector || depth >= 24 {
        bytes[offset..offset + len].fill(0);
        bad_sectors.push((offset, len));
        return Ok(());
    }
    let half = (len / sector / 2).max(1) * sector;
    trim_binary(
        input,
        band_start,
        bytes,
        offset,
        half,
        sector,
        m,
        bad_sectors,
        bytes_processed,
        bytes_recovered,
        depth + 1,
    )?;
    trim_binary(
        input,
        band_start,
        bytes,
        offset + half,
        len - half,
        sector,
        m,
        bad_sectors,
        bytes_processed,
        bytes_recovered,
        depth + 1,
    )
}

fn coalesce_holes(mut raw: Vec<(usize, usize)>) -> Vec<(u32, u32)> {
    raw.sort_unstable();
    let mut holes: Vec<(u32, u32)> = Vec::new();
    for (off, size) in raw {
        if size == 0 {
            continue;
        }
        let off = off as u32;
        let size = size as u32;
        if let Some(last) = holes.last_mut()
            && last.0 + last.1 >= off
        {
            let new_end = (last.0 + last.1).max(off + size);
            last.1 = new_end - last.0;
        } else {
            holes.push((off, size));
        }
    }
    holes
}

/// Run the industrial four-phase bad-disk rescue engine and produce a full
/// `RescueReport` including per-phase statistics and UI-ready bad-block heatmap.
pub fn run_advanced(
    media: &Media,
    span: Span,
    path: &Path,
    action: Action,
    opt: &RescueOptions,
    m: &Meter,
) -> Result<RescueReport> {
    m.check()?;
    let p = if action == Action::New {
        check_dest(path)?
    } else {
        unlinked_path(path, false)?;
        path.canonicalize()?
    };
    media.source.protect(&p)?;
    let mut r = media.source.open(m)?;
    let identity = |id, reader: &mut Reader| source_id(id, &media.source, media.len, reader);
    if action == Action::New {
        let id = *Uuid::new_v4().as_bytes();
        let h = Header {
            id,
            identity: identity(id, &mut r)?,
            total: media.len,
            sector: media.sector,
            span: span.clone(),
        };
        let data = h.encode()?;
        let folder = h.directory(&p)?;
        fs::create_dir(&folder)?;
        if let Err(e) = save(&p, &data) {
            let _ = fs::remove_dir(&folder);
            return Err(e);
        }
    }
    let mut lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&p)
        .context("记录可能正在使用，请关闭另一项任务")?;
    let h = Header::decode(&mut lock)?;
    ensure!(
        media.len == h.total
            && media.sector == h.sector
            && span.start == h.span.start
            && span.len == h.span.len,
        "克隆范围不符，请核对来源、分区与相对扇区"
    );
    if action != Action::New {
        ensure!(
            identity(h.id, &mut r)? == h.identity,
            "原始来源标识已变化，另建一项救援任务"
        );
    }
    let mut job = Snapshot::discover(&p, h, m)?;
    media.source.protect(&job.root.join("segment"))?;
    let result = job.acquire_multiphase(&mut r, action, opt, m);
    drop(lock);
    result
}
