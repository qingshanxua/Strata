//! Multi-generation SDI backup chain resolution, version inspection,
//! block-level deduplication statistics, incremental chaining, and consolidation.
use super::*;
use crate::{
    media::{Media, Stamp},
    scan::Span,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_CHAIN_DEPTH: usize = 32;

#[derive(Clone, Debug, Default, Serialize)]
pub struct DedupStats {
    pub logical_bytes: u64,
    pub stored_bytes: u64,
    pub total_blocks: u64,
    pub zero_blocks: u64,
    pub inherited_blocks: u64,
    pub compressed_blocks: u64,
    pub raw_blocks: u64,
    /// Bytes saved relative to raw logical capacity (`logical - stored`, saturating at 0).
    pub saved_bytes: u64,
    /// Fraction of logical blocks satisfied without storing new payload (zero + inherited).
    pub dedup_ratio: f64,
    /// Overall storage ratio (`stored / logical`).
    pub storage_ratio: f64,
}

impl DedupStats {
    pub fn from_info(info: &Info) -> Self {
        let total_blocks = info.len.div_ceil(CHUNK as u64);
        let raw_blocks = total_blocks
            .saturating_sub(info.zeros)
            .saturating_sub(info.inherited)
            .saturating_sub(info.packed);
        let saved_bytes = info.len.saturating_sub(info.saved);
        let dedup_blocks = info.zeros.saturating_add(info.inherited);
        let dedup_ratio = if total_blocks == 0 {
            0.0
        } else {
            dedup_blocks as f64 / total_blocks as f64
        };
        let storage_ratio = if info.len == 0 {
            0.0
        } else {
            info.saved as f64 / info.len as f64
        };
        Self {
            logical_bytes: info.len,
            stored_bytes: info.saved,
            total_blocks,
            zero_blocks: info.zeros,
            inherited_blocks: info.inherited,
            compressed_blocks: info.packed,
            raw_blocks,
            saved_bytes,
            dedup_ratio,
            storage_ratio,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ArchiveHeaderSummary {
    pub len: u64,
    pub sector: u32,
    pub saved: u64,
    pub sha256: String,
    pub base_sha256: Option<String>,
    pub is_full: bool,
    pub dedup: DedupStats,
}

#[derive(Clone, Debug, Serialize)]
pub struct VersionEntry {
    pub input_index: usize,
    pub name: String,
    pub is_full: bool,
    pub logical_bytes: u64,
    pub stored_bytes: u64,
    pub sector: u32,
    pub sha256: String,
    pub base_sha256: Option<String>,
    pub dedup: DedupStats,
    pub valid: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChainReport {
    /// Ordered versions from full base (index 0) to newest generation.
    pub versions: Vec<VersionEntry>,
    /// Archives not connected to the primary valid chain or with damaged indices.
    pub orphans: Vec<VersionEntry>,
    pub valid_chain_depth: usize,
    pub total_logical_bytes: u64,
    pub total_stored_bytes: u64,
    pub overall_savings_bytes: u64,
    pub overall_savings_ratio: f64,
    pub warnings: Vec<String>,
}

/// Inspect an SDI archive's header and block index (verifying index SHA-256)
/// without requiring its base image to be opened.
pub fn peek_header(src: &mut File, m: &Meter) -> Result<ArchiveHeaderSummary> {
    let saved = src.metadata()?.len();
    src.rewind()?;
    let mut head = [0u8; HEADER as usize];
    src.read_exact(&mut head)?;
    ensure!(&head[..8] == MAGIC, "非 SDI1 备份");
    let len = u64::from_le_bytes(head[8..16].try_into()?);
    let sector = u32::from_le_bytes(head[16..20].try_into()?);
    ensure!(
        u32::from_le_bytes(head[20..24].try_into()?) == CHUNK as u32
            && (512..=65536).contains(&sector)
            && sector.is_power_of_two(),
        "无效的块大小或逻辑扇区"
    );
    let n = len.div_ceil(CHUNK as u64);
    ensure!(
        (1..=LIMIT).contains(&n) && saved >= HEADER + 37 * n,
        "归档索引长度不合理"
    );
    let mut table = Sha256::new();
    let (mut inherited, mut zeros, mut packed) = (0u64, 0u64, 0u64);
    for i in 0..n {
        m.check()?;
        let mut d = [0u8; 37];
        src.read_exact(&mut d)?;
        table.update(d);
        let at = src.stream_position()?;
        let bytes = u32::from_le_bytes(d[1..5].try_into()?);
        let raw = (len - i * CHUNK as u64).min(CHUNK as u64);
        match (d[0], bytes) {
            (0, 0) => zeros += 1,
            (1, 0) => inherited += 1,
            (2, k) if k > 0 && k as u64 <= raw => packed += 1,
            (3, k) if k as u64 == raw => {}
            _ => bail!("第 {} 块长度或编码不合法", i + 1),
        }
        ensure!(at + bytes as u64 <= saved, "数据被截断");
        src.seek(SeekFrom::Current(bytes as i64))?;
    }
    table.update(&head[..88]);
    ensure!(
        table.finalize()[..] == head[88..] && src.stream_position()? == saved,
        "SDI 索引校验失败"
    );
    let sha256 = hex(&head[24..56]);
    let base_sha256 = if inherited > 0 {
        Some(hex(&head[56..88]))
    } else {
        None
    };
    let info = Info {
        len,
        sector,
        saved,
        sha256: sha256.clone(),
        inherited,
        zeros,
        packed,
    };
    let dedup = DedupStats::from_info(&info);
    src.rewind()?;
    Ok(ArchiveHeaderSummary {
        len,
        sector,
        saved,
        sha256,
        base_sha256: base_sha256.clone(),
        is_full: base_sha256.is_none(),
        dedup,
    })
}

/// Inspect a set of SDI files (in any order), validate every index digest,
/// reconstruct the dependency chain from full base to latest generation,
/// and compute per-version and aggregate deduplication statistics.
pub fn inspect_chain(files: &[Stamp], m: &Meter) -> Result<ChainReport> {
    ensure!(
        (1..=MAX_CHAIN_DEPTH).contains(&files.len()),
        "备份链版本数量应为 1 至 {MAX_CHAIN_DEPTH} 个"
    );
    let mut entries = Vec::with_capacity(files.len());
    let mut warnings = Vec::new();
    for (idx, stamp) in files.iter().enumerate() {
        m.check()?;
        let entry = match stamp.open().and_then(|mut f| peek_header(&mut f, m)) {
            Ok(h) => VersionEntry {
                input_index: idx,
                name: stamp.name(),
                is_full: h.is_full,
                logical_bytes: h.len,
                stored_bytes: h.saved,
                sector: h.sector,
                sha256: h.sha256,
                base_sha256: h.base_sha256,
                dedup: h.dedup,
                valid: true,
                error: None,
            },
            Err(e) => VersionEntry {
                input_index: idx,
                name: stamp.name(),
                is_full: false,
                logical_bytes: 0,
                stored_bytes: stamp.open().and_then(|f| Ok(f.metadata()?.len())).unwrap_or(0),
                sector: 0,
                sha256: String::new(),
                base_sha256: None,
                dedup: DedupStats::default(),
                valid: false,
                error: Some(e.to_string()),
            },
        };
        entries.push(entry);
    }

    let mut by_sha: HashMap<String, usize> = HashMap::new();
    let mut children_of: HashMap<String, Vec<usize>> = HashMap::new();
    let mut full_roots = Vec::new();
    let mut orphans = Vec::new();

    for (i, e) in entries.iter().enumerate() {
        if !e.valid {
            orphans.push(e.clone());
            continue;
        }
        if by_sha.insert(e.sha256.clone(), i).is_some() {
            warnings.push(format!("检测到重复内容摘要的版本「{}」", e.name));
        }
        if e.is_full {
            full_roots.push(i);
        } else if let Some(base) = &e.base_sha256 {
            children_of.entry(base.clone()).or_default().push(i);
        }
    }

    // Build the longest valid chain starting from a full base.
    let mut best_order: Vec<usize> = Vec::new();
    for &root in &full_roots {
        let mut stack: Vec<(usize, Vec<usize>)> = vec![(root, vec![root])];
        while let Some((cur, path)) = stack.pop() {
            if path.len() > best_order.len() {
                best_order = path.clone();
            }
            if let Some(kids) = children_of.get(&entries[cur].sha256) {
                if kids.len() > 1 {
                    warnings.push(format!(
                        "版本「{}」存在 {} 个分叉子版本，已选择最长链路",
                        entries[cur].name,
                        kids.len()
                    ));
                }
                for &kid in kids {
                    if !path.contains(&kid) && path.len() < MAX_CHAIN_DEPTH {
                        let mut next = path.clone();
                        next.push(kid);
                        stack.push((kid, next));
                    }
                }
            }
        }
    }

    let in_chain: HashSet<usize> = best_order.iter().copied().collect();
    let mut versions = Vec::with_capacity(best_order.len());
    for idx in best_order {
        versions.push(entries[idx].clone());
    }
    for (i, e) in entries.iter().enumerate() {
        if e.valid && !in_chain.contains(&i) {
            let mut orphan = e.clone();
            orphan.error = Some("缺少前置基准版本或属于另一分支".into());
            orphans.push(orphan);
        }
    }

    let total_logical_bytes: u64 = versions.iter().map(|v| v.logical_bytes).sum();
    let total_stored_bytes: u64 = versions.iter().map(|v| v.stored_bytes).sum();
    let overall_savings_bytes = total_logical_bytes.saturating_sub(total_stored_bytes);
    let overall_savings_ratio = if total_logical_bytes == 0 {
        0.0
    } else {
        overall_savings_bytes as f64 / total_logical_bytes as f64
    };

    Ok(ChainReport {
        valid_chain_depth: versions.len(),
        versions,
        orphans,
        total_logical_bytes,
        total_stored_bytes,
        overall_savings_bytes,
        overall_savings_ratio,
        warnings,
    })
}

/// Open a multi-generation SDI chain (in any input order) and return a
/// verified logical `Reader` positioned at the latest generation.
pub fn open_chain(files: &[Stamp], m: &Meter) -> Result<(ChainReport, Reader)> {
    let report = inspect_chain(files, m)?;
    ensure!(!report.versions.is_empty(), "未找到包含完整基准的 SDI 备份链");
    ensure!(
        report.orphans.is_empty(),
        "备份链存在 {} 个未连接或损坏的版本（首个：{}），请核对备份文件集合",
        report.orphans.len(),
        report.orphans[0].name
    );
    let mut current: Option<Reader> = None;
    for version in &report.versions {
        m.check()?;
        let stamp = &files[version.input_index];
        let f = stamp.open()?;
        let archive = Archive::open(f, current, m)
            .with_context(|| format!("打开链中版本「{}」失败", version.name))?;
        current = Some(Box::new(archive));
    }
    let reader = current.context("备份链为空")?;
    Ok((report, reader))
}

/// Create the next incremental SDI generation on top of an existing single-file
/// or multi-generation SDI chain, and read-back verify the complete chain.
pub fn create_incremental(
    media: &Media,
    span: &Span,
    base_chain: &[Stamp],
    out: &Path,
    level: Level,
    allocated: bool,
    m: &Meter,
) -> Result<(Info, u64, DedupStats)> {
    Span::new(span.start, span.len, media.len)?;
    media.source.protect(out)?;
    ensure!(!base_chain.is_empty(), "请提供至少一个基准 SDI 版本");
    let mut source = media.source.open(m)?;
    let map = if allocated {
        ensure!(
            media.source.physical().is_none(),
            "仅已用簇备份需要静态镜像"
        );
        ensure!(
            (span.start == 0 && span.len == media.len)
                || media
                    .areas
                    .iter()
                    .any(|p| p.start == span.start && p.bytes == span.len),
            "只可选取完整分区或单卷镜像"
        );
        Some(crate::space::checked_map(
            &mut source,
            span.start,
            span.len,
            m,
        )?)
    } else {
        None
    };
    let skipped = map.as_ref().map_or(0, |a| a.free_bytes);
    let (chain_info, base_reader) = open_chain(base_chain, m)?;
    ensure!(
        chain_info.versions.last().is_some_and(|v| v.sector == media.sector && v.logical_bytes == span.len),
        "基准备份链的容量或逻辑扇区大小与当前来源不匹配"
    );
    new_file(out, |w| {
        let job = Encoding {
            start: span.start,
            len: span.len,
            sector: media.sector,
            base: Some(base_reader),
            level,
            map: map.as_ref(),
        };
        let info = encode(&mut source, job, w, m)?;
        w.sync_all()?;
        let (_, verify_base) = open_chain(base_chain, m)?;
        let mut verify = Archive::open(w.try_clone()?, Some(verify_base), m)?;
        ensure!(verify.verify(m)? == info.sha256, "增量备份回读校验不一致");
        m.check()?;
        let stats = DedupStats::from_info(&info);
        Ok((info, skipped, stats))
    })
}

/// Consolidate a multi-generation SDI chain into a single standalone full SDI archive.
pub fn consolidate_chain(
    files: &[Stamp],
    out: &Path,
    level: Level,
    m: &Meter,
) -> Result<(Info, DedupStats)> {
    let (report, mut reader) = open_chain(files, m)?;
    let latest = report.versions.last().context("备份链为空")?;
    let expected_sha = latest.sha256.clone();
    let len = latest.logical_bytes;
    let sector = latest.sector;
    new_file(out, |w| {
        let job = Encoding {
            start: 0,
            len,
            sector,
            base: None,
            level,
            map: None,
        };
        let info = encode(&mut reader, job, w, m)?;
        ensure!(
            info.sha256 == expected_sha,
            "展平后的逻辑摘要与备份链最新版本不符"
        );
        w.sync_all()?;
        let mut verify = Archive::open(w.try_clone()?, None, m)?;
        ensure!(verify.verify(m)? == expected_sha, "展平 SDI 回读校验失败");
        m.check()?;
        let stats = DedupStats::from_info(&info);
        Ok((info, stats))
    })
}
