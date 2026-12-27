//! Overlap-safe extent moves and in-place FAT table growth/shrink with tail relocation.
use crate::{
    Disk, ResizeAssessment, ResizeBlocker, Scheme,
    format::{fail, fix_offset, zero},
    probe_volume,
    util::*,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Result, Seek, SeekFrom, Write};

const BUFFER: u64 = 2 * 1024 * 1024;

/// memmove semantics, in bounded chunks; choosing the wrong direction destroys
/// unread source bytes when the old and new extents overlap.
pub(crate) fn relocate(
    rw: &mut (impl Read + Write + Seek),
    from: u64,
    to: u64,
    len: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    if from == to || len == 0 {
        return Ok(());
    }
    let mut buf = vec![0; len.min(BUFFER) as usize];
    let mut done = 0;
    while done < len {
        progress(cb, done, len)?;
        let n = (len - done).min(BUFFER);
        let off = if to > from { len - done - n } else { done };
        rw.seek(SeekFrom::Start(from + off))?;
        rw.read_exact(&mut buf[..n as usize])?;
        put(rw, to + off, &buf[..n as usize])?;
        done += n;
    }
    Ok(())
}
impl Disk {
    /// Move all sectors of a partition and update common volume offsets. The old
    /// location is not erased. Save the modified table separately.
    pub fn move_partition(
        &mut self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
        new_start: u64,
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        let (p, from, len) = self.writable(number)?;
        let mut next = self.clone();
        let q = next.partition_mut(number)?;
        q.start = new_start;
        if q.logical {
            q.ebr = new_start.checked_sub(1)
        }
        next.validate()?;
        let s = u64::from(self.sector_size);
        let to = new_start * s;
        progress(&mut cb, 0, len)?;
        if from != to {
            let detected = probe_volume(rw, from + len, self.sector_size, p.start)?;
            let fs = detected.as_ref().map(|v| v.fs.as_str()).unwrap_or_default();
            ensure(
                p.fs.is_empty() || p.fs == fs,
                "待移动分区的文件系统已改变，请重新打开镜像",
            )?;
            ensure(
                !matches!(fs, "NTFS" | "FAT12" | "FAT16" | "FAT32")
                    || new_start <= u64::from(u32::MAX),
                "目标超出 BPB 隐藏扇区字段容量",
            )?;
            ensure(
                !matches!(fs, "BitLocker" | "LUKS" | "LVM2"),
                "此卷包含独立容器元数据，请保留原始起点",
            )?;
            if fs == "NTFS" {
                crate::ntfs::verify(
                    &mut Region::new(rw, from, len),
                    len,
                    self.sector_size,
                    0,
                    len,
                    &mut cb,
                )?;
            }
            if fs == "exFAT" {
                crate::exresize::verify(
                    &mut Region::new(rw, from, len),
                    len,
                    self.sector_size,
                    0,
                    len,
                    &mut cb,
                )?;
            }
            relocate(rw, from, to, len, &mut cb)?;
            let mut region = Region::new(rw, to, len);
            fix_offset(&mut region, self.sector_size, new_start, fs)?;
            if fs == "NTFS" {
                crate::ntfs::verify(&mut region, len, self.sector_size, len - 1, len, &mut cb)?;
            }
            if fs == "exFAT" {
                crate::exresize::verify(&mut region, len, self.sector_size, len - 1, len, &mut cb)?;
            }
            rw.flush()?;
            if !fs.is_empty() {
                let parsed = probe_volume(rw, to + len, self.sector_size, new_start)?;
                ensure(
                    parsed.as_ref().is_some_and(|v| v.fs == fs),
                    "移动后文件系统校验失败",
                )?;
            }
            next.partitions.sort_by_key(|p| p.start);
        }
        progress(&mut cb, len, len)?;
        *self = next;
        Ok(())
    }

    /// Resize the volume and its partition together. This method never
    /// misrepresents a partition-boundary-only change as an FS resize.
    pub fn resize(
        &mut self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
        new_sectors: u64,
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        let (p, offset, old_len) = self.writable(number)?;
        ensure(self.scheme != Scheme::Raw, "整卷镜像需要按文件长度调整")?;
        let mut next = self.clone();
        next.partition_mut(number)?.sectors = new_sectors;
        next.validate()?;
        let ss = self.sector_size;
        let s = u64::from(ss);
        let new_len = new_sectors * s;
        let total = old_len.max(new_len);
        progress(&mut cb, 0, total)?;
        if new_len != old_len {
            let current = probe_volume(rw, offset + old_len, ss, p.start)?;
            let fs = current.as_ref().map(|v| v.fs.as_str()).unwrap_or_default();
            ensure(
                p.fs.is_empty() || p.fs == fs,
                "待调整分区已经变化，请重新打开镜像",
            )?;
            match fs {
                "FAT12" | "FAT16" | "FAT32" => {
                    let mut region = Region::new(rw, offset, total);
                    resize_fat(&mut region, ss, old_len, new_len, &mut cb)?;
                }
                "exFAT" => {
                    let mut region = Region::new(rw, offset, total);
                    crate::exresize::resize(&mut region, ss, old_len, new_len, &mut cb)?;
                }
                "NTFS" => {
                    let mut region = Region::new(rw, offset, total);
                    crate::ntfs::resize(&mut region, ss, old_len, new_len, &mut cb)?;
                }
                "ext2" | "ext3" | "ext4" => {
                    let mut region = Region::new(rw, offset, total);
                    crate::extresize::resize(&mut region, ss, old_len, new_len, &mut cb)?;
                }
                "" => {
                    // Unknown data must never be truncated on the assumption it is free.
                    if old_len > new_len {
                        let mut pos = 0;
                        while pos < old_len {
                            progress(&mut cb, pos, total)?;
                            let take = BUFFER.min(old_len - pos);
                            let b = get(rw, offset + pos, take as usize)?;
                            ensure(b.iter().all(|&x| x == 0), "未识别分区含数据，禁止直接缩短")?;
                            pos += take;
                        }
                    }
                }
                _ => {
                    return Err(bad(format!(
                        "支持调整 FAT、exFAT、NTFS、ext2/3/4 或空分区，已保留 {fs} 边界"
                    )));
                }
            }
            rw.flush()?;
            if !fs.is_empty() {
                let fresh = probe_volume(rw, offset + new_len, ss, p.start)?
                    .ok_or_else(|| bad("调整后文件系统识别失败"))?;
                ensure(
                    fresh.fs == fs && fresh.fs_bytes == Some(new_len),
                    "调整后文件系统与分区容量不一致",
                )?;
                next.partition_mut(number)?.fs_bytes = fresh.fs_bytes;
            }
        }
        progress(&mut cb, total, total)?;
        *self = next;
        Ok(())
    }

    /// 调整分区大小前的只读安全可行性评估：计算最小可收缩扇区、右侧最大可扩展扇区、
    /// 待搬移数据量以及阻塞原因明细（覆盖 FAT12/16/32、exFAT、NTFS 与空分区）。
    pub fn assess_resize(
        &self,
        r: &mut (impl Read + Seek),
        number: u32,
        target_sectors: u64,
    ) -> Result<ResizeAssessment> {
        let p = self.partition(number)?;
        let ss = self.sector_size;
        let s = u64::from(ss);
        let right_free = self
            .free_ranges()
            .into_iter()
            .find(|(at, _)| *at == p.start + p.sectors)
            .map_or(0, |(_, n)| n);
        let max_sectors = p.sectors.saturating_add(right_free);
        let offset = p.start * s;
        let old_len = p.sectors * s;

        if self.scheme == Scheme::Raw {
            return Ok(ResizeAssessment {
                partition: number,
                fs: p.fs.clone(),
                current_sectors: p.sectors,
                target_sectors,
                min_sectors: p.sectors,
                max_sectors: p.sectors,
                feasible: false,
                relocation_bytes: 0,
                warnings: Vec::new(),
                blockers: vec![ResizeBlocker {
                    code: "RAW_VOLUME".into(),
                    detail: "整卷镜像无分区表，需按镜像文件长度调整".into(),
                    blocking_sector: None,
                }],
            });
        }

        let detected = probe_volume(r, offset + old_len, ss, p.start)?;
        let fs = detected
            .as_ref()
            .map(|v| v.fs.clone())
            .unwrap_or_default();
        let mut region = Region::new(r, offset, old_len);
        match fs.as_str() {
            "FAT12" | "FAT16" | "FAT32" => {
                assess_fat_resize(&mut region, number, ss, p.sectors, target_sectors, max_sectors)
            }
            "exFAT" => crate::exresize::assess_resize(
                &mut region,
                number,
                ss,
                p.sectors,
                target_sectors,
                max_sectors,
            ),
            "NTFS" => crate::ntfs::assess_resize(
                &mut region,
                number,
                ss,
                p.sectors,
                target_sectors,
                max_sectors,
            ),
            "ext2" | "ext3" | "ext4" => crate::extresize::assess_resize(
                &mut region,
                number,
                ss,
                p.sectors,
                target_sectors,
                max_sectors,
            ),
            "" => {
                let mut highest_nonzero = 0u64;
                let mut pos = 0u64;
                while pos < old_len {
                    let take = BUFFER.min(old_len - pos);
                    let buf = get(&mut region, pos, take as usize)?;
                    if let Some(last) = buf.iter().rposition(|&b| b != 0) {
                        highest_nonzero = (pos + last as u64) / s + 1;
                    }
                    pos += take;
                }
                let min_sectors = highest_nonzero.max(1);
                let mut blockers = Vec::new();
                if target_sectors == 0 || target_sectors < min_sectors {
                    blockers.push(ResizeBlocker {
                        code: "RAW_DATA_OCCUPIED".into(),
                        detail: format!(
                            "未识别分区在前 {min_sectors} 扇区含非零数据，禁止直接缩短至 {target_sectors} 扇区"
                        ),
                        blocking_sector: Some(min_sectors),
                    });
                }
                if target_sectors > max_sectors {
                    blockers.push(ResizeBlocker {
                        code: "TARGET_EXCEEDS_MAX".into(),
                        detail: format!("目标容量 {target_sectors} 超出右侧最大可用 {max_sectors} 扇区"),
                        blocking_sector: Some(max_sectors),
                    });
                }
                Ok(ResizeAssessment {
                    partition: number,
                    fs: String::new(),
                    current_sectors: p.sectors,
                    target_sectors,
                    min_sectors,
                    max_sectors,
                    feasible: blockers.is_empty(),
                    relocation_bytes: 0,
                    warnings: Vec::new(),
                    blockers,
                })
            }
            other => Ok(ResizeAssessment {
                partition: number,
                fs: other.to_owned(),
                current_sectors: p.sectors,
                target_sectors,
                min_sectors: p.sectors,
                max_sectors,
                feasible: false,
                relocation_bytes: 0,
                warnings: Vec::new(),
                blockers: vec![ResizeBlocker {
                    code: "FS_RESIZE_UNSUPPORTED".into(),
                    detail: format!("当前无损容量调整支持 FAT12/16/32、exFAT、NTFS、ext2/3/4 与空分区，已保留 {other} 边界"),
                    blocking_sector: None,
                }],
            }),
        }
    }
}

fn entry(raw: &[u8], idx: u64, bits: u64) -> u32 {
    let off = (idx * bits / 8) as usize;
    match bits {
        12 => {
            if idx.is_multiple_of(2) {
                u32::from(u16le(raw, off)) & 0xfff
            } else {
                u32::from(u16le(raw, off)) >> 4
            }
        }
        16 => u32::from(u16le(raw, off)),
        _ => u32le(raw, off) & 0x0fffffff,
    }
}

fn set_entry(raw: &mut [u8], idx: u64, bits: u64, val: u32) {
    let off = (idx * bits / 8) as usize;
    match bits {
        12 => {
            if idx.is_multiple_of(2) {
                raw[off] = (val & 0xff) as u8;
                raw[off + 1] = (raw[off + 1] & 0xf0) | (((val >> 8) & 0x0f) as u8);
            } else {
                raw[off] = (raw[off] & 0x0f) | (((val & 0x0f) << 4) as u8);
                raw[off + 1] = ((val >> 4) & 0xff) as u8;
            }
        }
        16 => w16(raw, off, val as u16),
        _ => {
            let high = u32le(raw, off) & 0xf000_0000;
            w32(raw, off, high | (val & 0x0fff_ffff));
        }
    }
}

pub(crate) fn pct(a: u64, b: u64, total: u64, base: u64, span: u64) -> u64 {
    ((u128::from(total) * (u128::from(base) * u128::from(b) + u128::from(span) * u128::from(a)))
        / (u128::from(b.max(1)) * 100)) as u64
}

struct FatLayoutInfo {
    kind: &'static str,
    bits: u64,
    copies: u64,
    reserved: u64,
    root_bytes: u64,
    fat_bytes: u64,
    data_base: u64,
    cluster: u64,
    old_count: u64,
    root_cluster: u32,
}

fn parse_fat_layout(boot: &[u8], ss: u32, old_len: u64) -> Result<FatLayoutInfo> {
    let s = u64::from(ss);
    let (kind, declared, cluster) = crate::probe::fat(boot).ok_or_else(|| bad("FAT 参数损坏"))?;
    ensure(
        u32::from(u16le(boot, 11)) == ss && declared <= old_len,
        "FAT 扇区尺寸或容量不匹配",
    )?;
    let bits = match kind {
        "FAT12" => 12,
        "FAT16" => 16,
        _ => 32,
    };
    if bits == 32 {
        ensure(
            u16le(boot, 40) & 0x80 == 0,
            "FAT32 禁用了表镜像，请先核实活动 FAT",
        )?;
    }
    let copies = u64::from(boot[16]);
    let reserved = u64::from(u16le(boot, 14)) * s;
    let root_bytes = align(u64::from(u16le(boot, 17)) * 32, s);
    let fat_bytes = if bits == 32 {
        u64::from(u32le(boot, 36))
    } else {
        u64::from(u16le(boot, 22))
    } * s;
    let data_base = reserved + copies * fat_bytes + root_bytes;
    let cluster = u64::from(cluster);
    let old_count = (declared - data_base) / cluster;
    let root_cluster = if bits == 32 { u32le(boot, 44) } else { 0 };
    Ok(FatLayoutInfo {
        kind,
        bits,
        copies,
        reserved,
        root_bytes,
        fat_bytes,
        data_base,
        cluster,
        old_count,
        root_cluster,
    })
}

/// 记录目录项所在的目录簇（None 表示 FAT12/16 固定根目录）与槽位偏移。
#[derive(Clone, Copy)]
struct FatDirSlot {
    dir_cluster: Option<u32>,
    slot_byte_in_cluster: u64,
    target_first_cluster: u32,
}

struct FatTreeMap {
    claimed: HashSet<u32>,
    dir_slots: Vec<FatDirSlot>,
    /// dir_first_cluster -> 直接子目录首簇列表（用于父目录首簇搬移时同步更新子目录的 `..` 条目）
    child_dirs: HashMap<u32, Vec<u32>>,
    /// 目录首簇集合（非固定根目录）
    dirs: HashSet<u32>,
}

fn scan_fat_tree(
    r: &mut (impl Read + Seek),
    info: &FatLayoutInfo,
    fat0: &[u8],
) -> Result<FatTreeMap> {
    let (eoc, bad_mark): (u32, u32) = match info.bits {
        12 => (0x0ff8, 0x0ff7),
        16 => (0xfff8, 0xfff7),
        _ => (0x0fff_fff8, 0x0fff_fff7),
    };
    let mut map = FatTreeMap {
        claimed: HashSet::new(),
        dir_slots: Vec::new(),
        child_dirs: HashMap::new(),
        dirs: HashSet::new(),
    };

    let follow = |start: u32, claimed: &mut HashSet<u32>| -> Result<Vec<u32>> {
        let mut chain = Vec::new();
        let mut cur = start;
        while cur != 0 {
            ensure(
                u64::from(cur) >= 2 && u64::from(cur) < info.old_count + 2,
                "FAT 簇链越界，拒绝搬移",
            )?;
            ensure(claimed.insert(cur), "FAT 存在交叉引用或循环簇链，拒绝搬移")?;
            chain.push(cur);
            let next = entry(fat0, u64::from(cur), info.bits);
            if next >= eoc {
                break;
            }
            ensure(
                next >= 2 && next != bad_mark && u64::from(next) < info.old_count + 2,
                "FAT 簇链断裂或包含坏簇，拒绝搬移",
            )?;
            cur = next;
        }
        Ok(chain)
    };

    // (dir_first_cluster: Option<u32>, is_root: bool)
    let mut queue: Vec<(Option<u32>, bool)> = if info.bits == 32 {
        map.dirs.insert(info.root_cluster);
        vec![(Some(info.root_cluster), true)]
    } else {
        vec![(None, true)]
    };

    let mut visited = HashSet::new();
    while let Some((dir_first, is_root)) = queue.pop() {
        let chunks: Vec<(Option<u32>, Vec<u8>)> = if let Some(fc) = dir_first {
            ensure(visited.insert(fc), "FAT 目录存在循环引用，拒绝搬移")?;
            let chain = follow(fc, &mut map.claimed)?;
            let mut v = Vec::with_capacity(chain.len());
            for c in chain {
                let off = info.data_base + (u64::from(c) - 2) * info.cluster;
                v.push((Some(c), get(r, off, info.cluster as usize)?));
            }
            v
        } else {
            let root_off = info.reserved + info.copies * info.fat_bytes;
            vec![(None, get(r, root_off, info.root_bytes as usize)?)]
        };

        'dir: for (chunk_cluster, data) in chunks {
            for (idx, slot) in data.as_chunks::<32>().0.iter().enumerate() {
                if slot[0] == 0x00 {
                    break 'dir;
                }
                if slot[0] == 0xe5 {
                    continue;
                }
                let attr = slot[11];
                if attr == 0x0f || attr & 0x08 != 0 {
                    continue;
                }
                if !is_root && (&slot[..11] == b".          " || &slot[..11] == b"..         ") {
                    continue;
                }
                let hi = if info.bits == 32 {
                    u32::from(u16le(slot, 20))
                } else {
                    0
                };
                let lo = u32::from(u16le(slot, 26));
                let fc = (hi << 16) | lo;
                let is_dir = attr & 0x10 != 0;
                if fc == 0 {
                    ensure(!is_dir, "FAT 子目录缺少起始簇，拒绝搬移")?;
                    continue;
                }
                map.dir_slots.push(FatDirSlot {
                    dir_cluster: chunk_cluster,
                    slot_byte_in_cluster: idx as u64 * 32,
                    target_first_cluster: fc,
                });
                if is_dir {
                    map.dirs.insert(fc);
                    if let Some(parent_fc) = dir_first
                        && !is_root
                    {
                        map.child_dirs.entry(parent_fc).or_default().push(fc);
                    }
                    queue.push((Some(fc), false));
                } else {
                    follow(fc, &mut map.claimed)?;
                }
            }
        }
    }
    Ok(map)
}

fn assess_fat_resize(
    r: &mut (impl Read + Seek),
    partition: u32,
    ss: u32,
    current_sectors: u64,
    target_sectors: u64,
    max_sectors: u64,
) -> Result<ResizeAssessment> {
    let s = u64::from(ss);
    let old_len = current_sectors * s;
    let boot = get(r, 0, ss as usize)?;
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    let info = match parse_fat_layout(&boot, ss, old_len) {
        Ok(v) => v,
        Err(e) => {
            blockers.push(ResizeBlocker {
                code: "FAT_INVALID".into(),
                detail: e.to_string(),
                blocking_sector: Some(0),
            });
            return Ok(ResizeAssessment {
                partition,
                fs: "FAT".into(),
                current_sectors,
                target_sectors,
                min_sectors: current_sectors,
                max_sectors,
                feasible: false,
                relocation_bytes: 0,
                warnings,
                blockers,
            });
        }
    };

    let mut used = 0u64;
    let mut tail_used = 0u64;
    let spc = info.cluster / s;
    let target_len = target_sectors.saturating_mul(s);
    let target_clusters = target_len
        .saturating_sub(info.data_base)
        .checked_div(info.cluster)
        .unwrap_or(0);
    let (bad_mark, type_min_clusters, type_max_clusters): (u32, u64, u64) = match info.bits {
        12 => (0x0ff7, 1, 4084),
        16 => (0xfff7, 4085, 65524),
        _ => (0x0fff_fff7, 65525, 0x0fff_fff5),
    };

    if info.fat_bytes <= 128 << 20 {
        let fat0 = get(r, info.reserved, info.fat_bytes as usize)?;
        if info.copies >= 2 {
            let fat1 = get(r, info.reserved + info.fat_bytes, info.fat_bytes as usize)?;
            if fat0 != fat1 {
                blockers.push(ResizeBlocker {
                    code: "FAT_COPY_MISMATCH".into(),
                    detail: "两个 FAT 分配表副本不一致，无法安全调整".into(),
                    blocking_sector: Some(info.reserved / s),
                });
            }
        }
        for c in 2..(info.old_count + 2) {
            let v = entry(&fat0, c, info.bits);
            if v != 0 && v != bad_mark {
                used += 1;
                if c > target_clusters + 1 {
                    tail_used += 1;
                }
            }
        }
        if tail_used > 0
            && let Err(e) = scan_fat_tree(r, &info, &fat0)
        {
            blockers.push(ResizeBlocker {
                code: "FAT_TREE_INCONSISTENT".into(),
                detail: format!("尾部搬移前置目录校验失败：{e}"),
                blocking_sector: None,
            });
        }
    } else {
        blockers.push(ResizeBlocker {
            code: "FAT_TOO_LARGE".into(),
            detail: "FAT 表超过 128 MiB 在线评估上限".into(),
            blocking_sector: None,
        });
    }

    let min_clusters = type_min_clusters.max(used.saturating_add(4));
    let min_sectors = ((info.data_base + min_clusters * info.cluster).div_ceil(s))
        .min(current_sectors);
    let max_by_type = ((info.data_base + type_max_clusters * info.cluster) / s)
        .min(u64::from(u32::MAX));
    let eff_max = max_sectors.min(max_by_type);

    if target_sectors < min_sectors {
        blockers.push(ResizeBlocker {
            code: "FAT_BELOW_MIN".into(),
            detail: format!(
                "目标容量 {target_sectors} 扇区低于 {} 类型与已用数据安全下限 {min_sectors} 扇区",
                info.kind
            ),
            blocking_sector: Some(min_sectors),
        });
    }
    if target_sectors > eff_max {
        blockers.push(ResizeBlocker {
            code: "FAT_ABOVE_MAX".into(),
            detail: format!(
                "目标容量 {target_sectors} 扇区超出右侧空间或 {} 最大容量限制 {eff_max} 扇区",
                info.kind
            ),
            blocking_sector: Some(eff_max),
        });
    }
    let relocation_bytes = if target_sectors < current_sectors {
        tail_used.saturating_mul(info.cluster)
    } else {
        0
    };
    if relocation_bytes > 0 {
        warnings.push(format!(
            "缩小 {} 分区将自动搬移尾部 {tail_used} 个簇（{} 字节）并同步目录与双 FAT 表",
            info.kind, relocation_bytes
        ));
    }
    let _ = spc;
    Ok(ResizeAssessment {
        partition,
        fs: info.kind.to_owned(),
        current_sectors,
        target_sectors,
        min_sectors,
        max_sectors: eff_max,
        feasible: blockers.is_empty(),
        relocation_bytes,
        warnings,
        blockers,
    })
}

fn write_fat_entry_first_cluster(
    rw: &mut (impl Read + Write + Seek),
    pos: u64,
    new_cluster: u32,
    fat32: bool,
) -> Result<()> {
    let mut slot = get(rw, pos, 32)?;
    if fat32 {
        w16(&mut slot, 20, (new_cluster >> 16) as u16);
    }
    w16(&mut slot, 26, new_cluster as u16);
    put(rw, pos, &slot)
}

fn patch_dot_entry(
    rw: &mut (impl Read + Write + Seek),
    cluster_off: u64,
    cluster_size: usize,
    name11: &[u8; 11],
    new_cluster: u32,
    fat32: bool,
) -> Result<()> {
    let mut data = get(rw, cluster_off, cluster_size)?;
    for (idx, slot) in data.as_chunks_mut::<32>().0.iter_mut().enumerate() {
        if slot[0] == 0 {
            break;
        }
        if &slot[..11] == name11 && slot[11] & 0x10 != 0 {
            if fat32 {
                w16(slot, 20, (new_cluster >> 16) as u16);
            }
            w16(slot, 26, new_cluster as u16);
            put(rw, cluster_off + idx as u64 * 32, slot)?;
            return Ok(());
        }
    }
    Ok(())
}

fn resize_fat(
    rw: &mut (impl Read + Write + Seek),
    ss: u32,
    old_len: u64,
    new_len: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let s = u64::from(ss);
    let mut boot = get(rw, 0, ss as usize)?;
    let info = parse_fat_layout(&boot, ss, old_len)?;
    let bits = info.bits;
    let copies = info.copies;
    let reserved = info.reserved;
    let root = info.root_bytes;
    let old_fat = info.fat_bytes;
    let old_base = reserved + copies * old_fat;
    let cluster = info.cluster;
    let old_count = info.old_count;
    let declared = old_base + root + old_count * cluster;

    let sectors = new_len / s;
    ensure(sectors <= u64::from(u32::MAX), "FAT 卷超出 32 位扇区限制")?;
    ensure(new_len > old_base + root, "目标长度不足以容纳元数据")?;
    let mut lo = old_fat / s;
    let mut hi = (new_len - reserved - root) / copies / s;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let clusters = (new_len - reserved - root - mid * copies * s) / cluster;
        if mid * s * 8 >= (clusters + 2) * bits {
            hi = mid
        } else {
            lo = mid + 1
        }
    }
    let new_fat = lo * s;
    let new_base = reserved + copies * new_fat;
    ensure(new_base + root + cluster <= new_len, "分区容量不足")?;
    let count = (new_len - new_base - root) / cluster;
    let in_range = match bits {
        12 => (1..=4084).contains(&count),
        16 => (4085..=65524).contains(&count),
        _ => (65525..=0x0fff_fff5).contains(&count),
    };
    ensure(in_range, "调整会跨越 FAT 类型边界，请重新选择容量")?;
    ensure(
        bits == 32 || new_fat / s <= u64::from(u16::MAX),
        "FAT 表长度越界",
    )?;

    let total = old_len.max(new_len);
    let mut used = 0u64;
    let mut tail_allocated: Vec<u32> = Vec::new();
    let mut cursor = 0;
    let boundary = match bits {
        12 => 0xff0,
        16 => 0xfff0,
        _ => 0x0fff_fff0,
    };
    let bad_mark: u32 = match bits {
        12 => 0x0ff7,
        16 => 0xfff7,
        _ => 0x0fff_fff7,
    };

    // 1. 全量预检两个 FAT 副本一致性与越界指针
    while cursor < old_fat {
        progress(cb, pct(cursor, old_fat, total, 0, 15), total)?;
        let take = (old_fat - cursor).min(BUFFER);
        let buf = get(rw, reserved + cursor, take as usize)?;
        if copies == 2 {
            ensure(
                get(rw, reserved + old_fat + cursor, take as usize)? == buf,
                "两个 FAT 表不一致，拒绝调整",
            )?
        }
        let from = cursor * 8 / bits;
        let intersect = (take * 8 / bits).min((old_count + 2).saturating_sub(from));
        for i in 0..intersect {
            let c = i + from;
            if c < 2 {
                continue;
            }
            let val = entry(&buf, i, bits);
            if val != 0 {
                if val == bad_mark {
                    if c <= count + 1 {
                        used += 1;
                    }
                    continue;
                }
                ensure(
                    val >= boundary || (val >= 2 && u64::from(val) <= old_count + 1),
                    "FAT 簇链越界，拒绝调整",
                )?;
                if c > count + 1 {
                    tail_allocated.push(c as u32);
                }
                used += 1;
            }
        }
        cursor += take;
    }

    // 2. 若缩小区间内存在尾部已用簇，执行安全的 FAT 尾部数据簇搬移（源/目标簇集完全不相交）
    let mut relocated_tail = false;
    if !tail_allocated.is_empty() {
        ensure(
            old_fat <= 128 << 20 && new_fat == old_fat,
            "带尾部搬移的 FAT 缩小超过 128 MiB 表限制",
        )?;
        let old_fat_raw = get(rw, reserved, old_fat as usize)?;
        let tree = scan_fat_tree(rw, &info, &old_fat_raw)?;
        for &c in &tail_allocated {
            ensure(
                tree.claimed.contains(&c),
                "缩小区域中存在未关联目录项的孤立簇，请先执行一致性检查",
            )?;
        }
        // 在低区 2..=count+1 中收集足够数量的空闲簇
        let mut low_free = Vec::with_capacity(tail_allocated.len());
        for c in 2..=(count + 1) {
            if entry(&old_fat_raw, c, bits) == 0 {
                low_free.push(c as u32);
                if low_free.len() == tail_allocated.len() {
                    break;
                }
            }
        }
        ensure(
            low_free.len() == tail_allocated.len(),
            "目标容量不足以容纳现有文件与目录数据",
        )?;
        let mut remap: HashMap<u32, u32> = HashMap::with_capacity(tail_allocated.len());
        for (&old_c, &new_c) in tail_allocated.iter().zip(&low_free) {
            remap.insert(old_c, new_c);
        }

        // 先逐簇复制并逐字节回读校验（低区目标均为空闲簇，绝不破坏任何在用簇）
        let mut buf = vec![0u8; cluster as usize];
        let mut check = vec![0u8; cluster as usize];
        let total_moves = tail_allocated.len() as u64;
        for (idx, (&old_c, &new_c)) in tail_allocated.iter().zip(&low_free).enumerate() {
            progress(cb, pct(idx as u64, total_moves, total, 15, 50), total)?;
            let src_off = info.data_base + (u64::from(old_c) - 2) * cluster;
            let dst_off = info.data_base + (u64::from(new_c) - 2) * cluster;
            rw.seek(SeekFrom::Start(src_off))?;
            rw.read_exact(&mut buf)?;
            put(rw, dst_off, &buf)?;
            rw.seek(SeekFrom::Start(dst_off))?;
            rw.read_exact(&mut check)?;
            ensure(buf == check, "搬移 FAT 尾部簇后回读不一致")?;
        }

        // 更新所有指向被搬移首簇的目录项（在每个目录的最终簇位置上修改）
        let fat32 = bits == 32;
        for item in &tree.dir_slots {
            if let Some(&new_target) = remap.get(&item.target_first_cluster) {
                let entry_pos = if let Some(dc) = item.dir_cluster {
                    let final_dc = remap.get(&dc).copied().unwrap_or(dc);
                    info.data_base + (u64::from(final_dc) - 2) * cluster + item.slot_byte_in_cluster
                } else {
                    reserved + copies * old_fat + item.slot_byte_in_cluster
                };
                write_fat_entry_first_cluster(rw, entry_pos, new_target, fat32)?;
            }
        }

        // 若目录首簇被搬移，更新其自身的 `.` 条目及全部直接子目录的 `..` 条目
        for (&old_dir, &new_dir) in &remap {
            if !tree.dirs.contains(&old_dir) {
                continue;
            }
            if fat32 && old_dir == info.root_cluster {
                w32(&mut boot, 44, new_dir);
                continue;
            }
            let dir_off = info.data_base + (u64::from(new_dir) - 2) * cluster;
            patch_dot_entry(rw, dir_off, cluster as usize, b".          ", new_dir, fat32)?;
            if let Some(children) = tree.child_dirs.get(&old_dir) {
                for &child_fc in children {
                    let final_child = remap.get(&child_fc).copied().unwrap_or(child_fc);
                    let child_off = info.data_base + (u64::from(final_child) - 2) * cluster;
                    patch_dot_entry(
                        rw,
                        child_off,
                        cluster as usize,
                        b"..         ",
                        new_dir,
                        fat32,
                    )?;
                }
            }
        }

        // 在内存中构建全新 FAT 表（保证旧链指针精确映射，截断区清零）
        let mut new_fat_raw = old_fat_raw.clone();
        for (&old_c, &new_c) in &remap {
            let orig_next = entry(&old_fat_raw, u64::from(old_c), bits);
            let mapped_next = if orig_next < boundary && orig_next >= 2 {
                remap.get(&orig_next).copied().unwrap_or(orig_next)
            } else {
                orig_next
            };
            set_entry(&mut new_fat_raw, u64::from(new_c), bits, mapped_next);
            set_entry(&mut new_fat_raw, u64::from(old_c), bits, 0);
        }
        for c in 2..=(count + 1) {
            if remap.values().any(|&v| u64::from(v) == c) {
                continue;
            }
            let cur = entry(&old_fat_raw, c, bits);
            if cur >= 2
                && cur < boundary
                && let Some(&new_next) = remap.get(&cur)
            {
                set_entry(&mut new_fat_raw, c, bits, new_next);
            }
        }
        // 写回所有 FAT 副本（尾部超出新簇数的填充随后统一清零）
        for copy in (0..copies).rev() {
            put(rw, reserved + copy * new_fat, &new_fat_raw)?;
        }
        relocated_tail = true;
    } else if bits == 32 {
        ensure(
            u64::from(u32le(&boot, 44)) <= count + 1,
            "根目录将超出调整后的数据区",
        )?;
    }

    if new_fat > old_fat {
        let len = declared - old_base;
        ensure(new_base + len <= new_len, "移动 FAT 数据区后空间不足")?;
        relocate(rw, old_base, new_base, len, &mut |a, b| {
            cb(pct(a, b, total, 15, 65), total)
        })?;
    }
    let meaningful = ((old_count.min(count) + 2) * bits).div_ceil(8);
    for copy in (0..copies).rev() {
        let base = reserved + copy * new_fat;
        if copy != 0 && !relocated_tail {
            relocate(rw, reserved, base, meaningful, &mut |a, b| {
                cb(pct(a, b, total, 80, 8), total)
            })?;
        }
        if bits == 12 && !(old_count.min(count) + 2).is_multiple_of(2) {
            let pos = base + meaningful - 1;
            let byte = get(rw, pos, 1)?[0] & 15;
            put(rw, pos, &[byte])?;
        }
        zero(rw, base + meaningful, new_fat - meaningful, &mut |a, b| {
            cb(pct(a, b, total, if copy > 0 { 88 } else { 93 }, 5), total)
        })?;
    }
    if bits != 32 && sectors <= u64::from(u16::MAX) {
        w16(&mut boot, 19, sectors as u16);
        w32(&mut boot, 32, 0)
    } else {
        w16(&mut boot, 19, 0);
        w32(&mut boot, 32, sectors as u32)
    }
    if bits == 32 {
        w32(&mut boot, 36, (new_fat / s) as u32);
        let backup = u64::from(u16le(&boot, 50));
        let info_sec = u64::from(u16le(&boot, 48));
        let has_backup = backup != 0 && backup != 0xffff;
        if has_backup {
            ensure(backup * s < reserved, "备份引导位置错误")?;
            put(rw, backup * s, &boot)?
        }
        if info_sec != 0 && info_sec != 0xffff {
            ensure(info_sec * s < reserved && info_sec != backup, "FSInfo 位置错误")?;
            let mut fsi = get(rw, info_sec * s, ss as usize)?;
            ensure(
                u32le(&fsi, 0) == 0x41615252 && u32le(&fsi, 484) == 0x61417272,
                "FSInfo 签名无效",
            )?;
            w32(&mut fsi, 488, count.saturating_sub(used) as u32);
            w32(&mut fsi, 492, u32::MAX);
            put(rw, info_sec * s, &fsi)?;
            if has_backup && (backup + info_sec) * s < reserved {
                put(rw, (backup + info_sec) * s, &fsi)?
            }
        }
    } else {
        w16(&mut boot, 22, (new_fat / s) as u16)
    }
    put(rw, 0, &boot)?;
    rw.flush()?;
    if relocated_tail {
        let mut reader =
            ferrosys::fat::Reader::open(Region::new(rw, 0, new_len)).map_err(fail)?;
        reader.verify_tables().map_err(fail)?;
        let report = reader.scan();
        ensure(
            !report.is_truncated()
                && report.source_failures().is_empty()
                && report.anomalies().is_empty(),
            "FAT 尾部搬移后独立一致性校验未通过",
        )?;
    }
    Ok(())
}
