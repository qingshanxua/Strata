//! Read-only BitLocker (`-FVE-FS-`) critical metadata structure validator
//! and offline structural backup. Never reads, guesses, or stores user keys.
use crate::{flow::*, media::Media, scan::Span};
use anyhow::{Result, ensure};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use std::path::Path;

const BITLOCKER_OEM: &[u8; 8] = b"-FVE-FS-";
const FVE_META_MAGIC: &[u8; 8] = b"-FVE-FS-";
const MAX_META_COPY_BYTES: usize = 65536;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FveCopyStatus {
    pub index: usize,
    pub offset: u64,
    pub size: usize,
    pub version: u16,
    pub valid_magic: bool,
    pub sha256: String,
    pub note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BitLockerStructureReport {
    pub volume_start: u64,
    pub volume_bytes: u64,
    pub sector_size: u32,
    pub valid_vbr: bool,
    pub valid_copies: usize,
    pub copies: Vec<FveCopyStatus>,
    pub vbr_sha256: String,
    pub warnings: Vec<String>,
    pub boundary_note: String,
}

#[derive(Serialize, Deserialize)]
struct StructuralBackupFile {
    format: String,
    report: BitLockerStructureReport,
    vbr_b64: String,
    copies_b64: Vec<(usize, u64, String)>,
}

/// Inspect a BitLocker (`-FVE-FS-`) volume's VBR and three FVE metadata blocks
/// (VBR offsets 0xA0 / 0xA8 / 0xB0) strictly read-only.
pub fn inspect_bitlocker_metadata<R: Read + Seek>(
    r: &mut R,
    start: u64,
    len: u64,
) -> Result<BitLockerStructureReport> {
    ensure!(len >= 4096, "卷长度小于 4096 字节，无法包含 BitLocker 结构");
    let vbr = read_at(r, start, 512)?;
    ensure!(
        &vbr[3..11] == BITLOCKER_OEM,
        "卷引导扇区 OEM 标识并非 -FVE-FS-（非 BitLocker 卷）"
    );
    let sector_size = u16::from_le_bytes(vbr[11..13].try_into()?) as u32;
    let valid_vbr = vbr[510..512] == [0x55, 0xaa]
        && matches!(sector_size, 512 | 1024 | 2048 | 4096);
    let mut warnings = Vec::new();
    if !valid_vbr {
        warnings.push("BitLocker VBR 引导签尾或扇区大小异常".into());
    }
    let vbr_sha256 = hex(&Sha256::digest(&vbr));

    // Standard Windows BitLocker VBR records three FVE metadata offsets at 0xA0, 0xA8, 0xB0.
    let offsets = [
        u64::from_le_bytes(vbr[0xA0..0xA8].try_into()?),
        u64::from_le_bytes(vbr[0xA8..0xB0].try_into()?),
        u64::from_le_bytes(vbr[0xB0..0xB8].try_into()?),
    ];
    let mut copies = Vec::with_capacity(3);
    let mut valid_copies = 0usize;

    for (idx, off) in offsets.into_iter().enumerate() {
        if off == 0 || off + 64 > len {
            warnings.push(format!("FVE 元数据副本 #{idx} 偏移无效或超出卷边界 (0x{off:X})"));
            copies.push(FveCopyStatus {
                index: idx,
                offset: off,
                size: 0,
                version: 0,
                valid_magic: false,
                sha256: String::new(),
                note: "偏移为零或超出卷边界".into(),
            });
            continue;
        }
        let hdr = read_at(r, start + off, 64)?;
        let valid_magic = &hdr[0..8] == FVE_META_MAGIC;
        let meta_size = u16::from_le_bytes(hdr[8..10].try_into()?) as usize;
        let version = u16::from_le_bytes(hdr[10..12].try_into()?);
        let read_len = if valid_magic && (64..=MAX_META_COPY_BYTES).contains(&meta_size) {
            meta_size.min((len - off) as usize)
        } else {
            4096usize.min((len - off) as usize)
        };
        let block = read_at(r, start + off, read_len)?;
        let sha = hex(&Sha256::digest(&block));
        let note = if valid_magic {
            valid_copies += 1;
            format!("有效 FVE 元数据块 (v{version}, {read_len} B)")
        } else {
            warnings.push(format!("FVE 元数据副本 #{idx} 魔数不匹配"));
            "魔数不匹配（可能受损或非标准布局）".into()
        };
        copies.push(FveCopyStatus {
            index: idx,
            offset: off,
            size: read_len,
            version,
            valid_magic,
            sha256: sha,
            note,
        });
    }

    if valid_copies == 0 {
        warnings.push("未发现任何通过魔数核验的 FVE 元数据副本".into());
    } else if valid_copies < 3 {
        warnings.push(format!("仅 {valid_copies}/3 份 FVE 元数据副本完好，建议尽快备份整卷"));
    }

    Ok(BitLockerStructureReport {
        volume_start: start,
        volume_bytes: len,
        sector_size,
        valid_vbr,
        valid_copies,
        copies,
        vbr_sha256,
        warnings,
        boundary_note: "仅执行只读关键元数据体检与结构存证，不读取、不推断、不保存用户解锁密钥或恢复密码".into(),
    })
}

/// Save a self-describing, SHA-256 verified offline backup of BitLocker VBR and
/// all readable FVE metadata copies into a new JSON artifact.
pub fn backup_bitlocker_structures(
    media: &Media,
    span: &Span,
    out: &Path,
    m: &Meter,
) -> Result<BitLockerStructureReport> {
    Span::new(span.start, span.len, media.len)?;
    media.source.protect(out)?;
    m.check()?;
    m.begin("读取并核验 BitLocker 关键结构", 4, false);
    let mut r = media.source.open(m)?;
    let report = inspect_bitlocker_metadata(&mut r, span.start, span.len)?;
    let engine = base64::engine::general_purpose::STANDARD;
    let vbr = read_at(&mut r, span.start, 4096.min(span.len as usize))?;
    let mut copies_b64 = Vec::new();
    for (i, c) in report.copies.iter().enumerate() {
        m.check()?;
        if c.size > 0 && c.offset + c.size as u64 <= span.len {
            let data = read_at(&mut r, span.start + c.offset, c.size)?;
            ensure!(
                hex(&Sha256::digest(&data)) == c.sha256,
                "FVE 元数据副本读取前后不一致"
            );
            copies_b64.push((c.index, c.offset, engine.encode(&data)));
        }
        m.progress((i + 2) as u64, 4);
    }
    let payload = StructuralBackupFile {
        format: "strata-bitlocker-fve-meta-v1".into(),
        report: report.clone(),
        vbr_b64: engine.encode(&vbr),
        copies_b64,
    };
    let encoded = serde_json::to_vec_pretty(&payload)?;
    save(out, &encoded)?;
    m.progress(4, 4);
    Ok(report)
}
