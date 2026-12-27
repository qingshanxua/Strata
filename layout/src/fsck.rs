//! 只读文件系统一致性深度检查引擎。
//! 支持 FAT12/16/32、exFAT、NTFS 与 ext2/3/4，返回分级错误报告与修复建议。
use crate::{Disk, format::exfat_checksum, probe_volume, util::*};
use fs_ntfs::{
    attr_io::{AttrType, find_attribute},
    block_io::BlockIo,
    data_runs::decode_runs,
    fsck as ntfs_fsck,
    mft_bitmap::{self, MftBitmapLayout},
    mft_inventory::{InventoryCursor, inventory_batch_io},
    mft_io::{read_boot_params_io, read_mft_record_io},
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Result, Seek, SeekFrom};

/// 问题严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

/// 单条文件系统一致性检查发现。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsFinding {
    pub severity: Severity,
    pub code: String,
    pub message: String,
    pub location: Option<String>,
    pub suggestion: String,
}

/// 一致性检查统计汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsCheckSummary {
    pub critical: usize,
    pub warnings: usize,
    pub info: usize,
    pub files_checked: u64,
    pub directories_checked: u64,
    pub orphan_clusters: u64,
    pub cross_linked_clusters: u64,
    pub bad_clusters: u64,
}

/// 文件系统只读深度体检报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsCheckReport {
    pub fs: String,
    pub healthy: bool,
    pub summary: FsCheckSummary,
    pub findings: Vec<FsFinding>,
}

impl FsCheckReport {
    fn new(fs: impl Into<String>) -> Self {
        Self {
            fs: fs.into(),
            healthy: true,
            summary: FsCheckSummary::default(),
            findings: Vec::new(),
        }
    }

    fn push(
        &mut self,
        severity: Severity,
        code: impl Into<String>,
        message: impl Into<String>,
        location: Option<String>,
        suggestion: impl Into<String>,
    ) {
        match severity {
            Severity::Critical => {
                self.summary.critical += 1;
                self.healthy = false;
            }
            Severity::Warning => {
                self.summary.warnings += 1;
                self.healthy = false;
            }
            Severity::Info => {
                self.summary.info += 1;
            }
        }
        if self.findings.len() < 4096 {
            self.findings.push(FsFinding {
                severity,
                code: code.into(),
                message: message.into(),
                location,
                suggestion: suggestion.into(),
            });
        }
    }
}

/// 对独立卷区间执行只读文件系统一致性深度检查。
pub fn check_volume(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
    start: u64,
    sectors: u64,
    mut cb: impl FnMut(u64, u64) -> bool,
) -> Result<FsCheckReport> {
    let n = geometry(size, sector_size)?;
    ensure(
        start < n && sectors > 0 && sectors <= n - start,
        "待检查分区范围超出镜像",
    )?;
    let s = u64::from(sector_size);
    let offset = start * s;
    let bytes = sectors * s;
    progress(&mut cb, 0, 100)?;
    let probed = probe_volume(r, offset + bytes, sector_size, start)?;
    let fs_name = match probed {
        Some(v) => v.fs,
        None => {
            // 主引导区或主超级块校验失败时，回退至主备引导探针或 ext 超级块魔数以便输出精确诊断
            if let Ok(cat) = crate::boot::catalogue_boot(r, size, sector_size, start, sectors) {
                cat.fs
            } else if bytes >= 2048
                && let Ok(sb) = get(&mut Region::new(r, offset, bytes), 1024, 1024)
                && u16le(&sb, 56) == 0xef53
            {
                let incompat = u32le(&sb, 96);
                let ro_compat = u32le(&sb, 100);
                let compat = u32le(&sb, 92);
                if incompat & (0x40 | 0x80 | 0x200) != 0 || ro_compat & 0x400 != 0 {
                    "ext4".to_owned()
                } else if compat & 4 != 0 {
                    "ext3".to_owned()
                } else {
                    "ext2".to_owned()
                }
            } else {
                let mut report = FsCheckReport::new("RAW");
                report.push(
                    Severity::Critical,
                    "FS_UNRECOGNIZED",
                    "未识别到受支持的文件系统签名，卷首或超级块可能已损坏",
                    Some(format!("LBA {start}")),
                    "建议先使用引导区检查或数据恢复扫描确认分区内文件",
                );
                progress(&mut cb, 100, 100)?;
                return Ok(report);
            }
        }
    };

    let mut region = Region::new(r, offset, bytes);
    let report = match fs_name.as_str() {
        "FAT12" | "FAT16" | "FAT32" => check_fat(&mut region, bytes, sector_size, &fs_name, &mut cb)?,
        "exFAT" => check_exfat(&mut region, bytes, sector_size, &mut cb)?,
        "NTFS" => check_ntfs(&mut region, bytes, sector_size, &mut cb)?,
        "ext2" | "ext3" | "ext4" => check_ext(&mut region, bytes, &fs_name, &mut cb)?,
        other => {
            let mut rep = FsCheckReport::new(other);
            rep.push(
                Severity::Info,
                "FS_CHECK_UNSUPPORTED",
                format!("当前只读一致性深度体检覆盖 FAT12/16/32、exFAT、NTFS 与 ext2/3/4，{other} 仅完成基础头识别"),
                Some(format!("LBA {start}")),
                "可使用对应系统原生工具做进一步校验",
            );
            rep
        }
    };
    progress(&mut cb, 100, 100)?;
    Ok(report)
}

impl Disk {
    /// 对指定分区执行只读文件系统一致性深度体检。
    pub fn check_filesystem(
        &self,
        r: &mut (impl Read + Seek),
        number: u32,
        cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<FsCheckReport> {
        let p = self.partition(number)?;
        check_volume(r, self.size, self.sector_size, p.start, p.sectors, cb)
    }
}

fn fat_val(raw: &[u8], idx: u64, bits: u64) -> u32 {
    let off = (idx * bits / 8) as usize;
    match bits {
        12 => {
            if idx.is_multiple_of(2) {
                u32::from(u16le(raw, off)) & 0x0fff
            } else {
                u32::from(u16le(raw, off)) >> 4
            }
        }
        16 => u32::from(u16le(raw, off)),
        _ => u32le(raw, off) & 0x0fff_ffff,
    }
}

fn format_83(entry: &[u8]) -> String {
    let name = String::from_utf8_lossy(&entry[..8]).trim_end().to_owned();
    let ext = String::from_utf8_lossy(&entry[8..11]).trim_end().to_owned();
    if ext.is_empty() {
        name
    } else {
        format!("{name}.{ext}")
    }
}

fn check_fat(
    r: &mut (impl Read + Seek),
    bytes: u64,
    ss: u32,
    hint: &str,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<FsCheckReport> {
    let mut rep = FsCheckReport::new(hint);
    let s = u64::from(ss);
    let boot = get(r, 0, ss as usize)?;
    let Some((kind, declared, cluster_size)) = crate::probe::fat(&boot) else {
        rep.push(
            Severity::Critical,
            "FAT_BOOT_INVALID",
            "FAT 引导扇区 BPB 参数无效或签名损坏",
            Some("扇区 0".into()),
            "若是 FAT32 卷，建议尝试从 LBA+6 备份引导扇区执行引导区修复",
        );
        return Ok(rep);
    };
    rep.fs = kind.to_owned();
    let bps = u32::from(u16le(&boot, 11));
    if bps != ss {
        rep.push(
            Severity::Warning,
            "FAT_SECTOR_MISMATCH",
            format!("BPB 声明每扇区 {bps} 字节，与磁盘逻辑扇区 {ss} 字节不一致"),
            Some("BPB+11".into()),
            "确认镜像逻辑扇区参数设置是否正确",
        );
    }
    if declared > bytes {
        rep.push(
            Severity::Critical,
            "FAT_OVERFLOW_PARTITION",
            format!("文件系统声明容量 {declared} B 超出分区实际容量 {bytes} B"),
            Some("BPB TotalSectors".into()),
            "分区边界可能被截断，请先备份数据再校正分区大小",
        );
        return Ok(rep);
    }

    let bits: u64 = match kind {
        "FAT12" => 12,
        "FAT16" => 16,
        _ => 32,
    };
    let b = u64::from(bps);
    let copies = u64::from(boot[16]);
    let reserved = u64::from(u16le(&boot, 14)) * b;
    let root_entries = u64::from(u16le(&boot, 17));
    let root_bytes = align(root_entries * 32, b);
    let fat_sectors = if bits == 32 {
        u64::from(u32le(&boot, 36))
    } else {
        u64::from(u16le(&boot, 22))
    };
    let fat_bytes = fat_sectors * b;
    let data_base = reserved + copies * fat_bytes + root_bytes;
    let cluster = u64::from(cluster_size);
    let count = (declared.saturating_sub(data_base)) / cluster;

    // 1. FAT32 备份引导扇区与 FSInfo 核对
    let mut fsinfo_free: Option<u32> = None;
    if bits == 32 {
        let backup = u64::from(u16le(&boot, 50));
        let info = u64::from(u16le(&boot, 48));
        if backup != 0 && backup != 0xffff {
            if backup * b + b > reserved {
                rep.push(
                    Severity::Warning,
                    "FAT32_BACKUP_OOB",
                    format!("备份引导扇区编号 {backup} 超出保留区"),
                    Some(format!("扇区 {backup}")),
                    "建议核查保留扇区参数并同步备份引导扇区",
                );
            } else {
                let bak = get(r, backup * b, bps as usize)?;
                if bak != boot {
                    let bpb_same = bak[11..90] == boot[11..90] && u16le(&bak, 510) == 0xaa55;
                    rep.push(
                        if bpb_same {
                            Severity::Warning
                        } else {
                            Severity::Critical
                        },
                        "FAT32_BOOT_MISMATCH",
                        if bpb_same {
                            "FAT32 主备引导扇区引导代码存在差异（BPB 一致）"
                        } else {
                            "FAT32 主备引导扇区 BPB 参数不一致"
                        },
                        Some(format!("扇区 0 vs 扇区 {backup}")),
                        "建议先备份后使用引导区检查/修复功能核对主备副本",
                    );
                }
            }
        }
        if info != 0 && info != 0xffff && info * b + b <= reserved {
            let fsi = get(r, info * b, bps as usize)?;
            if u32le(&fsi, 0) != 0x4161_5252
                || u32le(&fsi, 484) != 0x6141_7272
                || u32le(&fsi, 508) != 0xaa55_0000
            {
                rep.push(
                    Severity::Warning,
                    "FAT32_FSINFO_SIGNATURE",
                    "FSInfo 扇区签名异常",
                    Some(format!("扇区 {info}")),
                    "重新计算并写入规范 FSInfo 扇区",
                );
            } else {
                let free_cnt = u32le(&fsi, 488);
                if free_cnt != u32::MAX {
                    fsinfo_free = Some(free_cnt);
                }
                if backup != 0
                    && backup != 0xffff
                    && (backup + info) * b + b <= reserved
                    && let Ok(bak_fsi) = get(r, (backup + info) * b, bps as usize)
                    && bak_fsi != fsi
                {
                    rep.push(
                        Severity::Info,
                        "FAT32_FSINFO_BACKUP_DRIFT",
                        "FSInfo 与备份 FSInfo 计数不同步（常见于近期写操作后）",
                        Some(format!("扇区 {info} vs {}", backup + info)),
                        "此差异通常无害，执行卷整理或 chkdsk 时会自动同步",
                    );
                }
            }
        }
    }

    progress(cb, 15, 100)?;
    if fat_bytes > 128 << 20 {
        rep.push(
            Severity::Warning,
            "FAT_TOO_LARGE",
            "FAT 表超过 128 MiB 在线体检上限，已跳过全表逐簇遍历",
            None,
            "请使用系统离线工具做超大 FAT 卷完整检查",
        );
        return Ok(rep);
    }

    // 2. 读取主 FAT 并校验双 FAT 表副本一致性
    let fat0 = get(r, reserved, fat_bytes as usize)?;
    if fat0.first().copied() != Some(boot[21]) {
        rep.push(
            Severity::Warning,
            "FAT_MEDIA_MISMATCH",
            "FAT 表首字节介质描述符与 BPB 不一致",
            Some(format!("偏移 0x{reserved:X}")),
            "核查 FAT 头部两项保留值是否正确",
        );
    }
    for copy in 1..copies {
        let off = reserved + copy * fat_bytes;
        let other = get(r, off, fat_bytes as usize)?;
        if other != fat0 {
            let mut diff_entries = 0u64;
            let mut first_cluster = None;
            for c in 0..(count + 2) {
                if fat_val(&fat0, c, bits) != fat_val(&other, c, bits) {
                    if first_cluster.is_none() {
                        first_cluster = Some(c);
                    }
                    diff_entries += 1;
                }
            }
            rep.push(
                Severity::Critical,
                "FAT_TABLE_MISMATCH",
                format!(
                    "FAT 副本 #{} 与主 FAT 不一致（差异 {} 项，首个差异簇 {:?}）",
                    copy + 1,
                    diff_entries,
                    first_cluster
                ),
                Some(format!("偏移 0x{off:X}")),
                "存在未同步写入或扇区损坏，建议先只读导出关键文件后再执行修复",
            );
        }
    }

    progress(cb, 35, 100)?;
    let (eoc, bad_mark): (u32, u32) = match bits {
        12 => (0x0ff8, 0x0ff7),
        16 => (0xfff8, 0xfff7),
        _ => (0x0fff_fff8, 0x0fff_fff7),
    };

    let mut allocated = HashSet::new();
    let mut free_clusters = 0u64;
    for c in 2..(count + 2) {
        let v = fat_val(&fat0, c, bits);
        if v == 0 {
            free_clusters += 1;
        } else if v == bad_mark {
            rep.summary.bad_clusters += 1;
        } else {
            allocated.insert(c as u32);
        }
    }
    if rep.summary.bad_clusters > 0 {
        rep.push(
            Severity::Warning,
            "FAT_BAD_CLUSTERS",
            format!("FAT 表中标记了 {} 个坏簇", rep.summary.bad_clusters),
            None,
            "建议尽早克隆备份磁盘数据并检测介质健康状态",
        );
    }
    if let Some(recorded) = fsinfo_free
        && u64::from(recorded) != free_clusters
    {
        rep.push(
            Severity::Warning,
            "FAT32_FSINFO_FREE_MISMATCH",
            format!("FSInfo 记录剩余簇 {recorded}，但 FAT 实际空闲簇为 {free_clusters}"),
            Some("FSInfo".into()),
            "可运行文件系统修复以同步 FSInfo 空闲簇计数",
        );
    }

    // 3. 递归遍历目录树：核查簇链、目录循环引用、交叉引用、文件大小与孤立簇
    let mut owner: HashMap<u32, String> = HashMap::new();
    let mut cross_clusters: HashSet<u32> = HashSet::new();
    let mut visited_dirs: HashSet<u32> = HashSet::new();
    let mut dir_queue: Vec<(String, Option<u32>, u32)> = Vec::new(); // (path, first_cluster, parent_cluster)

    let trace_chain = |start_c: u32,
                       path: &str,
                       owner: &mut HashMap<u32, String>,
                       cross_clusters: &mut HashSet<u32>,
                       rep: &mut FsCheckReport|
     -> Vec<u32> {
        let mut chain = Vec::new();
        let mut local = HashSet::new();
        let mut cur = start_c;
        while cur != 0 {
            if u64::from(cur) < 2 || u64::from(cur) >= count + 2 {
                rep.push(
                    Severity::Critical,
                    "FAT_CLUSTER_OOB",
                    format!("路径「{path}」的簇链包含越界簇号 {cur}"),
                    Some(path.to_owned()),
                    "簇链已损坏，建议只读提取有效片段",
                );
                break;
            }
            if !local.insert(cur) {
                rep.push(
                    Severity::Critical,
                    "FAT_CHAIN_LOOP",
                    format!("路径「{path}」在簇 {cur} 处出现自循环簇链"),
                    Some(path.to_owned()),
                    "需要截断循环链以防死循环读取",
                );
                break;
            }
            if let Some(prev_owner) = owner.get(&cur) {
                if cross_clusters.insert(cur) {
                    rep.summary.cross_linked_clusters += 1;
                    rep.push(
                        Severity::Critical,
                        "FAT_CROSS_LINKED",
                        format!("簇 {cur} 被「{prev_owner}」与「{path}」交叉引用"),
                        Some(format!("簇 {cur}")),
                        "两文件共享同一物理簇，切勿直接原地写修，请先分别复制备份",
                    );
                }
            } else {
                owner.insert(cur, path.to_owned());
            }
            chain.push(cur);
            if chain.len() as u64 > count {
                break;
            }
            let next = fat_val(&fat0, u64::from(cur), bits);
            if next >= eoc {
                break;
            }
            if next == 0 {
                rep.push(
                    Severity::Critical,
                    "FAT_CHAIN_BROKEN",
                    format!("路径「{path}」的簇链在簇 {cur} 处意外指向空闲簇 0"),
                    Some(path.to_owned()),
                    "文件分配链不完整，建议尽快备份可读部分",
                );
                break;
            }
            if next == bad_mark {
                rep.push(
                    Severity::Critical,
                    "FAT_CHAIN_BAD_CLUSTER",
                    format!("路径「{path}」的簇链在簇 {cur} 处指向坏簇标记"),
                    Some(path.to_owned()),
                    "文件可能存在数据损毁",
                );
                break;
            }
            cur = next;
        }
        chain
    };

    if bits == 32 {
        let root_c = u32le(&boot, 44);
        dir_queue.push(("/".into(), Some(root_c), 0));
    } else {
        dir_queue.push(("/".into(), None, 0));
    }

    while let Some((dir_path, dir_first, expected_parent)) = dir_queue.pop() {
        progress(cb, 50, 100)?;
        rep.summary.directories_checked += 1;
        let raw_dir = if let Some(fc) = dir_first {
            if !visited_dirs.insert(fc) {
                rep.push(
                    Severity::Critical,
                    "FAT_DIR_CYCLE",
                    format!("检测到目录循环引用：目录「{dir_path}」首簇 {fc} 已被访问"),
                    Some(dir_path),
                    "目录树成环，必须截断异常子目录链接",
                );
                continue;
            }
            let chain = trace_chain(fc, &dir_path, &mut owner, &mut cross_clusters, &mut rep);
            let mut buf = Vec::with_capacity(chain.len() * cluster as usize);
            for c in chain {
                let off = data_base + (u64::from(c) - 2) * cluster;
                if off + cluster <= bytes {
                    buf.extend_from_slice(&get(r, off, cluster as usize)?);
                }
            }
            buf
        } else {
            let root_off = reserved + copies * fat_bytes;
            get(r, root_off, root_bytes as usize)?
        };

        let is_subdir = dir_path != "/";
        let mut saw_dot = false;
        let mut saw_dotdot = false;
        let mut lfn_pending = false;

        for (slot_idx, slot) in raw_dir.as_chunks::<32>().0.iter().enumerate() {
            if slot[0] == 0x00 {
                if lfn_pending {
                    rep.push(
                        Severity::Warning,
                        "FAT_ORPHAN_LFN",
                        format!("目录「{dir_path}」末尾存在孤立长文件名 (LFN) 条目"),
                        Some(dir_path.clone()),
                        "可安全清理孤立 LFN 槽位",
                    );
                }
                break;
            }
            if slot[0] == 0xe5 {
                if lfn_pending {
                    rep.push(
                        Severity::Warning,
                        "FAT_ORPHAN_LFN",
                        format!("目录「{dir_path}」槽位 {slot_idx} 前存在悬空 LFN 条目"),
                        Some(dir_path.clone()),
                        "可清理孤立 LFN 条目",
                    );
                    lfn_pending = false;
                }
                continue;
            }
            let attr = slot[11];
            if attr == 0x0f {
                lfn_pending = true;
                continue;
            }
            lfn_pending = false;
            if attr & 0x08 != 0 {
                continue; // 卷标项
            }
            let hi = if bits == 32 {
                u32::from(u16le(slot, 20))
            } else {
                0
            };
            let lo = u32::from(u16le(slot, 26));
            let first_c = (hi << 16) | lo;
            let file_size = u64::from(u32le(slot, 28));
            let short = format_83(slot);

            if is_subdir && &slot[..11] == b".          " {
                saw_dot = true;
                if Some(first_c) != dir_first {
                    rep.push(
                        Severity::Warning,
                        "FAT_DOT_MISMATCH",
                        format!("目录「{dir_path}」的 '.' 条目簇号 {first_c} 与自身首簇 {:?} 不符", dir_first),
                        Some(dir_path.clone()),
                        "修复目录 '.' 入口指针",
                    );
                }
                continue;
            }
            if is_subdir && &slot[..11] == b"..         " {
                saw_dotdot = true;
                if first_c != expected_parent {
                    rep.push(
                        Severity::Warning,
                        "FAT_DOTDOT_MISMATCH",
                        format!("目录「{dir_path}」的 '..' 条目簇号 {first_c} 与父目录首簇 {expected_parent} 不符"),
                        Some(dir_path.clone()),
                        "修复目录 '..' 父指针",
                    );
                }
                continue;
            }

            let child_path = if dir_path == "/" {
                format!("/{short}")
            } else {
                format!("{dir_path}/{short}")
            };

            if attr & 0x10 != 0 {
                if first_c < 2 {
                    rep.push(
                        Severity::Critical,
                        "FAT_SUBDIR_ZERO_CLUSTER",
                        format!("子目录「{child_path}」缺少有效起始簇"),
                        Some(child_path),
                        "子目录入口损坏，建议检查备份",
                    );
                } else if dir_queue.len() < 65_536 {
                    let parent_for_child = if dir_path == "/" {
                        0
                    } else {
                        dir_first.unwrap_or(0)
                    };
                    dir_queue.push((child_path, Some(first_c), parent_for_child));
                }
            } else {
                rep.summary.files_checked += 1;
                if file_size == 0 {
                    if first_c != 0 {
                        rep.push(
                            Severity::Warning,
                            "FAT_ZERO_FILE_HAS_CLUSTER",
                            format!("零字节文件「{child_path}」仍关联起始簇 {first_c}"),
                            Some(child_path.clone()),
                            "建议清理该空文件的多余簇链",
                        );
                        trace_chain(first_c, &child_path, &mut owner, &mut cross_clusters, &mut rep);
                    }
                } else if first_c == 0 {
                    rep.push(
                        Severity::Critical,
                        "FAT_FILE_NO_CLUSTER",
                        format!("非空文件「{child_path}」（{file_size} B）起始簇为 0"),
                        Some(child_path),
                        "文件数据指针丢失，建议尝试签名数据恢复",
                    );
                } else {
                    let chain =
                        trace_chain(first_c, &child_path, &mut owner, &mut cross_clusters, &mut rep);
                    let cap = chain.len() as u64 * cluster;
                    let expected_clusters = file_size.div_ceil(cluster);
                    if (chain.len() as u64) < expected_clusters {
                        rep.push(
                            Severity::Critical,
                            "FAT_FILE_TRUNCATED",
                            format!(
                                "文件「{child_path}」声明 {file_size} B（需 {expected_clusters} 簇），但簇链仅分配 {} 簇（{cap} B）",
                                chain.len()
                            ),
                            Some(child_path),
                            "文件可能已被截断，请优先备份可读部分",
                        );
                    } else if (chain.len() as u64) > expected_clusters {
                        rep.push(
                            Severity::Warning,
                            "FAT_FILE_EXCESS_CLUSTERS",
                            format!(
                                "文件「{child_path}」分配了 {} 簇，超出声明大小所需的 {expected_clusters} 簇",
                                chain.len()
                            ),
                            Some(child_path),
                            "可截断文件尾部多余簇以回收空间",
                        );
                    }
                }
            }
        }
        if is_subdir && (!saw_dot || !saw_dotdot) {
            rep.push(
                Severity::Warning,
                "FAT_MISSING_DOT_ENTRIES",
                format!("子目录「{dir_path}」缺少标准 '.' 或 '..' 目录项"),
                Some(dir_path),
                "建议重建目录 '.' 与 '..' 入口",
            );
        }
    }

    // 4. 孤立簇（丢失链）统计
    progress(cb, 85, 100)?;
    let orphans: u64 = allocated
        .iter()
        .filter(|c| !owner.contains_key(*c))
        .count() as u64;
    if orphans > 0 {
        rep.summary.orphan_clusters = orphans;
        rep.push(
            Severity::Warning,
            "FAT_ORPHAN_CLUSTERS",
            format!(
                "检测到 {orphans} 个已分配但未被任何目录项引用的孤立簇（约 {} 字节）",
                orphans.saturating_mul(cluster)
            ),
            None,
            "存在丢失链，建议确认无重要残余数据后回收孤立簇",
        );
    }
    let _ = s;
    Ok(rep)
}

fn exfat_table_checksum(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |acc, &b| {
        acc.rotate_right(1).wrapping_add(u32::from(b))
    })
}

fn exfat_entry_set_checksum(set: &[u8]) -> u16 {
    let mut sum = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(u16::from(b));
    }
    sum
}

fn check_exfat<R: Read + Seek>(
    r: &mut R,
    bytes: u64,
    ss: u32,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<FsCheckReport> {
    let mut rep = FsCheckReport::new("exFAT");
    let s = u64::from(ss);
    if bytes < 24 * s {
        rep.push(
            Severity::Critical,
            "EXFAT_TOO_SMALL",
            "卷大小不足以容纳主备 24 扇区 exFAT 引导区",
            None,
            "确认分区范围是否被截断",
        );
        return Ok(rep);
    }

    let check_region = |raw: &[u8]| -> bool {
        let (body, tail) = raw.split_at((11 * s) as usize);
        let crc = exfat_checksum(body);
        &body[3..11] == b"EXFAT   "
            && u16le(body, 510) == 0xaa55
            && tail.as_chunks::<4>().0.iter().all(|w| u32le(w, 0) == crc)
    };
    let main = get(r, 0, (12 * s) as usize)?;
    let backup = get(r, 12 * s, (12 * s) as usize)?;
    let main_ok = check_region(&main);
    let backup_ok = check_region(&backup);

    if !main_ok && !backup_ok {
        rep.push(
            Severity::Critical,
            "EXFAT_BOTH_BOOT_BAD",
            "exFAT 主引导区与备份引导区均未通过校验和验证",
            Some("扇区 0..24".into()),
            "建议使用签名数据恢复抢救卷内文件",
        );
        return Ok(rep);
    }
    if main_ok != backup_ok {
        rep.push(
            Severity::Warning,
            "EXFAT_SINGLE_BOOT_BAD",
            if main_ok {
                "exFAT 备份引导区校验失败（主引导区完好）"
            } else {
                "exFAT 主引导区校验失败（备份引导区完好）"
            },
            Some(if main_ok {
                "扇区 12..24".into()
            } else {
                "扇区 0..12".into()
            }),
            "可使用「引导区修复」从完好副本恢复受损一侧",
        );
    } else if main[..106] != backup[..106]
        || main[108..112] != backup[108..112]
        || main[113..] != backup[113..]
    {
        rep.push(
            Severity::Critical,
            "EXFAT_BOOT_CONFLICT",
            "exFAT 主备引导区均有效但核心几何参数不一致",
            Some("扇区 0 vs 扇区 12".into()),
            "请先只读备份文件后再核实主备参数",
        );
    }

    let vbr = if main_ok { &main } else { &backup };
    let vflags = u16le(vbr, 106);
    if vflags & 0x02 != 0 {
        rep.push(
            Severity::Warning,
            "EXFAT_VOLUME_DIRTY",
            "exFAT 卷存在 VolumeDirty 脏标志（上次未安全弹出）",
            Some("VBR+106".into()),
            "建议只读检查无重大损坏后再由系统安全挂载清理脏标志",
        );
    }
    if vflags & 0x04 != 0 {
        rep.push(
            Severity::Critical,
            "EXFAT_MEDIA_FAILURE",
            "exFAT 卷设置了 MediaFailure 介质故障标志",
            Some("VBR+106".into()),
            "存储介质曾报告写错误，建议立即克隆备份数据",
        );
    }

    let bps = 1u64 << vbr[108];
    let spc = 1u64 << vbr[109];
    let cluster = bps * spc;
    let fat_off = u64::from(u32le(vbr, 80)) * bps;
    let fat_len = u64::from(u32le(vbr, 84)) * bps;
    let heap_off = u64::from(u32le(vbr, 88)) * bps;
    let count = u64::from(u32le(vbr, 92));
    let root = u32le(vbr, 96);

    progress(cb, 25, 100)?;
    if count == 0 || count.div_ceil(8) > crate::allocation::LIMIT || heap_off + count * cluster > bytes
    {
        rep.push(
            Severity::Critical,
            "EXFAT_GEOMETRY_INVALID",
            "exFAT 簇堆几何参数超出卷边界或超过位图校验上限",
            None,
            "请检查分区大小是否被截断",
        );
        return Ok(rep);
    }

    let read_fat_next = |r: &mut R, c: u32| -> Result<u32> {
        let pos = fat_off + u64::from(c) * 4;
        ensure(pos + 4 <= fat_off + fat_len && pos + 4 <= bytes, "exFAT FAT 越界")?;
        Ok(u32le(&get(r, pos, 4)?, 0))
    };

    let read_clusters = |r: &mut R,
                         start_c: u32,
                         len_bytes: u64,
                         no_fat_chain: bool,
                         path: &str,
                         rep: &mut FsCheckReport|
     -> Result<Vec<u32>> {
        let need = len_bytes.div_ceil(cluster).max(1);
        let mut out = Vec::new();
        if no_fat_chain {
            for i in 0..need {
                let c = start_c.saturating_add(i as u32);
                if u64::from(c) < 2 || u64::from(c) >= count + 2 {
                    rep.push(
                        Severity::Critical,
                        "EXFAT_CLUSTER_OOB",
                        format!("「{path}」连续簇区越界（簇 {c}）"),
                        Some(path.to_owned()),
                        "连续数据范围超出卷容量",
                    );
                    break;
                }
                out.push(c);
            }
            return Ok(out);
        }
        let mut seen = HashSet::new();
        let mut cur = start_c;
        while cur >= 2 {
            if u64::from(cur) >= count + 2 {
                rep.push(
                    Severity::Critical,
                    "EXFAT_CLUSTER_OOB",
                    format!("「{path}」FAT 链包含越界簇 {cur}"),
                    Some(path.to_owned()),
                    "簇链越界，建议只读提取可读片段",
                );
                break;
            }
            if !seen.insert(cur) {
                rep.push(
                    Severity::Critical,
                    "EXFAT_CHAIN_LOOP",
                    format!("「{path}」在簇 {cur} 处出现循环链"),
                    Some(path.to_owned()),
                    "需截断循环链",
                );
                break;
            }
            out.push(cur);
            let next = read_fat_next(r, cur)?;
            if next == 0xffff_ffff {
                break;
            }
            if next == 0xffff_fff7 {
                rep.summary.bad_clusters += 1;
                rep.push(
                    Severity::Critical,
                    "EXFAT_BAD_CLUSTER",
                    format!("「{path}」簇链指向坏簇标记"),
                    Some(path.to_owned()),
                    "文件数据可能受损",
                );
                break;
            }
            if next == 0 {
                rep.push(
                    Severity::Critical,
                    "EXFAT_CHAIN_BROKEN",
                    format!("「{path}」簇链在簇 {cur} 处指向空闲簇 0"),
                    Some(path.to_owned()),
                    "簇链断裂",
                );
                break;
            }
            cur = next;
        }
        Ok(out)
    };

    // 遍历目录树：解析位图、Up-case 表、普通文件与子目录
    let mut bitmap_bytes: Option<Vec<u8>> = None;
    let mut owner: HashMap<u32, String> = HashMap::new();
    let mut cross_set: HashSet<u32> = HashSet::new();
    let mut visited_dirs: HashSet<u32> = HashSet::new();
    let mut queue: Vec<(String, u32, bool, u64)> = vec![("/".into(), root, false, 0)];
    let mut found_upcase = false;

    while let Some((dir_path, first_c, no_fat, dir_len)) = queue.pop() {
        progress(cb, 50, 100)?;
        if !visited_dirs.insert(first_c) {
            rep.push(
                Severity::Critical,
                "EXFAT_DIR_CYCLE",
                format!("检测到 exFAT 目录循环引用：「{dir_path}」首簇 {first_c}"),
                Some(dir_path),
                "目录环会导致遍历死循环，需修复目录项",
            );
            continue;
        }
        rep.summary.directories_checked += 1;
        let dir_clusters = read_clusters(
            r,
            first_c,
            if no_fat { dir_len } else { cluster },
            no_fat,
            &dir_path,
            &mut rep,
        )?;
        for &c in &dir_clusters {
            if let Some(prev) = owner.get(&c) {
                if cross_set.insert(c) {
                    rep.summary.cross_linked_clusters += 1;
                    rep.push(
                        Severity::Critical,
                        "EXFAT_CROSS_LINKED",
                        format!("簇 {c} 被「{prev}」与「{dir_path}」交叉引用"),
                        Some(format!("簇 {c}")),
                        "请先分别备份两份数据，切勿原地覆盖",
                    );
                }
            } else {
                owner.insert(c, dir_path.clone());
            }
        }
        let mut raw = Vec::with_capacity(dir_clusters.len() * cluster as usize);
        for c in dir_clusters {
            let off = heap_off + (u64::from(c) - 2) * cluster;
            if off + cluster <= bytes {
                raw.extend_from_slice(&get(r, off, cluster as usize)?);
            }
        }
        let entries = raw.as_chunks::<32>().0;
        let mut i = 0usize;
        while i < entries.len() {
            let e = &entries[i];
            match e[0] {
                0x00 => break,
                0x81 if dir_path == "/" => {
                    let fc = u32le(e, 20);
                    let blen = u64le(e, 24);
                    let bc = read_clusters(r, fc, blen, false, "$Bitmap", &mut rep)?;
                    let mut data = Vec::with_capacity(bc.len() * cluster as usize);
                    for c in &bc {
                        owner.entry(*c).or_insert_with(|| "$Bitmap".into());
                        let off = heap_off + (u64::from(*c) - 2) * cluster;
                        if off + cluster <= bytes {
                            data.extend_from_slice(&get(r, off, cluster as usize)?);
                        }
                    }
                    if blen < count.div_ceil(8) {
                        rep.push(
                            Severity::Critical,
                            "EXFAT_BITMAP_SHORT",
                            format!("分配位图长度 {blen} 小于所需 {} 字节", count.div_ceil(8)),
                            Some("$Bitmap".into()),
                            "分配位图截断，禁止执行容量调整",
                        );
                    } else {
                        data.truncate(blen as usize);
                        bitmap_bytes = Some(data);
                    }
                    i += 1;
                }
                0x82 if dir_path == "/" => {
                    found_upcase = true;
                    let expected_csum = u32le(e, 4);
                    let fc = u32le(e, 20);
                    let ulen = u64le(e, 24);
                    let uc = read_clusters(r, fc, ulen, false, "$UpCase", &mut rep)?;
                    let mut data = Vec::with_capacity(uc.len() * cluster as usize);
                    for c in &uc {
                        owner.entry(*c).or_insert_with(|| "$UpCase".into());
                        let off = heap_off + (u64::from(*c) - 2) * cluster;
                        if off + cluster <= bytes {
                            data.extend_from_slice(&get(r, off, cluster as usize)?);
                        }
                    }
                    data.truncate(ulen as usize);
                    if exfat_table_checksum(&data) != expected_csum {
                        rep.push(
                            Severity::Critical,
                            "EXFAT_UPCASE_CHECKSUM",
                            "Up-case 大写转换表校验和不匹配",
                            Some("$UpCase".into()),
                            "可能导致文件名大小写匹配异常，建议重新格式化或修复 Up-case 表",
                        );
                    }
                    i += 1;
                }
                0x85 => {
                    let sec_count = usize::from(e[1]);
                    if sec_count < 2 || i + 1 + sec_count > entries.len() {
                        rep.push(
                            Severity::Critical,
                            "EXFAT_SET_TRUNCATED",
                            format!("目录「{dir_path}」槽位 {i} 处文件目录项集不完整"),
                            Some(dir_path.clone()),
                            "目录项损坏，建议只读提取其余文件",
                        );
                        break;
                    }
                    let set_bytes = &raw[i * 32..(i + 1 + sec_count) * 32];
                    let recorded_csum = u16le(e, 2);
                    if exfat_entry_set_checksum(set_bytes) != recorded_csum {
                        rep.push(
                            Severity::Critical,
                            "EXFAT_SET_CHECKSUM",
                            format!("目录「{dir_path}」槽位 {i} 处目录项集校验和不匹配"),
                            Some(dir_path.clone()),
                            "目录元数据可能发生位翻转或未完成写入",
                        );
                    }
                    let file_attrs = u16le(e, 4);
                    let stream = &entries[i + 1];
                    if stream[0] != 0xc0 {
                        rep.push(
                            Severity::Critical,
                            "EXFAT_MISSING_STREAM",
                            format!("目录「{dir_path}」槽位 {i} 缺少 0xC0 流扩展条目"),
                            Some(dir_path.clone()),
                            "目录项结构异常",
                        );
                        i += 1 + sec_count;
                        continue;
                    }
                    let sec_flags = stream[1];
                    let name_len = usize::from(stream[3]);
                    let valid_len = u64le(stream, 8);
                    let fc = u32le(stream, 20);
                    let data_len = u64le(stream, 24);
                    let mut utf16_units = Vec::with_capacity(name_len);
                    for s_idx in (i + 2)..=(i + sec_count) {
                        if entries[s_idx][0] == 0xc1 {
                            for w in entries[s_idx][2..32].as_chunks::<2>().0 {
                                if utf16_units.len() < name_len {
                                    utf16_units.push(u16le(w, 0));
                                }
                            }
                        }
                    }
                    let name = String::from_utf16_lossy(&utf16_units);
                    let child_path = if dir_path == "/" {
                        format!("/{name}")
                    } else {
                        format!("{dir_path}/{name}")
                    };
                    if valid_len > data_len {
                        rep.push(
                            Severity::Critical,
                            "EXFAT_VALID_GT_DATA",
                            format!("「{child_path}」有效数据长度 {valid_len} 大于文件长度 {data_len}"),
                            Some(child_path.clone()),
                            "文件流元数据损坏",
                        );
                    }
                    let child_no_fat = sec_flags & 0x02 != 0;
                    if file_attrs & 0x10 != 0 {
                        if fc >= 2 && queue.len() < 65_536 {
                            queue.push((child_path, fc, child_no_fat, data_len));
                        }
                    } else {
                        rep.summary.files_checked += 1;
                        if data_len > 0 && fc >= 2 {
                            let chain = read_clusters(
                                r,
                                fc,
                                data_len,
                                child_no_fat,
                                &child_path,
                                &mut rep,
                            )?;
                            for c in chain {
                                if let Some(prev) = owner.get(&c) {
                                    if cross_set.insert(c) {
                                        rep.summary.cross_linked_clusters += 1;
                                        rep.push(
                                            Severity::Critical,
                                            "EXFAT_CROSS_LINKED",
                                            format!("簇 {c} 被「{prev}」与「{child_path}」交叉引用"),
                                            Some(format!("簇 {c}")),
                                            "请先分别导出备份这两个文件",
                                        );
                                    }
                                } else {
                                    owner.insert(c, child_path.clone());
                                }
                            }
                        } else if data_len > 0 && fc == 0 {
                            rep.push(
                                Severity::Critical,
                                "EXFAT_FILE_NO_CLUSTER",
                                format!("非空文件「{child_path}」缺少起始簇"),
                                Some(child_path),
                                "文件指针丢失",
                            );
                        }
                    }
                    i += 1 + sec_count;
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    if !found_upcase {
        rep.push(
            Severity::Critical,
            "EXFAT_NO_UPCASE",
            "根目录中未找到 Up-case 表 (0x82)",
            Some("/".into()),
            "关键系统元数据缺失",
        );
    }

    // Allocation Bitmap 与活簇交叉核对
    progress(cb, 80, 100)?;
    if let Some(bm) = &bitmap_bytes {
        let bit_set = |c: u32| -> bool {
            let idx = (c - 2) as usize;
            idx / 8 < bm.len() && (bm[idx / 8] & (1 << (idx % 8))) != 0
        };
        let mut unmarked = 0u64;
        for (&c, who) in &owner {
            if !bit_set(c) {
                unmarked += 1;
                if unmarked <= 16 {
                    rep.push(
                        Severity::Critical,
                        "EXFAT_IN_USE_MARKED_FREE",
                        format!("「{who}」使用的簇 {c} 在分配位图中被标记为空闲"),
                        Some(format!("簇 {c}")),
                        "继续写入将覆盖在用文件，请先备份数据再重建位图",
                    );
                }
            }
        }
        let mut orphans = 0u64;
        for c in 2..(count + 2) {
            if bit_set(c as u32) && !owner.contains_key(&(c as u32)) {
                orphans += 1;
            }
        }
        if orphans > 0 {
            rep.summary.orphan_clusters = orphans;
            rep.push(
                Severity::Warning,
                "EXFAT_ORPHAN_CLUSTERS",
                format!(
                    "分配位图标记了 {orphans} 个未被任何文件引用的孤立簇（约 {} 字节）",
                    orphans.saturating_mul(cluster)
                ),
                None,
                "可运行 exFAT 修复回收未引用簇",
            );
        }
    } else {
        rep.push(
            Severity::Critical,
            "EXFAT_NO_BITMAP",
            "根目录中未找到 Allocation Bitmap (0x81)",
            Some("/".into()),
            "关键分配位图缺失，无法安全修改卷",
        );
    }

    // 叠加独立 ferrosys 扫描补充深层异常
    if main_ok
        && let Ok(mut reader) = ferrosys::exfat::Reader::open(Region::new(r, 0, bytes))
    {
        let scan = reader.scan();
        for a in scan.anomalies().iter().take(32) {
            let msg = format!("exFAT 深层校验异常：{}", a.detail);
            if !rep.findings.iter().any(|f| f.message == msg) {
                rep.push(
                    Severity::Warning,
                    "EXFAT_DEEP_ANOMALY",
                    msg,
                    None,
                    "建议先备份数据后再由系统工具检查修复",
                );
            }
        }
    }
    Ok(rep)
}

struct ReadOnlyNt<'a, R> {
    region: Region<'a, R>,
    bytes: u64,
}
impl<R: Read + Seek> BlockIo for ReadOnlyNt<'_, R> {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), String> {
        if offset > self.bytes || buf.len() as u64 > self.bytes - offset {
            return Err("NTFS 读取越界".into());
        }
        self.region
            .seek(SeekFrom::Start(offset))
            .and_then(|_| self.region.read_exact(buf))
            .map_err(|e| e.to_string())
    }
    fn write_all_at(&mut self, _: u64, _: &[u8]) -> std::result::Result<(), String> {
        Err("只读检查禁止写入".into())
    }
    fn size(&self) -> u64 {
        self.bytes
    }
    fn can_sync(&self) -> bool {
        false
    }
}

fn check_ntfs(
    r: &mut (impl Read + Seek),
    bytes: u64,
    ss: u32,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<FsCheckReport> {
    let mut rep = FsCheckReport::new("NTFS");
    let s = u64::from(ss);
    let boot = get(r, 0, ss as usize)?;
    if &boot[3..11] != b"NTFS    " || u16le(&boot, 510) != 0xaa55 {
        rep.push(
            Severity::Critical,
            "NTFS_BOOT_INVALID",
            "NTFS 主引导扇区签名无效",
            Some("扇区 0".into()),
            "建议使用「引导区修复」从卷尾备份引导扇区恢复",
        );
        return Ok(rep);
    }

    let bps = u64::from(u16le(&boot, 11));
    let total_sectors = u64le(&boot, 40);
    if bps != s {
        rep.push(
            Severity::Warning,
            "NTFS_SECTOR_MISMATCH",
            format!("NTFS 引导扇区声明每扇区 {bps} 字节，与磁盘逻辑扇区 {ss} 字节不一致"),
            Some("VBR+11".into()),
            "核对镜像逻辑扇区大小配置",
        );
    }
    let backup_off = total_sectors.saturating_mul(bps);
    if backup_off + bps > bytes {
        rep.push(
            Severity::Critical,
            "NTFS_VOLUME_TRUNCATED",
            format!("NTFS 声明总扇区数 {total_sectors} 超出分区实际容量"),
            Some("VBR+40".into()),
            "分区边界可能已被缩短，请先尝试扩展分区边界或只读恢复数据",
        );
        return Ok(rep);
    }
    let backup = get(r, backup_off, bps as usize)?;
    if backup != boot {
        rep.push(
            Severity::Warning,
            "NTFS_BACKUP_BOOT_MISMATCH",
            "NTFS 备用引导扇区与主引导扇区不一致",
            Some(format!("扇区 0 vs 扇区 {total_sectors}")),
            "核对确认后可使用「引导区修复」同步主备引导扇区",
        );
    }
    let total_disk_sectors = bytes / bps.max(1);
    if total_sectors + 1 < total_disk_sectors {
        let gap = total_disk_sectors - (total_sectors + 1);
        rep.push(
            Severity::Info,
            "NTFS_SHORT_TAIL",
            format!("NTFS 备用引导扇区比分区末尾提前 {gap} 个扇区"),
            Some(format!("扇区 {total_sectors}")),
            "若差额不足一簇且尾部全零，可使用「对齐 NTFS 备用引导区」功能对齐",
        );
    }

    progress(cb, 20, 100)?;
    let mut dev = ReadOnlyNt {
        region: Region::new(r, 0, bytes),
        bytes,
    };

    if read_boot_params_io(&mut dev).is_err() {
        rep.push(
            Severity::Critical,
            "NTFS_BPB_PARSE_ERROR",
            "无法解析 NTFS 引导参数",
            Some("扇区 0".into()),
            "尝试从卷尾备份引导扇区修复",
        );
        return Ok(rep);
    }

    if ntfs_fsck::refuse_hibernated_io(&mut dev, "checking volume").is_err() {
        rep.push(
            Severity::Warning,
            "NTFS_HIBERNATED",
            "检测到 Windows 休眠或快速启动状态（hiberfil.sys 有效）",
            Some("/hiberfil.sys".into()),
            "请完全关机后再离线修改，切勿直接对休眠卷执行写操作",
        );
    }

    // 检查 $BadClus:$Bad 是否存在非稀疏坏簇
    if let Ok((_, rec8)) = read_mft_record_io(&mut dev, 8)
        && let Some(bad_attr) = find_attribute(&rec8, AttrType::Data, Some("$Bad"))
        && !bad_attr.is_resident
        && let Some(mp_off) = bad_attr.non_resident_mapping_pairs_offset
    {
        let start = bad_attr.attr_offset + usize::from(mp_off);
        let end = bad_attr.attr_offset + bad_attr.attr_length;
        if end <= rec8.len()
            && start < end
            && let Ok(runs) = decode_runs(&rec8[start..end])
        {
            let bad_c: u64 = runs.iter().filter(|r| r.lcn.is_some()).map(|r| r.length).sum();
            if bad_c > 0 {
                rep.summary.bad_clusters = bad_c;
                rep.push(
                    Severity::Warning,
                    "NTFS_BAD_CLUSTERS",
                    format!("$BadClus 记录了 {bad_c} 个物理坏簇"),
                    Some("$BadClus".into()),
                    "存在物理坏簇，建议尽快克隆备份并禁止对卷执行收缩",
                );
            }
        }
    }

    // 校验 MFT 规模预算后运行完整 fs_ntfs::fsck::check_io
    progress(cb, 40, 100)?;
    let within_budget = match mft_bitmap::locate_io(&mut dev) {
        Ok(m) => {
            let bits = match m.layout {
                MftBitmapLayout::Resident { total_bits, .. }
                | MftBitmapLayout::NonResident { total_bits, .. } => total_bits,
            };
            bits <= 2_097_152 && m.records <= 2_097_152
        }
        Err(e) => {
            rep.push(
                Severity::Critical,
                "NTFS_MFT_BITMAP_ERROR",
                format!("读取 $MFT 位图失败：{e}"),
                Some("$MFT".into()),
                "主文件表元数据受损，建议使用 NTFS 深度恢复扫描抢救文件",
            );
            false
        }
    };

    if within_budget {
        match ntfs_fsck::check_io(&mut dev) {
            Ok(check) => {
                if check.dirty {
                    rep.push(
                        Severity::Warning,
                        "NTFS_VOLUME_DIRTY",
                        "$Volume 卷脏标志已置位（卷未正常卸载）",
                        Some("$Volume".into()),
                        "建议在系统下执行只读/修复 chkdsk 后再进行分区调整",
                    );
                }
                if check.logfile.needs_replay() {
                    rep.push(
                        Severity::Warning,
                        "NTFS_LOGFILE_PENDING",
                        "$LogFile 事务日志存在未重放记录",
                        Some("$LogFile".into()),
                        "请先由 Windows 正常挂载重放日志并安全弹出",
                    );
                }
                for finding in check.findings {
                    use ntfs_fsck::CheckFinding as CF;
                    match finding {
                        CF::MirrorMismatch { record } => rep.push(
                            Severity::Critical,
                            "NTFS_MFT_MIRROR_MISMATCH",
                            format!("$MFTMirr 与 $MFT 第 {record} 号记录不一致"),
                            Some(format!("MFT #{record}")),
                            "核心元数据镜像不同步，请先备份数据后由 chkdsk 修复",
                        ),
                        CF::BadRecord { record, reason } => rep.push(
                            Severity::Critical,
                            "NTFS_BAD_MFT_RECORD",
                            format!("MFT 记录 #{record} 损坏：{reason}"),
                            Some(format!("MFT #{record}")),
                            "建议执行数据恢复导出受影响文件",
                        ),
                        CF::MirrorUnreadable { reason } => rep.push(
                            Severity::Critical,
                            "NTFS_MIRROR_UNREADABLE",
                            format!("$MFTMirr 不可读：{reason}"),
                            Some("$MFTMirr".into()),
                            "检查盘尾或中部镜像区域是否受损",
                        ),
                        CF::BadRunList {
                            record,
                            type_code,
                            reason,
                        } => rep.push(
                            Severity::Critical,
                            "NTFS_BAD_RUN_LIST",
                            format!("MFT #{record} 属性 0x{type_code:X} 的数据段映射损坏：{reason}"),
                            Some(format!("MFT #{record}")),
                            "该文件数据映射无法解析",
                        ),
                        CF::RunOutsideVolume {
                            record,
                            lcn,
                            clusters,
                        } => rep.push(
                            Severity::Critical,
                            "NTFS_RUN_OOB",
                            format!("MFT #{record} 的数据段 LCN {lcn} (+{clusters} 簇) 超出卷范围"),
                            Some(format!("MFT #{record}")),
                            "卷可能被错误截断，切勿写入该卷",
                        ),
                        CF::CrossLinkedClusters {
                            lcn,
                            clusters,
                            records: (a, b),
                        } => {
                            rep.summary.cross_linked_clusters += clusters;
                            rep.push(
                                Severity::Critical,
                                "NTFS_CROSS_LINKED",
                                format!("MFT #{a} 与 MFT #{b} 交叉引用了 LCN {lcn} 起的 {clusters} 个簇"),
                                Some(format!("LCN {lcn}")),
                                "两文件共享物理簇，请先分别备份再修复",
                            );
                        }
                        CF::LeakedClusters {
                            clusters,
                            first_lcn,
                        } => {
                            rep.summary.orphan_clusters += clusters;
                            rep.push(
                                Severity::Warning,
                                "NTFS_LEAKED_CLUSTERS",
                                format!("$Bitmap 中有 {clusters} 个已标记分配但无文件引用的孤立簇（始于 LCN {first_lcn}）"),
                                Some(format!("LCN {first_lcn}")),
                                "可通过 chkdsk /f 安全回收孤立空间",
                            );
                        }
                        CF::ClustersInUseMarkedFree {
                            clusters,
                            first_lcn,
                        } => rep.push(
                            Severity::Critical,
                            "NTFS_IN_USE_MARKED_FREE",
                            format!("存在 {clusters} 个在用数据簇（始于 LCN {first_lcn}）在 $Bitmap 中标记为空闲"),
                            Some(format!("LCN {first_lcn}")),
                            "高覆盖风险：立即备份数据，禁止任何写入操作",
                        ),
                        CF::BitmapUnreadable { reason } => rep.push(
                            Severity::Critical,
                            "NTFS_BITMAP_UNREADABLE",
                            format!("$Bitmap 不可读：{reason}"),
                            Some("$Bitmap".into()),
                            "卷分配位图损坏",
                        ),
                        CF::BadAttributeList { record, reason } => rep.push(
                            Severity::Critical,
                            "NTFS_BAD_ATTR_LIST",
                            format!("MFT #{record} 的属性列表 ($ATTRIBUTE_LIST) 异常：{reason}"),
                            Some(format!("MFT #{record}")),
                            "扩展属性记录链路损坏",
                        ),
                        CF::LinkCountDrift {
                            record,
                            links,
                            names,
                        } => rep.push(
                            Severity::Warning,
                            "NTFS_LINK_COUNT_DRIFT",
                            format!("MFT #{record} 硬链接计数 {links} 与实际名称数 {names} 不符"),
                            Some(format!("MFT #{record}")),
                            "可通过 chkdsk 校正引用计数",
                        ),
                        CF::IndexEntryMissingFileName {
                            record,
                            parent,
                            name,
                        } => rep.push(
                            Severity::Critical,
                            "NTFS_INDEX_MISSING_NAME",
                            format!("目录 #{parent} 索引包含「{name}」(MFT #{record})，但目标记录无对应文件名属性"),
                            Some(format!("MFT #{parent}")),
                            "目录索引与主文件表不同步",
                        ),
                        CF::FileNameMissingIndexEntry {
                            record,
                            parent,
                            name,
                        } => rep.push(
                            Severity::Warning,
                            "NTFS_NAME_MISSING_INDEX",
                            format!("文件 #{record}「{name}」指向父目录 #{parent}，但父目录索引中缺失该条目"),
                            Some(format!("MFT #{record}")),
                            "可能存在孤立文件项，可通过 chkdsk 重建目录索引",
                        ),
                        CF::DirectoryIndexUnreadable { parent, reason } => rep.push(
                            Severity::Critical,
                            "NTFS_DIR_INDEX_UNREADABLE",
                            format!("目录 #{parent} 的 $I30 索引不可读：{reason}"),
                            Some(format!("MFT #{parent}")),
                            "目录索引受损，建议通过 MFT 深度扫描恢复目录内文件",
                        ),
                        CF::QuotaUsageDrift { owner, .. } => rep.push(
                            Severity::Info,
                            "NTFS_QUOTA_DRIFT",
                            format!("配额所有者 #{owner} 的配额统计存在轻微漂移"),
                            Some("$Quota".into()),
                            "Windows 挂载后会自动重算配额",
                        ),
                        CF::QuotaChargeDrift { record, .. } => rep.push(
                            Severity::Info,
                            "NTFS_QUOTA_CHARGE_DRIFT",
                            format!("MFT #{record} 配额计费值与分配大小存在差异"),
                            Some(format!("MFT #{record}")),
                            "无需紧急处理",
                        ),
                        CF::QuotaUnreadable { reason } => rep.push(
                            Severity::Info,
                            "NTFS_QUOTA_UNREADABLE",
                            format!("配额流读取受限：{reason}"),
                            Some("$Quota".into()),
                            "不影响普通文件读取",
                        ),
                    }
                }
            }
            Err(e) => rep.push(
                Severity::Critical,
                "NTFS_FSCK_FAILED",
                format!("NTFS 元数据一致性校验失败：{e}"),
                None,
                "建议优先使用只读数据恢复提取重要文件",
            ),
        }

        // 目录父子循环引用检测 + 文件/目录计数
        progress(cb, 75, 100)?;
        let mut parent_map: HashMap<u64, u64> = HashMap::new();
        let mut cursor = InventoryCursor::START;
        while let Ok(batch) = inventory_batch_io(&mut dev, cursor, 256) {
            for e in batch.entries {
                if e.base_reference != 0 {
                    continue;
                }
                if e.is_directory {
                    rep.summary.directories_checked += 1;
                    if let Some(link) = e.links.first() {
                        let parent = link.parent_reference & 0x0000_ffff_ffff_ffff;
                        parent_map.insert(e.record_number, parent);
                    }
                } else if e.record_number >= 16 {
                    rep.summary.files_checked += 1;
                }
            }
            let Some(next) = batch.next else { break };
            if next.next_record <= cursor.next_record || next.next_record > 2_097_152 {
                break;
            }
            cursor = next;
        }
        let mut reported_cycle = HashSet::new();
        for &dir_id in parent_map.keys() {
            if dir_id == 5 {
                continue;
            }
            let mut seen = HashSet::new();
            let mut cur = dir_id;
            while cur != 5 {
                if !seen.insert(cur) {
                    if reported_cycle.insert(cur) {
                        rep.push(
                            Severity::Critical,
                            "NTFS_DIR_CYCLE",
                            format!("检测到 NTFS 目录父子循环引用（涉及 MFT #{cur}）"),
                            Some(format!("MFT #{cur}")),
                            "目录父链接成环，需要修复目录父引用关系",
                        );
                    }
                    break;
                }
                match parent_map.get(&cur) {
                    Some(&p) if p != cur => cur = p,
                    Some(&p) => {
                        if reported_cycle.insert(p) {
                            rep.push(
                                Severity::Critical,
                                "NTFS_DIR_SELF_PARENT",
                                format!("目录 MFT #{p} 的父目录指向自身"),
                                Some(format!("MFT #{p}")),
                                "修复该目录的父目录引用",
                            );
                        }
                        break;
                    }
                    None => break,
                }
            }
        }
    } else {
        rep.push(
            Severity::Warning,
            "NTFS_BUDGET_EXCEEDED",
            "NTFS MFT 记录数超过在线体检预算（2,097,152 条），仅完成了引导区与基础校验",
            None,
            "建议在离线系统环境使用 chkdsk 做完整扫描",
        );
    }
    Ok(rep)
}

fn check_ext(
    r: &mut (impl Read + Seek),
    bytes: u64,
    hint: &str,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<FsCheckReport> {
    let mut rep = FsCheckReport::new(hint);
    if bytes < 2048 {
        rep.push(
            Severity::Critical,
            "EXT_TOO_SMALL",
            "卷大小不足 2048 字节，缺少主超级块",
            None,
            "确认分区范围是否正确",
        );
        return Ok(rep);
    }
    let sb = get(r, 1024, 1024)?;
    if u16le(&sb, 56) != 0xef53 {
        rep.push(
            Severity::Critical,
            "EXT_MAGIC_INVALID",
            "ext 主超级块魔数无效（期望 0xEF53）",
            Some("偏移 1024".into()),
            "可尝试从备份超级块恢复 ext 分区元数据",
        );
        return Ok(rep);
    }

    let log_bs = u32le(&sb, 24);
    let bs = if log_bs <= 6 { 1024u64 << log_bs } else { 0 };
    let first_data = u64::from(u32le(&sb, 20));
    let bpg = u64::from(u32le(&sb, 32));
    let incompat = u32le(&sb, 96);
    let ro_compat = u32le(&sb, 100);
    let state = u16le(&sb, 58);
    let mut blocks = u64::from(u32le(&sb, 4));
    if incompat & 0x80 != 0 {
        blocks |= u64::from(u32le(&sb, 336)) << 32;
    }

    if bs == 0 || bpg == 0 || blocks.saturating_mul(bs) > bytes {
        rep.push(
            Severity::Critical,
            "EXT_GEOMETRY_INVALID",
            "ext 超级块几何参数无效或超出分区边界",
            Some("超级块".into()),
            "分区边界可能已被截断",
        );
        return Ok(rep);
    }

    if ro_compat & 0x0400 != 0 {
        let expected = ferrosys::ext::ondisk::superblock_checksum(&sb);
        let stored = u32le(&sb, 1020);
        if stored != expected {
            rep.push(
                Severity::Critical,
                "EXT4_SB_CHECKSUM",
                format!("ext4 超级块 CRC32C 校验失败（存储 0x{stored:08X}，计算 0x{expected:08X}）"),
                Some("超级块+1020".into()),
                "主超级块可能受损，可使用 e2fsck -b 从备份超级块恢复",
            );
        }
    }

    if state & 0x0002 != 0 {
        rep.push(
            Severity::Critical,
            "EXT_STATE_ERRORS",
            "ext 超级块标记文件系统曾检测到错误 (EXT2_ERROR_FS)",
            Some("s_state".into()),
            "建议在只读备份后使用 e2fsck 检查修复",
        );
    } else if state & 0x0001 == 0 {
        rep.push(
            Severity::Warning,
            "EXT_NOT_CLEAN",
            "ext 超级块未标记为干净卸载状态",
            Some("s_state".into()),
            "若为 ext3/ext4 可能存在待重放日志，建议先安全挂载或 e2fsck",
        );
    }
    if state & 0x0004 != 0 {
        rep.push(
            Severity::Warning,
            "EXT_ORPHAN_INODES",
            "ext 超级块标记存在正在恢复的孤立 inode 列表",
            Some("s_state".into()),
            "建议由 Linux 内核挂载或 e2fsck 清理孤立链表",
        );
    }

    // 检查备份超级块（稀疏超级块通常位于块组 1, 3, 5, 7, 9）
    progress(cb, 30, 100)?;
    let groups = blocks.saturating_sub(first_data).div_ceil(bpg);
    let mut backups_checked = 0u32;
    let uuid = &sb[104..120];
    for bg in [1u64, 3, 5, 7, 9] {
        if bg >= groups {
            break;
        }
        let blk = first_data + bg * bpg;
        let off = blk.saturating_mul(bs);
        if off + 1024 > bytes {
            continue;
        }
        let bak = get(r, off, 1024)?;
        if u16le(&bak, 56) == 0xef53 {
            backups_checked += 1;
            if u32le(&bak, 24) != log_bs
                || u32le(&bak, 32) != u32le(&sb, 32)
                || &bak[104..120] != uuid
            {
                rep.push(
                    Severity::Warning,
                    "EXT_BACKUP_SB_MISMATCH",
                    format!("块组 {bg} 的备份超级块核心几何或 UUID 与主超级块不符"),
                    Some(format!("块组 {bg}")),
                    "建议核查主超级块并同步备份超级块",
                );
            }
        }
    }
    if groups > 1 && backups_checked == 0 {
        rep.push(
            Severity::Info,
            "EXT_NO_BACKUP_SB",
            "在常规块组（1/3/5/7/9）未发现备份超级块（可能为精简/定制布局）",
            None,
            "确认该卷是否启用了 sparse_super2 或特殊块组布局",
        );
    }

    // 使用 ferrosys::ext::Reader 执行元数据深度扫描
    progress(cb, 55, 100)?;
    match ferrosys::ext::Reader::open(Region::new(r, 0, bytes)) {
        Ok(mut reader) => {
            let scan = reader.scan();
            for a in scan.anomalies() {
                let sev = match a.severity {
                    ferrosys::ext::Severity::Structural | ferrosys::ext::Severity::Integrity => {
                        Severity::Critical
                    }
                    ferrosys::ext::Severity::Conformance => Severity::Warning,
                    ferrosys::ext::Severity::Cosmetic => Severity::Info,
                };
                rep.push(
                    sev,
                    format!("EXT_{:?}", a.category).to_uppercase(),
                    format!("ext 元数据检查异常：{}", a.detail),
                    Some(format!("{:?}", a.location)),
                    "建议保留原始镜像副本并在 Linux 环境用 e2fsck 进一步核查",
                );
            }
            if let Ok(root) = reader.inode(2)
                && let Ok(entries) = reader.read_dir(&root)
            {
                rep.summary.directories_checked += 1;
                for e in entries {
                    if e.name != b"." && e.name != b".." {
                        rep.summary.files_checked += 1;
                    }
                }
            }
        }
        Err(e) => {
            rep.push(
                Severity::Critical,
                "EXT_READER_OPEN_FAILED",
                format!("打开 ext 元数据失败：{e}"),
                Some("超级块 / 块组描述符表".into()),
                "超级块或 GDT 可能损坏，请先只读备份",
            );
        }
    }
    Ok(rep)
}
