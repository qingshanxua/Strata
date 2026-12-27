//! Multi-source recovery deduplication, integrity pre-verification and
//! read-only metadata-driven smart naming for carved files.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

/// Result of an integrity pre-check on a carved candidate or recovered extent.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Verification {
    pub ok: bool,
    pub integrity: Integrity,
    pub detected_ext: String,
    pub summary: String,
}

/// Source provenance of a merged recovery entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryOrigin {
    /// From active/deleted filesystem metadata (NTFS/FAT/exFAT/ext).
    Filesystem,
    /// From detached NTFS FILE record remnant scan.
    Remnant,
    /// Only found by raw signature carving.
    Signature,
}

/// Unified entry produced by merging filesystem metadata, remnants and carved hits.
#[derive(Clone, Debug)]
pub struct MergedEntry {
    pub origin: EntryOrigin,
    pub path: String,
    pub name: String,
    pub size: u64,
    pub offset: Option<u64>,
    pub deleted: bool,
    pub is_dir: bool,
    pub recovery: Option<volumes::RecoveryHealth>,
    pub fs_entry: Option<volumes::Entry>,
    pub hit: Option<Hit>,
    /// True when a carved signature matched this filesystem entry's physical start.
    pub signature_verified: bool,
    /// True when the header at the entry's physical start contradicts its extension.
    pub signature_mismatch: bool,
    /// Optional detected signature extension when associated.
    pub signature_ext: Option<String>,
    pub note: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeStats {
    pub total_output: usize,
    pub filesystem_kept: usize,
    pub remnant_kept: usize,
    pub signature_unique: usize,
    pub signature_matched_fs: usize,
    pub signature_mismatched_fs: usize,
    pub nested_filtered: usize,
    pub duplicate_filtered: usize,
}

#[derive(Clone, Debug)]
pub struct MergedRecovery {
    pub entries: Vec<MergedEntry>,
    pub stats: MergeStats,
}

#[derive(Clone, Copy, Debug)]
pub struct MergeOptions {
    /// Drop carved candidates completely enclosed inside a larger container hit.
    pub filter_nested_hits: bool,
    /// Drop carved hits that have identical (ext, len, sha256) to an earlier kept hit.
    pub deduplicate_by_hash: bool,
    /// Max single-file size eligible for SHA-256 hash deduplication (default 16 MiB).
    pub max_hash_bytes: u64,
}

impl Default for MergeOptions {
    fn default() -> Self {
        Self {
            filter_nested_hits: true,
            deduplicate_by_hash: true,
            max_hash_bytes: 16 << 20,
        }
    }
}

/// Deep structural pre-verification of a carved candidate hit against the source.
pub fn verify_hit<R: Read + Seek>(r: &mut R, hit: &Hit, m: &Meter) -> Result<Verification> {
    if hit.len == 0 {
        return Ok(Verification {
            ok: false,
            integrity: Integrity::Suspect,
            detected_ext: hit.ext.clone(),
            summary: "候选长度为零".into(),
        });
    }
    let kinds = canonical_probe_kinds(&hit.ext);
    let plan = Plan {
        max_file: hit.len.max(64),
        ..Default::default()
    };
    if !kinds.is_empty() {
        let mut last_re = None;
        for &kind_name in kinds {
            if kind_name == "ldb" {
                let tail = read_at(r, hit.start + hit.len.saturating_sub(8), 8)?;
                let rocks = tail == [0xf7, 0xcf, 0xf4, 0x85, 0xb7, 0x41, 0xe2, 0x88];
                let lvl = tail == [0x57, 0xfb, 0x80, 0x8b, 0x24, 0x75, 0x47, 0xdb];
                if !rocks && !lvl {
                    continue;
                }
                if let Some(re) =
                    database::ldb_from_footer(r, hit.start + hit.len - 8, hit.start, hit.len, rocks)?
                {
                    if re.start == hit.start && re.len == hit.len {
                        return Ok(Verification {
                            ok: true,
                            integrity: re.integrity,
                            detected_ext: re.ext,
                            summary: format!("结构复验通过 · {}", re.confidence),
                        });
                    }
                    last_re = Some(re);
                }
                continue;
            }
            let probe_at = hit.start.saturating_add(probe_prefix_offset(Some(kind_name)));
            if let Some(re) = recognize(r, kind_name, probe_at, hit.start + hit.len, &plan, m)? {
                let exact = re.start == hit.start && re.len == hit.len;
                let same_ext = re.ext == hit.ext
                    || (matches!(hit.ext.as_str(), "pst" | "ost")
                        && matches!(re.ext.as_str(), "pst" | "ost"))
                    || (matches!(hit.ext.as_str(), "mobi" | "azw3")
                        && matches!(re.ext.as_str(), "mobi" | "azw3"));
                if exact && same_ext {
                    return Ok(Verification {
                        ok: true,
                        integrity: re.integrity,
                        detected_ext: re.ext,
                        summary: format!("结构复验通过 · {}", re.confidence),
                    });
                }
                last_re = Some(re);
            }
        }
        if let Some(re) = last_re {
            return Ok(Verification {
                ok: false,
                integrity: Integrity::Suspect,
                detected_ext: re.ext,
                summary: format!("复验边界差异：记录 {} B，实测 {} B", hit.len, re.len),
            });
        }
        return Ok(Verification {
            ok: false,
            integrity: Integrity::Suspect,
            detected_ext: hit.ext.clone(),
            summary: "无法按原格式通过结构复验，可能已被覆盖或截断".into(),
        });
    }
    // Custom rule ("bin") fallback: ensure readable span.
    let _ = read_at(r, hit.start, hit.len.min(64) as usize)?;
    Ok(Verification {
        ok: true,
        integrity: hit.integrity,
        detected_ext: hit.ext.clone(),
        summary: "自定义规则区间可读".into(),
    })
}

fn canonical_probe_kinds(ext: &str) -> &'static [&'static str] {
    match ext {
        "tif" | "cr2" | "nef" | "arw" | "dng" | "pef" => &["tif"],
        "orf" => &["orf"],
        "rw2" => &["rw2"],
        "raf" => &["raf"],
        "ole" | "doc" | "xls" | "ppt" | "vsd" => &["ole"],
        "mkv" | "webm" => &["mkv"],
        "zip" | "docx" | "xlsx" | "pptx" | "jar" | "apk" | "epub" | "docm" | "xlsm"
        | "pptm" | "xlsb" | "vsdx" | "odt" | "ods" | "odp" | "odg" | "3mf" => &["zip"],
        "riff" | "wav" | "avi" | "webp" => &["riff"],
        "mp4" | "mov" | "m4a" | "3gp" | "heic" | "avif" | "cr3" => &["mp4"],
        "ogg" | "opus" => &["ogg"],
        "rar" => &["rar5", "rar"],
        "png" => &["png"],
        "jpg" => &["jpg"],
        "gif" => &["gif"],
        "bmp" => &["bmp"],
        "pdf" => &["pdf"],
        "rtf" => &["rtf"],
        "sqlite" => &["sqlite"],
        "flv" => &["flv"],
        "7z" => &["7z"],
        "gz" => &["gz"],
        "tar" => &["tar"],
        "xml" => &["xml"],
        "svg" => &["svg", "xml"],
        "psd" => &["psd"],
        "psb" => &["psb"],
        "jp2" => &["jp2"],
        "jxl" => &["jxl"],
        "mp3" => &["id3", "mp3"],
        "aac" => &["id3", "aac"],
        "flac" => &["flac"],
        "aiff" => &["aiff"],
        "mdb" => &["mdb"],
        "accdb" => &["accdb"],
        "dbf" => &["dbf"],
        "pst" | "ost" => &["pst"],
        "eml" => &["eml"],
        "mbox" => &["mbox"],
        "parquet" => &["parquet"],
        "ldb" => &["ldb"],
        "dwg" => &["dwg"],
        "dxf" => &["dxf"],
        "eps" => &["eps"],
        "ai" => &["eps", "pdf"],
        "stl" => &["stl", "stl_bin"],
        "blend" => &["blend"],
        "step" => &["step"],
        "xz" => &["xz"],
        "bz2" => &["bz2"],
        "zst" => &["zst"],
        "lz4" => &["lz4"],
        "cab" => &["cab"],
        "iso" => &["iso"],
        "wim" => &["wim"],
        "rpm" => &["rpm"],
        "deb" | "ar" => &["ar"],
        "cpio" => &["cpio"],
        "ts" => &["ts"],
        "m2ts" => &["m2ts"],
        "asf" | "wmv" | "wma" => &["asf"],
        "mid" => &["mid"],
        "ape" => &["ape"],
        "wv" => &["wv"],
        "mobi" | "azw3" => &["mobi"],
        "djvu" => &["djvu"],
        "chm" => &["chm"],
        "ttf" | "otf" => &["sfnt"],
        "woff2" => &["woff2"],
        _ => &[],
    }
}

fn probe_prefix_offset(kind: Option<&str>) -> u64 {
    match kind {
        Some("mp4") => 4,
        Some("tar") => 257,
        Some("iso") => 32768,
        Some("mobi") => 60,
        _ => 0,
    }
}

fn ext_compatible(file_name: &str, sig_ext: &str) -> bool {
    let Some(file_ext) = file_name.rsplit('.').next() else {
        return true;
    };
    if file_ext.len() == file_name.len() {
        return true;
    }
    let a = file_ext.to_ascii_lowercase();
    let b = sig_ext.to_ascii_lowercase();
    if a == b {
        return true;
    }
    matches!(
        (a.as_str(), b.as_str()),
        ("jpeg", "jpg")
            | ("tiff", "tif")
            | ("stp", "step")
            | ("midi", "mid")
            | ("heif", "heic")
            | ("aif" | "aifc", "aiff")
            | ("zstd", "zst")
            | ("bzip2", "bz2")
            | ("sst", "ldb")
            | ("azw", "azw3")
            | ("svg", "xml")
            | ("ai", "pdf")
            | ("ai", "eps")
            | ("tif", "dng" | "nef" | "arw" | "cr2" | "pef")
            | ("dng" | "nef" | "arw" | "cr2" | "pef", "tif")
            | ("zip", "docx" | "xlsx" | "pptx" | "3mf" | "jar" | "apk" | "epub")
    )
}

fn hash_span<R: Read + Seek>(r: &mut R, start: u64, len: u64, m: &Meter) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    let mut done = 0u64;
    let mut buf = vec![0u8; len.min(256 << 10) as usize];
    r.seek(SeekFrom::Start(start))?;
    while done < len {
        m.check()?;
        let n = (len - done).min(buf.len() as u64) as usize;
        r.read_exact(&mut buf[..n])?;
        h.update(&buf[..n]);
        done += n as u64;
    }
    Ok(h.finalize().into())
}

/// Merge filesystem metadata entries, detached NTFS remnants and signature hits.
///
/// Priority order at identical physical start offsets:
/// 1. Filesystem metadata entry (keeps original filename, path, timestamps, fragments)
/// 2. Detached NTFS remnant entry
/// 3. Signature-only hit (also filters nested container hits and optional hash duplicates)
pub fn merge_sources<R: Read + Seek>(
    fs_entries: &[volumes::Entry],
    remnant_entries: &[volumes::Entry],
    hits: &[Hit],
    mut reader: Option<&mut R>,
    opts: MergeOptions,
    m: &Meter,
) -> Result<MergedRecovery> {
    let mut entries: Vec<MergedEntry> = Vec::with_capacity(fs_entries.len() + hits.len());
    let mut by_offset: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut seen_meta_offsets: HashMap<(u64, String), usize> = HashMap::new();
    let mut stats = MergeStats::default();

    for e in fs_entries {
        m.check()?;
        let idx = entries.len();
        if !e.is_dir {
            if let Some(off) = e.offset {
                by_offset.entry(off).or_default().push(idx);
            }
        }
        if let Some(mo) = e.metadata_offset {
            seen_meta_offsets.insert((mo, e.name.clone()), idx);
        }
        entries.push(MergedEntry {
            origin: EntryOrigin::Filesystem,
            path: e.path.clone(),
            name: e.name.clone(),
            size: e.size,
            offset: e.offset,
            deleted: e.deleted,
            is_dir: e.is_dir,
            recovery: Some(e.recovery.clone()),
            fs_entry: Some(e.clone()),
            hit: None,
            signature_verified: false,
            signature_mismatch: false,
            signature_ext: None,
            note: e.note.clone(),
        });
        stats.filesystem_kept += 1;
    }

    for e in remnant_entries {
        m.check()?;
        if let Some(mo) = e.metadata_offset {
            if seen_meta_offsets.contains_key(&(mo, e.name.clone())) {
                stats.duplicate_filtered += 1;
                continue;
            }
        }
        if !e.is_dir {
            if let Some(off) = e.offset {
                if let Some(existing) = by_offset.get(&off) {
                    if existing.iter().any(|&i| {
                        entries[i].size == e.size && entries[i].name == e.name
                    }) {
                        stats.duplicate_filtered += 1;
                        continue;
                    }
                }
            }
        }
        let idx = entries.len();
        if !e.is_dir {
            if let Some(off) = e.offset {
                by_offset.entry(off).or_default().push(idx);
            }
        }
        entries.push(MergedEntry {
            origin: EntryOrigin::Remnant,
            path: e.path.clone(),
            name: e.name.clone(),
            size: e.size,
            offset: e.offset,
            deleted: e.deleted,
            is_dir: e.is_dir,
            recovery: Some(e.recovery.clone()),
            fs_entry: Some(e.clone()),
            hit: None,
            signature_verified: false,
            signature_mismatch: false,
            signature_ext: None,
            note: e.note.clone(),
        });
        stats.remnant_kept += 1;
    }

    // Sort hits by start ascending, and larger length first at the same start
    // so outer containers win before inner nested payloads.
    let mut sorted_hits: Vec<&Hit> = hits.iter().collect();
    sorted_hits.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.len.cmp(&a.len)));

    // Track enclosing container spans (start, end) to suppress nested hits.
    let mut containers: BTreeMap<u64, u64> = BTreeMap::new();
    let mut seen_hashes: HashMap<(String, u64, [u8; 32]), usize> = HashMap::new();

    for h in sorted_hits {
        m.check()?;
        let h_end = h.start.saturating_add(h.len);

        // 1. Check if this hit matches an existing filesystem/remnant entry start offset.
        if let Some(idxs) = by_offset.get(&h.start) {
            let mut matched_any = false;
            for &idx in idxs {
                let row = &mut entries[idx];
                if row.hit.is_some() {
                    continue;
                }
                row.signature_ext = Some(h.ext.clone());
                if ext_compatible(&row.name, &h.ext) {
                    row.signature_verified = true;
                    stats.signature_matched_fs += 1;
                    if !row.note.is_empty() {
                        row.note.push_str(" · ");
                    }
                    row.note
                        .push_str(&format!("签名核验一致 ({}, {})", h.ext, h.integrity.label()));
                } else {
                    row.signature_mismatch = true;
                    stats.signature_mismatched_fs += 1;
                    if !row.note.is_empty() {
                        row.note.push_str(" · ");
                    }
                    row.note.push_str(&format!(
                        "起始处检测到 {} 签名，与原扩展名不符，疑似已覆盖",
                        h.ext
                    ));
                }
                row.hit = Some(h.clone());
                matched_any = true;
            }
            if matched_any {
                if is_container_ext(&h.ext) {
                    containers
                        .entry(h.start)
                        .and_modify(|e| *e = (*e).max(h_end))
                        .or_insert(h_end);
                }
                continue;
            }
        }

        // 2. Filter hits strictly nested inside a previously accepted container hit.
        if opts.filter_nested_hits {
            let enclosed = containers
                .range(..=h.start)
                .rev()
                .take(8)
                .any(|(&c_start, &c_end)| h.start >= c_start && h_end <= c_end && (h.start > c_start || h_end < c_end));
            if enclosed {
                stats.nested_filtered += 1;
                continue;
            }
        }

        // 3. Optional SHA-256 content deduplication across different offsets.
        if opts.deduplicate_by_hash && h.len <= opts.max_hash_bytes {
            if let Some(r) = reader.as_deref_mut() {
                if let Ok(digest) = hash_span(r, h.start, h.len, m) {
                    let key = (h.ext.clone(), h.len, digest);
                    if seen_hashes.contains_key(&key) {
                        stats.duplicate_filtered += 1;
                        continue;
                    }
                    seen_hashes.insert(key, entries.len());
                }
            }
        }

        if is_container_ext(&h.ext) {
            containers
                .entry(h.start)
                .and_modify(|e| *e = (*e).max(h_end))
                .or_insert(h_end);
        }

        let name = h.name();
        entries.push(MergedEntry {
            origin: EntryOrigin::Signature,
            path: format!("/{}/{}", h.ext, name),
            name,
            size: h.len,
            offset: Some(h.start),
            deleted: false,
            is_dir: false,
            recovery: None,
            fs_entry: None,
            hit: Some(h.clone()),
            signature_verified: h.integrity == Integrity::Verified,
            signature_mismatch: false,
            signature_ext: Some(h.ext.clone()),
            note: if h.detail.is_empty() {
                h.confidence.clone()
            } else {
                format!("{} · {}", h.confidence, h.detail)
            },
        });
        stats.signature_unique += 1;
    }

    stats.total_output = entries.len();
    Ok(MergedRecovery { entries, stats })
}

fn is_container_ext(ext: &str) -> bool {
    matches!(
        ext,
        "zip"
            | "docx"
            | "xlsx"
            | "pptx"
            | "docm"
            | "xlsm"
            | "pptm"
            | "xlsb"
            | "vsdx"
            | "odt"
            | "ods"
            | "odp"
            | "odg"
            | "epub"
            | "jar"
            | "apk"
            | "3mf"
            | "pdf"
            | "ai"
            | "ole"
            | "doc"
            | "xls"
            | "ppt"
            | "vsd"
            | "tar"
            | "iso"
            | "wim"
            | "deb"
            | "ar"
            | "rpm"
            | "cpio"
            | "pst"
            | "ost"
            | "cr2"
            | "cr3"
            | "nef"
            | "arw"
            | "dng"
            | "orf"
            | "rw2"
            | "raf"
            | "pef"
            | "tif"
            | "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "psd"
            | "psb"
    )
}

/// Suggest a clean, descriptive filename from read-only internal metadata of a
/// carved PDF, MP3/ID3v2, FLAC, JPEG, TIFF, or Camera RAW file.
pub fn suggest_name(data: &[u8], ext: &str, offset: u64) -> Option<String> {
    let stem = match ext {
        "pdf" | "ai" => pdf_title(data),
        "mp3" | "aac" => id3v2_title(data),
        "flac" => flac_vorbis_title(data),
        "jpg" => jpeg_exif_stem(data),
        "tif" | "cr2" | "nef" | "arw" | "dng" | "pef" | "orf" | "rw2" => tiff_exif_stem(data),
        _ => None,
    }?;
    let cleaned = volumes::safe_filename(stem.trim());
    if cleaned.is_empty() || cleaned == "_" {
        return None;
    }
    let short = if cleaned.chars().count() > 64 {
        cleaned.chars().take(64).collect::<String>()
    } else {
        cleaned
    };
    Some(format!("{short}_{:06X}.{ext}", offset & 0xff_ffff))
}

fn pdf_title(data: &[u8]) -> Option<String> {
    let pos = memchr::memmem::find(data, b"/Title")?;
    let mut rest = &data[pos + 6..];
    while let Some(&b) = rest.first() {
        if b.is_ascii_whitespace() {
            rest = &rest[1..];
        } else {
            break;
        }
    }
    if let Some(after) = rest.strip_prefix(b"(") {
        let mut raw = Vec::new();
        let mut esc = false;
        let mut depth = 1u32;
        for &b in after.iter().take(256) {
            if esc {
                raw.push(b);
                esc = false;
                continue;
            }
            match b {
                b'\\' => esc = true,
                b'(' => {
                    depth += 1;
                    raw.push(b);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    raw.push(b);
                }
                _ => raw.push(b),
            }
        }
        return decode_pdf_string(&raw);
    }
    if let Some(after) = rest.strip_prefix(b"<") {
        let end = after.iter().take(512).position(|&b| b == b'>')?;
        let hex_bytes: Vec<u8> = after[..end]
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        if hex_bytes.len() < 2 || hex_bytes.len() % 2 != 0 {
            return None;
        }
        let mut raw = Vec::with_capacity(hex_bytes.len() / 2);
        for pair in hex_bytes.chunks_exact(2) {
            let s = std::str::from_utf8(pair).ok()?;
            raw.push(u8::from_str_radix(s, 16).ok()?);
        }
        return decode_pdf_string(&raw);
    }
    None
}

fn decode_pdf_string(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let text = if raw.starts_with(&[0xfe, 0xff]) && raw.len() >= 4 {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    let t = text.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn id3v2_title(data: &[u8]) -> Option<String> {
    if data.len() < 20 || !data.starts_with(b"ID3") || !(3..=4).contains(&data[3]) {
        return None;
    }
    let tag_sz = data[6..10]
        .iter()
        .fold(0usize, |a, &b| (a << 7) | (b & 0x7f) as usize);
    let end = (10 + tag_sz).min(data.len());
    let mut p = 10usize;
    let mut title = None;
    let mut artist = None;
    while p + 10 <= end {
        let id = &data[p..p + 4];
        if id[0] == 0 {
            break;
        }
        let fsz = if data[3] == 4 {
            data[p + 4..p + 8]
                .iter()
                .fold(0usize, |a, &b| (a << 7) | (b & 0x7f) as usize)
        } else {
            be32(data, p + 4) as usize
        };
        if fsz == 0 || p + 10 + fsz > end {
            break;
        }
        let payload = &data[p + 10..p + 10 + fsz];
        if id == b"TIT2" {
            title = decode_id3_text(payload);
        } else if id == b"TPE1" {
            artist = decode_id3_text(payload);
        }
        p += 10 + fsz;
    }
    match (artist, title) {
        (Some(a), Some(t)) => Some(format!("{a} - {t}")),
        (None, Some(t)) => Some(t),
        (Some(a), None) => Some(a),
        _ => None,
    }
}

fn decode_id3_text(b: &[u8]) -> Option<String> {
    if b.len() < 2 {
        return None;
    }
    let s = match b[0] {
        0 => b[1..]
            .split(|&c| c == 0)
            .next()
            .unwrap_or_default()
            .iter()
            .map(|&c| c as char)
            .collect::<String>(),
        1 | 2 => {
            let body = &b[1..];
            let (le, off) = if body.starts_with(&[0xff, 0xfe]) {
                (true, 2)
            } else if body.starts_with(&[0xfe, 0xff]) {
                (false, 2)
            } else {
                (false, 0)
            };
            let units: Vec<u16> = body[off..]
                .chunks_exact(2)
                .map(|c| {
                    if le {
                        u16::from_le_bytes([c[0], c[1]])
                    } else {
                        u16::from_be_bytes([c[0], c[1]])
                    }
                })
                .take_while(|&u| u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        }
        3 => String::from_utf8_lossy(b[1..].split(|&c| c == 0).next().unwrap_or_default())
            .into_owned(),
        _ => return None,
    };
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn flac_vorbis_title(data: &[u8]) -> Option<String> {
    if data.len() < 46 || !data.starts_with(b"fLaC") {
        return None;
    }
    let mut p = 4usize;
    for _ in 0..64 {
        if p + 4 > data.len() {
            break;
        }
        let last = data[p] & 0x80 != 0;
        let btype = data[p] & 0x7f;
        let blen = (be32(data, p) & 0xff_ffff) as usize;
        p += 4;
        if p + blen > data.len() {
            break;
        }
        if btype == 4 {
            let block = &data[p..p + blen];
            if block.len() < 8 {
                return None;
            }
            let vlen = u32le(block, 0) as usize;
            let mut q = 4 + vlen;
            if q + 4 > block.len() {
                return None;
            }
            let count = u32le(block, q) as usize;
            q += 4;
            let mut title = None;
            let mut artist = None;
            for _ in 0..count.min(128) {
                if q + 4 > block.len() {
                    break;
                }
                let clen = u32le(block, q) as usize;
                q += 4;
                if q + clen > block.len() {
                    break;
                }
                if let Ok(kv) = std::str::from_utf8(&block[q..q + clen]) {
                    if let Some((k, v)) = kv.split_once('=') {
                        let kl = k.to_ascii_uppercase();
                        if kl == "TITLE" && !v.trim().is_empty() {
                            title = Some(v.trim().to_owned());
                        } else if kl == "ARTIST" && !v.trim().is_empty() {
                            artist = Some(v.trim().to_owned());
                        }
                    }
                }
                q += clen;
            }
            return match (artist, title) {
                (Some(a), Some(t)) => Some(format!("{a} - {t}")),
                (None, Some(t)) => Some(t),
                (Some(a), None) => Some(a),
                _ => None,
            };
        }
        p += blen;
        if last {
            break;
        }
    }
    None
}

fn jpeg_exif_stem(data: &[u8]) -> Option<String> {
    if data.len() < 20 || !data.starts_with(b"\xff\xd8") {
        return None;
    }
    let mut p = 2usize;
    for _ in 0..64 {
        if p + 4 > data.len() || data[p] != 0xff {
            break;
        }
        let marker = data[p + 1];
        if marker == 0xda || marker == 0xd9 {
            break;
        }
        let seg_len = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
        if seg_len < 2 || p + 2 + seg_len > data.len() {
            break;
        }
        if marker == 0xe1 && seg_len > 14 && &data[p + 4..p + 10] == b"Exif\0\0" {
            return tiff_exif_stem(&data[p + 10..p + 2 + seg_len]);
        }
        p += 2 + seg_len;
    }
    None
}

fn tiff_exif_stem(b: &[u8]) -> Option<String> {
    if b.len() < 16 {
        return None;
    }
    let le = match &b[..4] {
        b"II\x2a\0" | b"IIRO" | b"IIRS" | b"II\x55\0" => true,
        b"MM\0\x2a" => false,
        _ => return None,
    };
    let word = |d: &[u8], i: usize| {
        if le {
            u16le(d, i)
        } else {
            u16::from_be_bytes([d[i], d[i + 1]])
        }
    };
    let long = |d: &[u8], i: usize| if le { u32le(d, i) } else { be32(d, i) };
    let ifd0 = long(b, 4) as usize;
    let mut model = None;
    let mut date = None;
    let mut exif_ifd = None;
    let read_ascii = |entry: &[u8]| -> Option<String> {
        if word(entry, 2) != 2 {
            return None;
        }
        let cnt = long(entry, 4) as usize;
        if cnt == 0 || cnt > 128 {
            return None;
        }
        let slice = if cnt <= 4 {
            &entry[8..8 + cnt]
        } else {
            let off = long(entry, 8) as usize;
            b.get(off..off + cnt)?
        };
        let s = String::from_utf8_lossy(slice.split(|&c| c == 0).next().unwrap_or_default())
            .trim()
            .to_owned();
        (!s.is_empty()).then_some(s)
    };
    let scan_ifd = |off: usize, model: &mut Option<String>, date: &mut Option<String>, sub: &mut Option<usize>| {
        if off + 2 > b.len() {
            return;
        }
        let cnt = (word(b, off) as usize).min(256);
        if off + 2 + cnt * 12 > b.len() {
            return;
        }
        for e in b[off + 2..off + 2 + cnt * 12].as_chunks::<12>().0 {
            match word(e, 0) {
                0x0110 if model.is_none() => *model = read_ascii(e),
                0x0132 if date.is_none() => *date = read_ascii(e),
                0x9003 => *date = read_ascii(e).or_else(|| date.take()),
                0x8769 if sub.is_none() => *sub = Some(long(e, 8) as usize),
                _ => {}
            }
        }
    };
    scan_ifd(ifd0, &mut model, &mut date, &mut exif_ifd);
    if let Some(sub) = exif_ifd {
        let mut dummy = None;
        scan_ifd(sub, &mut model, &mut date, &mut dummy);
    }
    let clean_date = date.map(|d| {
        d.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(14)
            .collect::<String>()
    });
    match (clean_date.filter(|s| !s.is_empty()), model) {
        (Some(d), Some(m)) => Some(format!("{d}_{m}")),
        (Some(d), None) => Some(d),
        (None, Some(m)) => Some(m),
        _ => None,
    }
}
