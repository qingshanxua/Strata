//! Restore recovery work without storing file contents. Catalog selections
//! refer to a checked set of entry identifiers. Deep NTFS searches additionally
//! preserve sparse 4 MiB search windows and re-parse all their FILE records.
use crate::{
    browse::{Item, Listing, Record},
    flow::*,
    media::Media,
    scan::Span,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    io::{self, Read, Seek, Write},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};
const MAGIC: &[u8; 8] = b"STRREC01";
const MAX: usize = 64 << 20;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressStats {
    pub total_entries: usize,
    pub deleted_entries: usize,
    pub good: usize,
    pub partial_overwrite: usize,
    pub high_risk: usize,
    pub metadata_only: usize,
    pub unknown: usize,
    pub readable: usize,
}

/// Aggregate recovery confidence counts from a listing without storing any paths or content.
pub fn summarize_listing(rows: &[Item]) -> ProgressStats {
    let mut s = ProgressStats {
        total_entries: rows.len(),
        ..Default::default()
    };
    for row in rows {
        if row.deleted {
            s.deleted_entries += 1;
        }
        if row.readable() {
            s.readable += 1;
        }
        if let Record::File(e) = &row.data {
            match e.recovery.level {
                volumes::RecoveryLevel::Active => {}
                volumes::RecoveryLevel::Good => s.good += 1,
                volumes::RecoveryLevel::PartialOverwrite => s.partial_overwrite += 1,
                volumes::RecoveryLevel::HighRisk => s.high_risk += 1,
                volumes::RecoveryLevel::MetadataOnly => s.metadata_only += 1,
                volumes::RecoveryLevel::Unknown => s.unknown += 1,
            }
        }
    }
    s
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Work {
    total: u64,
    sector: u32,
    region: Span,
    identity: String,
    pub system: bool,
    pub limit: usize,
    pub deep: Option<Deep>,
    pub marks: BTreeSet<usize>,
    catalog: String,
    #[serde(default)]
    pub allow_overwritten: bool,
    #[serde(default)]
    pub stats: Option<ProgressStats>,
    #[serde(default)]
    pub saved_at: String,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deep {
    pub cluster: u32,
    pub record: u32,
    pub checked: u64,
    windows: Vec<u64>,
    hashes: Vec<String>,
    pub truncated: bool,
}
/// Reassociate selected entries after extending a deep scan without carrying
/// numeric positions into a changed result table. Ignore ambiguous matches.
pub fn keep_picks(old: &Listing, indices: &BTreeSet<usize>, new: &mut Listing) {
    if indices.is_empty() {
        return;
    }
    let keys = indices
        .iter()
        .filter_map(|&n| old.rows.get(n))
        .map(|x| catalog_id(std::slice::from_ref(x)))
        .collect::<BTreeSet<_>>();
    let mut found = std::collections::BTreeMap::<String, Option<usize>>::new();
    for (i, row) in new.rows.iter().enumerate() {
        let key = catalog_id(std::slice::from_ref(row));
        if keys.contains(&key) {
            found
                .entry(key)
                .and_modify(|pos| *pos = None)
                .or_insert(Some(i));
        }
    }
    if let Some(work) = &mut new.checkpoint {
        Arc::make_mut(work).marks = found.into_values().flatten().collect();
    }
}
pub fn catalog_id(rows: &[Item]) -> String {
    let mut hasher = Sha256::new();
    for row in rows {
        for field in [row.path.as_str(), row.modified.as_str(), row.note.as_str()] {
            hasher.update((field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes())
        }
        hasher.update([row.dir as u8, row.deleted as u8, row.readable() as u8]);
        hasher.update(row.size.to_le_bytes());
        hasher.update(row.offset.unwrap_or(u64::MAX).to_le_bytes());
        if let Record::File(e) = &row.data {
            hasher.update(e.metadata_offset.unwrap_or(u64::MAX).to_le_bytes())
        }
    }
    hex(&hasher.finalize())
}
fn sample<R: Read + Seek>(r: &mut R, zone: &Span) -> Result<String> {
    let mut hash = Sha256::new();
    let n = zone.len.min(16 << 10);
    for at in [0, (zone.len - n) / 2, zone.len - n] {
        hash.update(read_at(r, zone.start + at, n as usize)?)
    }
    Ok(hex(&hash.finalize()))
}
impl Work {
    pub fn start<R: Read + Seek>(
        d: &Media,
        r: &mut R,
        region: Span,
        system: bool,
        limit: usize,
    ) -> Result<Self> {
        Span::new(region.start, region.len, d.len)?;
        Ok(Self {
            total: d.len,
            sector: d.sector,
            identity: sample(r, &region)?,
            region,
            system,
            limit: limit.clamp(1, 500000),
            deep: None,
            marks: BTreeSet::new(),
            catalog: String::new(),
            allow_overwritten: false,
            stats: None,
            saved_at: String::new(),
        })
    }
    pub fn paused(&self) -> bool {
        self.deep
            .as_ref()
            .is_some_and(|p| p.checked < self.region.len && !p.truncated)
    }
    pub fn len_bytes(&self) -> u64 {
        self.region.len
    }
    pub fn checked_bytes(&self) -> u64 {
        self.deep
            .as_ref()
            .map_or(self.region.len, |p| p.checked.min(self.region.len))
    }
    pub fn progress_ratio(&self) -> f32 {
        if self.region.len == 0 {
            1.0
        } else {
            (self.checked_bytes() as f64 / self.region.len as f64) as f32
        }
    }
    pub fn save(
        &self,
        d: &Media,
        path: &Path,
        listing: &Listing,
        selected: &BTreeSet<usize>,
    ) -> Result<()> {
        d.source.protect(path)?;
        let mut copy = self.clone();
        copy.marks = selected.clone();
        copy.catalog = catalog_id(&listing.rows);
        copy.stats = Some(summarize_listing(&listing.rows));
        copy.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let data = serde_json::to_vec(&copy)?;
        ensure!(
            data.len() + 40 <= MAX,
            "恢复进度超过 64 MiB，请缩小扫描范围"
        );
        new_file(path, |w| {
            w.write_all(MAGIC)?;
            w.write_all(&Sha256::digest(&data))?;
            w.write_all(&data)?;
            Ok(())
        })
    }
    pub fn load(path: &Path) -> Result<Self> {
        let data = read_limited(path, MAX)?;
        ensure!(
            data.len() > 40 && data.starts_with(MAGIC),
            "不是盘序目录或 NTFS 进度"
        );
        ensure!(
            Sha256::digest(&data[40..])[..] == data[8..40],
            "进度文件校验失败"
        );
        let value: Self = serde_json::from_slice(&data[40..])?;
        ensure!(
            (1..=500000).contains(&value.limit)
                && value.marks.len() <= 500000
                && value.catalog.len() == 64,
            "保存的目录参数无效"
        );
        Ok(value)
    }
    fn validate<R: Read + Seek>(&self, d: &Media, r: &mut R, zone: &Span) -> Result<()> {
        ensure!(
            self.total == d.len && self.sector == d.sector,
            "镜像容量或扇区大小与保存的进度不符"
        );
        ensure!(
            zone.start == self.region.start && zone.len == self.region.len,
            "请先选中与保存时相同的分区或整盘"
        );
        Span::new(zone.start, zone.len, d.len)?;
        ensure!(
            self.identity == sample(r, zone)?,
            "源区域抽样内容已变化，请重新扫描"
        );
        Ok(())
    }
    pub fn restore(mut self, d: &Media, zone: Span, m: &Meter) -> Result<Listing> {
        let mut listing = if let Some(p) = self.deep.as_ref() {
            scan_deep(
                d,
                zone,
                p.cluster,
                p.record,
                self.system,
                Some(self.clone()),
                true,
                m,
            )?
        } else {
            self.validate(d, &mut d.source.open(m)?, &zone)?;
            Listing::scan(d, zone, true, self.system, self.limit, m)?
        };
        ensure!(
            catalog_id(&listing.rows) == self.catalog,
            "重读的文件条目或状态发生改变，已停止载入旧选择，请重新扫描"
        );
        ensure!(
            self.marks.iter().all(|&i| i < listing.rows.len()),
            "进度文件的文件选择无效"
        );
        self.catalog.clear();
        listing.checkpoint = Some(Arc::new(self));
        Ok(listing)
    }
}
#[allow(clippy::too_many_arguments)]
pub fn scan_deep(
    d: &Media,
    zone: Span,
    cluster: u32,
    record: u32,
    system: bool,
    previous: Option<Work>,
    review: bool,
    m: &Meter,
) -> Result<Listing> {
    let mut r = d.source.open(m)?;
    let mut work = if let Some(work) = previous {
        work.validate(d, &mut r, &zone)?;
        work
    } else {
        let mut work = Work::start(d, &mut r, zone.clone(), system, 100000)?;
        work.deep = Some(Deep {
            cluster,
            record,
            ..Default::default()
        });
        work
    };
    let p = work.deep.as_mut().context("未找到 NTFS 扫描进度")?;
    ensure!(
        p.windows.len() == p.hashes.len() && p.hashes.iter().all(|x| x.len() == 64),
        "候选窗口校验表不完整"
    );
    ensure!(review || !p.truncated, "扫描已达记录上限，请调整选择范围");
    let opts = volumes::ScanOptions {
        include_deleted: true,
        include_system: work.system,
        max_entries: work.limit,
        allow_overwritten: work.allow_overwritten,
        ..Default::default()
    };
    let mut index = volumes::RemnantIndex {
        checked: p.checked,
        windows: std::mem::take(&mut p.windows),
    };
    let mut i = 0usize;
    m.begin(
        if p.checked > 0 {
            "核对已保存区段，再读取 FILE 记录"
        } else {
            "搜索 FILE 记录"
        },
        zone.len,
        true,
    );
    let catalog = volumes::scan_ntfs_indexed(
        &mut r,
        zone.start,
        zone.len,
        p.cluster,
        p.record,
        &opts,
        &AtomicBool::new(false),
        |done, total| {
            m.progress(done, total);
        },
        &mut index,
        review,
        &m.stop,
        |off, data| {
            let sum = hex(&Sha256::digest(data));
            if let Some(old) = p.hashes.get(i) {
                if *old != sum {
                    return Err(io::Error::other(format!("NTFS 候选区段已变化，偏移 {off}")));
                }
            } else {
                if i >= 500000 {
                    return Err(io::Error::other("候选窗口数量超出上限"));
                }
                p.hashes.push(sum)
            }
            i += 1;
            Ok(())
        },
    )?;
    ensure!(
        index.windows.len() == i && i == p.hashes.len(),
        "候选区段未完全核对，请重新扫描"
    );
    p.windows = index.windows;
    p.checked = index.checked;
    p.truncated = catalog.truncated;
    let rows = Arc::new(
        catalog
            .entries
            .into_iter()
            .map(Item::from_entry)
            .collect::<Vec<_>>(),
    );
    let mut warnings = catalog.warnings;
    warnings.push("候选记录可能重复、已覆盖或属于当前文件。请核验内容。".into());
    if p.truncated {
        warnings.push("已达到扫描上限，结果不完整，请缩小范围。".into())
    }
    if !review {
        work.marks.clear()
    }
    work.stats = Some(summarize_listing(&rows));
    Ok(Listing {
        rows,
        source: "残留 FILE".into(),
        warnings,
        live: None,
        session: None,
        checkpoint: Some(Arc::new(work)),
        info: Some(catalog.info),
    })
}
