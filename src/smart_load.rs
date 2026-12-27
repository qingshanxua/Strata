//! Read a damaged volume's existing directory through an in-memory boot region.
//! The overlay implements Read + Seek only. Catalogue items keep absolute source
//! offsets. Extraction reopens the original source and never substitutes bytes.
use crate::{
    browse::{Item, Listing},
    flow::*,
    media::Media,
    scan::Span,
};
use anyhow::{Context, Result, ensure};
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::Arc,
};

struct View<R> {
    inner: R,
    cursor: u64,
    start: u64,
    end: u64,
    boot: Vec<u8>,
}
impl<R: Read + Seek> View<R> {
    fn open(mut input: R, start: u64, boot: Vec<u8>) -> Result<Self> {
        let end = start
            .checked_add(boot.len() as u64)
            .context("引导区长度溢出")?;
        input.rewind()?;
        Ok(Self {
            inner: input,
            cursor: 0,
            start,
            end,
            boot,
        })
    }
}
impl<R: Read + Seek> Read for View<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        if b.is_empty() {
            return Ok(0);
        }
        if (self.start..self.end).contains(&self.cursor) {
            let i = (self.cursor - self.start) as usize;
            let n = b.len().min(self.boot.len() - i);
            b[..n].copy_from_slice(&self.boot[i..i + n]);
            self.inner.seek(SeekFrom::Start(self.cursor + n as u64))?;
            self.cursor += n as u64;
            return Ok(n);
        }
        let cap = if self.cursor < self.start {
            (self.start - self.cursor).min(b.len() as u64) as usize
        } else {
            b.len()
        };
        let n = self.inner.read(&mut b[..cap])?;
        self.cursor = self
            .cursor
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("逻辑位置溢出"))?;
        Ok(n)
    }
}
impl<R: Read + Seek> Seek for View<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.cursor = self.inner.seek(to)?;
        Ok(self.cursor)
    }
}
const EXT_CRC_TABLE: [u32; 256] = {
    let mut tab = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut v = i as u32;
        let mut j = 0;
        while j < 8 {
            v = (v >> 1) ^ if v & 1 == 1 { 0x82f6_3b78 } else { 0 };
            j += 1;
        }
        tab[i] = v;
        i += 1;
    }
    tab
};

fn ext_crc32c(mut seed: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        seed = EXT_CRC_TABLE[((seed as u8) ^ b) as usize] ^ (seed >> 8);
    }
    seed
}

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

struct ExtSuper {
    fs: &'static str,
    used_offset: u64,
    group_nr: u16,
    used_backup: bool,
    primary_sb: Vec<u8>,
}

fn validate_ext_sb(sb: &[u8], range_len: u64, offset_in_vol: u64) -> Option<ExtSuper> {
    if sb.len() != 1024 || le16(sb, 56) != 0xef53 {
        return None;
    }
    let compat = le32(sb, 92);
    let incompat = le32(sb, 96);
    let ro = le32(sb, 100);
    if incompat & 0x9 != 0 {
        return None;
    }
    let bits = le32(sb, 24);
    if bits > 6 {
        return None;
    }
    let block = 1024u64 << bits;
    let first = le32(sb, 20) as u64;
    let bpg = le32(sb, 32) as u64;
    let ipg = le32(sb, 40);
    let inodes = le32(sb, 0);
    let wide = incompat & 0x80 != 0;
    let mut blocks = le32(sb, 4) as u64;
    if wide {
        blocks |= (le32(sb, 336) as u64) << 32;
    }
    let inode_size = if le32(sb, 76) == 0 {
        128u64
    } else {
        le16(sb, 88) as u64
    };
    let desc_size = if wide { le16(sb, 254) as u64 } else { 32 };
    let cluster_ratio = if ro & 0x200 != 0 {
        let n = le32(sb, 28);
        if n < bits || n > 20 {
            return None;
        }
        1u64 << (n - bits)
    } else {
        1
    };
    if inodes < 2
        || first > 1
        || blocks <= first
        || bpg == 0
        || bpg > block * 8 * cluster_ratio
        || ipg == 0
        || ipg as u64 > block * 8
        || !(128..=block).contains(&inode_size)
        || !inode_size.is_power_of_two()
        || desc_size < if wide { 64 } else { 32 }
        || desc_size > block
        || !desc_size.is_power_of_two()
    {
        return None;
    }
    if (inodes as u64).div_ceil(ipg as u64) > (blocks - first).div_ceil(bpg) {
        return None;
    }
    if blocks.checked_mul(block)? > range_len {
        return None;
    }
    if ro & 0x400 != 0 {
        if sb[373] != 1 || ext_crc32c(!0, &sb[..1020]) != le32(sb, 1020) {
            return None;
        }
    }
    let group_nr = le16(sb, 90);
    let used_backup = offset_in_vol != 1024;
    if used_backup {
        // Backup superblock must sit at `(first + group_nr * bpg) * block`.
        if group_nr == 0 {
            return None;
        }
        let expected_off = (first + group_nr as u64 * bpg).checked_mul(block)?;
        if expected_off != offset_in_vol {
            return None;
        }
    }
    let fs = if incompat & (0x40 | 0x80 | 0x200 | 0x8000 | 0x10000) != 0
        || ro & (0x40 | 0x200 | 0x400) != 0
    {
        "ext4"
    } else if compat & 4 != 0 {
        "ext3"
    } else {
        "ext2"
    };
    let mut patched = sb.to_vec();
    if used_backup {
        // Normalize s_block_group_nr to 0 in the in-memory overlay and recompute CRC32C if enabled.
        patched[90..92].copy_from_slice(&0u16.to_le_bytes());
        if ro & 0x400 != 0 {
            let sum = ext_crc32c(!0, &patched[..1020]);
            patched[1020..1024].copy_from_slice(&sum.to_le_bytes());
        }
    }
    Some(ExtSuper {
        fs,
        used_offset: offset_in_vol,
        group_nr,
        used_backup,
        primary_sb: patched,
    })
}

fn probe_ext_superblock<R: Read + Seek>(r: &mut R, range: &Span, m: &Meter) -> Result<Option<ExtSuper>> {
    if range.len < 2048 {
        return Ok(None);
    }
    // 1. Check primary superblock at offset 1024.
    let primary = read_at(r, range.start + 1024, 1024)?;
    if let Some(v) = validate_ext_sb(&primary, range.len, 1024) {
        return Ok(Some(v));
    }
    // 2. Probe standard sparse/non-sparse backup superblock offsets across 1K/2K/4K block sizes.
    let mut candidates: Vec<u64> = Vec::new();
    for &(bs, first, bpg) in &[
        (1024u64, 1u64, 8192u64),
        (2048u64, 0u64, 16384u64),
        (4096u64, 0u64, 32768u64),
    ] {
        for g in [1u64, 3, 5, 7, 9, 25, 27, 49] {
            if let Some(off) = (first + g * bpg).checked_mul(bs) {
                if off + 1024 <= range.len && !candidates.contains(&off) {
                    candidates.push(off);
                }
            }
        }
    }
    // Also probe small-volume group-1 offsets (e.g. test images with smaller bpg).
    for step in [1024u64, 2048, 4096] {
        let first = u64::from(step == 1024);
        for bpg in [256u64, 512, 1024, 2048, 4096, 8192, 16384] {
            if let Some(off) = (first + bpg).checked_mul(step) {
                if off + 1024 <= range.len && !candidates.contains(&off) {
                    candidates.push(off);
                }
            }
        }
    }
    candidates.sort_unstable();
    for off in candidates {
        m.check()?;
        let sb = read_at(r, range.start + off, 1024)?;
        if let Some(v) = validate_ext_sb(&sb, range.len, off) {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

pub fn open(media: &Media, range: Span, limit: usize, m: &Meter) -> Result<Listing> {
    open_with_deleted(media, range, false, limit, m)
}

pub fn open_with_deleted(
    media: &Media,
    range: Span,
    include_deleted: bool,
    limit: usize,
    m: &Meter,
) -> Result<Listing> {
    m.check()?;
    Span::new(range.start, range.len, media.len)?;
    let ss = media.sector as u64;
    ensure!(
        matches!(ss, 512 | 4096) && range.start.is_multiple_of(ss) && range.len.is_multiple_of(ss),
        "请选择扇区对齐的分区或完整裸卷"
    );
    let mut r = media.source.open(m)?;
    m.begin("核对主备引导记录与超级块", 0, false);
    if let Ok(boot) = layout::catalogue_boot(
        &mut r,
        media.len,
        media.sector,
        range.start / ss,
        range.len / ss,
    ) {
        ensure!(
            boot.primary_lba == range.start / ss && boot.data.len() as u64 <= range.len,
            "引导映射超出卷"
        );
        m.check()?;
        let used_backup = boot.used_lba != boot.primary_lba;
        let mut view = View::open(r, range.start, boot.data)?;
        m.begin("智能加载 · 读取原目录结构", 0, false);
        let mut cat = volumes::scan_with_progress(
            &mut view,
            range.start,
            range.len,
            &volumes::ScanOptions {
                include_deleted,
                include_system: false,
                max_entries: limit.clamp(1, 500_000),
                ..Default::default()
            },
            &m.stop,
            |p| {
                if p.total_records > 0 {
                    m.progress(p.records, p.total_records);
                } else {
                    m.progress(p.entries as u64, 0);
                }
            },
        )?;
        m.check()?;
        ensure!(cat.info.fs == boot.fs, "目录识别与引导区类型不符");
        if used_backup {
            cat.warnings.insert(
                0,
                format!(
                    "从备用引导区 LBA {} 临时读取目录，源镜像保持原状。请先验证文件内容。",
                    boot.used_lba
                ),
            );
        }
        cat.warnings.extend(boot.warnings);
        if cat.truncated {
            cat.warnings
                .push("部分目录可能缺失，请检查扫描上限或使用深度扫描".into());
        }
        let origin = if used_backup { "备用" } else { "主" };
        cat.info.details.push((
            "目录引导来源".into(),
            format!("{origin}引导区 · LBA {}", boot.used_lba),
        ));
        let mut rows: Vec<_> = cat.entries.into_iter().map(Item::from_entry).collect();
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(Listing {
            rows: Arc::new(rows),
            source: format!("{} · {origin}引导区", boot.fs),
            warnings: cat.warnings,
            live: None,
            session: None,
            checkpoint: None,
            info: Some(cat.info),
        });
    }
    // Fallback: probe ext2/ext3/ext4 primary or backup superblock.
    if let Some(ext_sb) = probe_ext_superblock(&mut r, &range, m)? {
        let mut view = View::open(r, range.start + 1024, ext_sb.primary_sb)?;
        m.begin("智能加载 · 读取 ext 目录结构", 0, false);
        let mut cat = volumes::scan_with_progress(
            &mut view,
            range.start,
            range.len,
            &volumes::ScanOptions {
                include_deleted,
                include_system: false,
                max_entries: limit.clamp(1, 500_000),
                ..Default::default()
            },
            &m.stop,
            |p| {
                if p.total_records > 0 {
                    m.progress(p.records, p.total_records);
                } else {
                    m.progress(p.entries as u64, 0);
                }
            },
        )?;
        m.check()?;
        if ext_sb.used_backup {
            cat.warnings.insert(
                0,
                format!(
                    "主超级块受损，已从块组 {}（卷内偏移 {} B）备用超级块临时读取目录，源镜像保持原状。",
                    ext_sb.group_nr, ext_sb.used_offset
                ),
            );
        }
        if cat.truncated {
            cat.warnings
                .push("部分目录可能缺失，请检查扫描上限或使用深度扫描".into());
        }
        let origin = if ext_sb.used_backup {
            "备用超级块"
        } else {
            "主超级块"
        };
        cat.info.details.push((
            "目录引导来源".into(),
            format!("{origin} · 块组 {}", ext_sb.group_nr),
        ));
        let mut rows: Vec<_> = cat.entries.into_iter().map(Item::from_entry).collect();
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        return Ok(Listing {
            rows: Arc::new(rows),
            source: format!("{} · {origin}", ext_sb.fs),
            warnings: cat.warnings,
            live: None,
            session: None,
            checkpoint: None,
            info: Some(cat.info),
        });
    }
    anyhow::bail!(
        "未能确认 FAT32、exFAT、NTFS 引导记录或 ext2/3/4 主备超级块。可尝试残留 NTFS 或按类型恢复"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit;
    use std::{
        fs::{self, File},
        io::{Cursor, Write},
    };
    #[test]
    fn read_through_boundaries() -> Result<()> {
        let original = (0..=31u8).collect::<Vec<_>>();
        let mut overlay = View::open(Cursor::new(original.clone()), 13, vec![77; 8])?;
        let mut buf = vec![];
        overlay.read_to_end(&mut buf)?;
        let mut expected = original.clone();
        expected[13..21].fill(77);
        assert_eq!(buf, expected);
        for i in 0..=32 {
            overlay.seek(SeekFrom::End(i - 32))?;
            let mut cut = vec![];
            overlay.read_to_end(&mut cut)?;
            assert_eq!(cut, expected[i as usize..]);
        }
        assert_eq!(overlay.inner.into_inner(), original);
        Ok(())
    }
    #[test]
    fn catalogue_when_primary_is_missing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let m = Meter::default();
        for (fs, ss) in [
            ("FAT32", 512),
            ("exFAT", 512),
            ("exFAT", 4096),
            ("NTFS", 512),
        ] {
            let key = format!("{fs}-{ss}");
            let path = dir.path().join(format!("{key}.img"));
            let len = 64 << 20;
            let mut f = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?;
            f.set_len(len)?;
            edit::run(
                &mut f,
                len,
                ss,
                &[edit::Edit::Init(layout::Scheme::Gpt, 1, fs.into())],
                &m,
            )?;
            let d = layout::read(&mut f, len, ss)?;
            let boot = d.inspect_boot(&mut f, 1)?;
            let content = vec![0xb1u8; 56438];
            d.mkdir(&mut f, 1, "/文件夹")?;
            d.write_file(
                &mut f,
                1,
                "/文件夹/测试.bin",
                &mut Cursor::new(&content),
                content.len() as u64,
                |_, _| true,
            )?;
            let zone = Span::new(
                boot.primary_lba * ss as u64,
                d.partition(1)?.sectors * ss as u64,
                len,
            )?;
            let sector = read_at(&mut f, zone.start, ss as usize)?;
            let bpb_len = ss as usize * boot.sectors as usize;
            f.seek(SeekFrom::Start(zone.start))?;
            f.write_all(&vec![0; bpb_len])?;
            if fs == "NTFS" {
                // Lose both the normal boot record and MFT record 0. The
                // surviving MFT mirror can supply the data attribute.
                let mft = u64::from_le_bytes(sector[48..56].try_into().unwrap())
                    * sector[13] as u64
                    * ss as u64;
                f.seek(SeekFrom::Start(zone.start + mft))?;
                f.write_all(&[0; 1024])?;
                let strict = d.inspect_boot(&mut f, 1)?;
                assert!(!strict.repairable());
            }
            f.sync_all()?;
            let pre = hash_range(&mut f, 0, len, &m)?;
            let medium = Media::image(&path, Some(ss), None, &m)?;
            let items = open(&medium, zone.clone(), 5000, &m)?;
            assert!(items.source.contains("备用"));
            if fs == "NTFS" {
                assert!(items.warnings.iter().any(|q| q.contains("镜像记录")));
            }
            let row = items
                .rows
                .iter()
                .find(|v| v.path == "/文件夹/测试.bin")
                .context("文件目录异常")?;
            let out = dir.path().join(format!("{key}.bin"));
            row.export(&medium, &out, &m)?;
            assert_eq!(content, fs::read(out)?);
            assert_eq!(pre, hash_range(&mut f, 0, len, &m)?);
            f.seek(SeekFrom::Start(boot.backup_lba * ss as u64))?;
            f.write_all(&vec![0; bpb_len])?;
            f.sync_all()?;
            let damaged = Media::image(&path, Some(ss), None, &m)?;
            assert!(open(&damaged, zone, 5000, &m).is_err());
        }
        Ok(())
    }
}
