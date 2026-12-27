//! ext2/ext3/ext4 离线无损调整大小引擎（离线扩容 + 有条件收缩 + 只读安全评估）。
//! - 扩容：扩展原末块组空闲位图、按标准布局初始化新增块组（块/inode 位图、清零 inode 表、
//!   块组描述符与校验和），同步更新主/备超级块与主/备 GDT。
//! - 收缩：直接安全截断末尾空闲块组/空闲块；当截断区含可安全搬移的普通常规文件数据块时，
//!   逐块搬移至低区空闲块并逐字节回读校验、重建 extent/间接块映射，处理 flex_bg 跨组元数据释放，
//!   然后截断末组位图与 GDT 并同步所有备份超级块与备份 GDT。
//! - 遇到脏日志、不支持特性或截断区存在不可搬移对象（目录/元文件/高区已分配 inode 等）时，
//!   在 `assess_resize` 与 `resize` 前置阶段零写入拒绝并给出精确 `min_sectors` 与阻塞原因。
use crate::{
    ResizeAssessment, ResizeBlocker,
    extwrite::{
        ExtVol, INCOMPAT_64BIT, INCOMPAT_EXTENTS, RO_COMPAT_METADATA_CSUM, effective_desc_size,
        gdt_start_block, group_block_count, group_has_super, itable_blocks, validate_sb_for_edit,
    },
    format::{fail, zero},
    util::*,
};
use ferrosys::{
    crc32c,
    ext::{
        ExtentNode,
        extent::parse_node,
        ondisk::{
            BG_INODE_UNINIT, BG_INODE_ZEROED, GroupDescriptor, Inode, InodeFlags,
            SuperBlock,
        },
    },
};
use std::collections::HashSet;
use std::io::{Read, Result, Seek, Write};

const COMPAT_RESIZE_INODE: u32 = 0x0010;
const IMMUTABLE_FL: u32 = 0x0000_0010;

/// 只读扫描所得的 ext 卷可调整边界与尾部搬移计划。
struct ExtPlan {
    fs_name: String,
    block_size: u64,
    first_data_block: u64,
    blocks_per_group: u64,
    inodes_per_group: u32,
    desc_size: usize,
    old_blocks: u64,
    old_groups: u32,
    old_gdt_blocks: u64,
    max_grow_blocks: u64,
    hard_min_blocks: u64,
    min_blocks: u64,
    /// 可安全搬移的普通常规文件：`(ino, data_blocks, meta_blocks)`
    relocatable_files: Vec<(u32, Vec<u64>, Vec<u64>)>,
    /// 不可搬移的最高阻塞原因说明
    hard_blocker_reason: Option<String>,
    /// 被占用 inode 所在的最高块组号
    max_used_inode_group: u32,
}

fn read_blk_ro(r: &mut (impl Read + Seek), bs: u64, max_bytes: u64, blk: u64) -> Result<Vec<u8>> {
    let off = blk
        .checked_mul(bs)
        .ok_or_else(|| bad("ext 块偏移溢出"))?;
    ensure(off + bs <= max_bytes, format!("ext 块 {blk} 超出卷边界"))?;
    get(r, off, bs as usize)
}

fn read_inode_map_ro(
    r: &mut (impl Read + Seek),
    bs: u64,
    max_bytes: u64,
    inode: &Inode,
) -> Result<(Vec<Option<u64>>, Vec<u64>, bool)> {
    let mut data = Vec::new();
    let mut meta = Vec::new();
    let mut has_uninit_or_hole = false;
    if inode.flags.contains(InodeFlags::EXTENTS) {
        let root = parse_node(&inode.block).map_err(fail)?;
        walk_extent_ro(r, bs, max_bytes, &root, &mut data, &mut meta, &mut has_uninit_or_hole)?;
        if data.iter().any(|x| x.is_none()) {
            has_uninit_or_hole = true;
        }
        return Ok((data, meta, has_uninit_or_hole));
    }
    let mut words = [0u32; 15];
    for i in 0..15 {
        words[i] = u32le(&inode.block, i * 4);
    }
    let need = inode.size.div_ceil(bs) as usize;
    for &w in &words[0..12] {
        if data.len() >= need && w == 0 {
            continue;
        }
        data.push((w != 0).then_some(u64::from(w)));
    }
    if words[12] != 0 {
        walk_indirect_ro(r, bs, max_bytes, u64::from(words[12]), 1, &mut data, &mut meta)?;
    }
    if words[13] != 0 {
        walk_indirect_ro(r, bs, max_bytes, u64::from(words[13]), 2, &mut data, &mut meta)?;
    }
    if words[14] != 0 {
        walk_indirect_ro(r, bs, max_bytes, u64::from(words[14]), 3, &mut data, &mut meta)?;
    }
    while data.last() == Some(&None) {
        data.pop();
    }
    if data.iter().any(|x| x.is_none()) {
        has_uninit_or_hole = true;
    }
    Ok((data, meta, has_uninit_or_hole))
}

fn walk_extent_ro(
    r: &mut (impl Read + Seek),
    bs: u64,
    max_bytes: u64,
    node: &ExtentNode,
    data: &mut Vec<Option<u64>>,
    meta: &mut Vec<u64>,
    has_uninit: &mut bool,
) -> Result<()> {
    match node {
        ExtentNode::Leaves(leaves) => {
            for leaf in leaves {
                if !leaf.initialized {
                    *has_uninit = true;
                }
                let end = leaf.block as usize + usize::from(leaf.len);
                if data.len() < end {
                    data.resize(end, None);
                }
                for i in 0..usize::from(leaf.len) {
                    data[leaf.block as usize + i] = Some(leaf.start + i as u64);
                }
            }
        }
        ExtentNode::Index { entries, .. } => {
            for idx in entries {
                meta.push(idx.leaf);
                let raw = read_blk_ro(r, bs, max_bytes, idx.leaf)?;
                let child = parse_node(&raw).map_err(fail)?;
                walk_extent_ro(r, bs, max_bytes, &child, data, meta, has_uninit)?;
            }
        }
    }
    Ok(())
}

fn walk_indirect_ro(
    r: &mut (impl Read + Seek),
    bs: u64,
    max_bytes: u64,
    blk: u64,
    level: u8,
    data: &mut Vec<Option<u64>>,
    meta: &mut Vec<u64>,
) -> Result<()> {
    meta.push(blk);
    let raw = read_blk_ro(r, bs, max_bytes, blk)?;
    let ptrs = bs as usize / 4;
    for i in 0..ptrs {
        let p = u32le(&raw, i * 4);
        if level == 1 {
            data.push((p != 0).then_some(u64::from(p)));
        } else if p != 0 {
            walk_indirect_ro(r, bs, max_bytes, u64::from(p), level - 1, data, meta)?;
        } else {
            let sub = ptrs.pow(u32::from(level - 1));
            if data.len().saturating_add(sub) <= 16_777_216 {
                data.resize(data.len() + sub, None);
            }
        }
    }
    Ok(())
}

fn detect_ext_name(sb: &SuperBlock) -> &'static str {
    if sb.feature_incompat & (INCOMPAT_EXTENTS | INCOMPAT_64BIT | 0x200) != 0
        || sb.feature_ro_compat & RO_COMPAT_METADATA_CSUM != 0
    {
        "ext4"
    } else if sb.feature_compat & 4 != 0 {
        "ext3"
    } else {
        "ext2"
    }
}

/// 计算块组 `g` 作为新建独立块组时至少需要的元数据块数。
fn new_group_meta_blocks(sb: &SuperBlock, bs: u64, gdt_blocks: u64, group: u32) -> u64 {
    let super_part = if group_has_super(sb, group) {
        1 + gdt_blocks + u64::from(sb.reserved_gdt_blocks)
    } else {
        0
    };
    super_part + 2 + itable_blocks(sb, bs)
}

/// 只读扫描整个 ext 卷，计算最小可收缩块数、最大可安全扩容块数及可搬移常规文件清单。
fn analyze_ext<R: Read + Seek>(r: &mut R, vol_bytes: u64) -> Result<ExtPlan> {
    ensure(vol_bytes >= 2048, "镜像太小，无法包含 ext 超级块")?;
    let sb_vec = get(r, 1024, 1024)?;
    let sb_raw: [u8; 1024] = sb_vec.try_into().unwrap();
    let sb = SuperBlock::read_from(&sb_raw).map_err(fail)?;
    validate_sb_for_edit(&sb, &sb_raw, vol_bytes)?;

    let bs = 1024u64 << sb.log_block_size;
    let desc_size = effective_desc_size(&sb);
    let first_data = u64::from(sb.first_data_block);
    let bpg = u64::from(sb.blocks_per_group);
    let ipg = sb.inodes_per_group;
    let old_blocks = sb.blocks_count;
    let old_groups = u32::try_from((old_blocks - first_data).div_ceil(bpg))
        .map_err(|_| bad("ext 块组数溢出"))?;
    let old_gdt_blocks = (u64::from(old_groups) * desc_size as u64).div_ceil(bs);
    let descs_per_block = bs / desc_size as u64;
    let it_blks = itable_blocks(&sb, bs);

    // 计算无需改动 inode 7 (resize_inode) 的安全最大可扩容块组数
    let max_gdt_blocks = if sb.feature_compat & COMPAT_RESIZE_INODE != 0 {
        old_gdt_blocks
    } else {
        old_gdt_blocks.saturating_add(u64::from(sb.reserved_gdt_blocks))
    };
    let mut max_groups = max_gdt_blocks.saturating_mul(descs_per_block);
    let inode_group_cap = u64::from(u32::MAX) / u64::from(ipg);
    max_groups = max_groups.min(inode_group_cap);
    let mut max_grow_blocks = first_data.saturating_add(max_groups.saturating_mul(bpg));
    if sb.feature_incompat & INCOMPAT_64BIT == 0 {
        max_grow_blocks = max_grow_blocks.min(u64::from(u32::MAX));
    }

    // 读取全部块组描述符
    let gdt_off = gdt_start_block(bs) * bs;
    let gdt_raw = get(r, gdt_off, old_groups as usize * desc_size)?;
    let mut groups = Vec::with_capacity(old_groups as usize);
    for g in 0..old_groups {
        let s = g as usize * desc_size;
        groups.push(GroupDescriptor::read_from(&gdt_raw[s..s + desc_size], desc_size).map_err(fail)?);
    }

    // 1. 扫描所有已分配 inode，区分不可搬移固定块与可安全搬移常规文件
    let mut hard_min_blocks = first_data + 1 + old_gdt_blocks + u64::from(sb.reserved_gdt_blocks);
    let mut hard_blocker_reason: Option<String> = None;
    let mut max_used_inode_group = 0u32;
    let mut relocatable_files: Vec<(u32, Vec<u64>, Vec<u64>)> = Vec::new();
    let mut fixed_nonmeta_blocks: HashSet<u64> = HashSet::new();

    // 组 0 自身元数据始终必须保留
    hard_min_blocks = hard_min_blocks
        .max(groups[0].block_bitmap + 1)
        .max(groups[0].inode_bitmap + 1)
        .max(groups[0].inode_table + it_blks);

    let first_user_ino = sb.first_ino.max(11);
    for g in 0..old_groups {
        let gd = groups[g as usize];
        if gd.flags & BG_INODE_UNINIT != 0 || gd.free_inodes_count == ipg {
            continue;
        }
        let ibm = read_blk_ro(r, bs, vol_bytes, gd.inode_bitmap)?;
        for local in 0..ipg {
            let idx = local as usize;
            if ibm[idx / 8] & (1u8 << (idx % 8)) == 0 {
                continue;
            }
            let ino = g * ipg + local + 1;
            if g > max_used_inode_group {
                max_used_inode_group = g;
            }
            let ino_off = gd.inode_table * bs + u64::from(local) * u64::from(sb.inode_size);
            let raw_ino = get(r, ino_off, usize::from(sb.inode_size))?;
            let inode = Inode::read_from(&raw_ino, sb.inode_size).map_err(fail)?;
            if inode.links_count == 0 && ino >= first_user_ino {
                continue;
            }
            // 读取该 inode 的块映射（内联数据/快速符号链接不占外部数据块）
            let mode_type = inode.mode & 0o170000;
            let is_fast_symlink = mode_type == 0o120000 && inode.blocks == 0;
            if is_fast_symlink || inode.flags.contains(InodeFlags::INLINE_DATA) {
                if ino >= first_user_ino && g > 0 {
                    // 高区组内仍被占用的 inode 会阻止裁掉该块组
                    let g_need = first_data + u64::from(g) * bpg + 1;
                    if g_need > hard_min_blocks {
                        hard_min_blocks = g_need;
                        hard_blocker_reason =
                            Some(format!("块组 {g} 中存在已分配 inode #{ino}，暂不可裁减该块组"));
                    }
                }
                continue;
            }

            let (data_opt, meta_blks, has_uninit_or_hole) =
                read_inode_map_ro(r, bs, vol_bytes, &inode)?;
            let is_relocatable_reg = ino >= first_user_ino
                && mode_type == 0o100000
                && inode.file_acl == 0
                && !has_uninit_or_hole
                && !inode.flags.contains(InodeFlags::ENCRYPT)
                && !inode.flags.contains(InodeFlags::EA_INODE)
                && !inode.flags.contains(InodeFlags::INLINE_DATA)
                && (inode.flags.bits() & IMMUTABLE_FL == 0)
                && (sb.feature_incompat & INCOMPAT_EXTENTS != 0
                    || data_opt.len() <= 12 + (bs as usize / 4) + (bs as usize / 4).pow(2));

            if is_relocatable_reg {
                let dense: Vec<u64> = data_opt.into_iter().flatten().collect();
                relocatable_files.push((ino, dense, meta_blks));
            } else {
                // 不可搬移对象（系统保留 inode、journal inode 8、目录、符号链接、含 xattr/加密/稀疏等）
                for b in data_opt.into_iter().flatten().chain(meta_blks.into_iter()) {
                    fixed_nonmeta_blocks.insert(b);
                    if b + 1 > hard_min_blocks {
                        hard_min_blocks = b + 1;
                        let kind = if ino == 8 {
                            "日志区（journal inode #8）"
                        } else if ino < first_user_ino {
                            "系统保留元数据"
                        } else if mode_type == 0o040000 {
                            "目录块"
                        } else {
                            "不可搬移特殊文件"
                        };
                        hard_blocker_reason = Some(format!(
                            "尾部块 #{b} 被{kind}（inode #{ino}）占用，禁止直接越过该边界收缩"
                        ));
                    }
                }
                if inode.file_acl != 0 {
                    fixed_nonmeta_blocks.insert(inode.file_acl);
                    if inode.file_acl + 1 > hard_min_blocks {
                        hard_min_blocks = inode.file_acl + 1;
                        hard_blocker_reason = Some(format!(
                            "尾部块 #{} 被外置扩展属性（inode #{ino}）占用",
                            inode.file_acl
                        ));
                    }
                }
            }
        }
    }

    // 确保所有含已分配 inode 的块组（0..=max_used_inode_group）自身及元数据块都被完整保留
    for g in 0..=max_used_inode_group {
        let gd = groups[g as usize];
        let g_start = first_data + u64::from(g) * bpg;
        let g_meta_end = if group_has_super(&sb, g) {
            g_start + 1 + old_gdt_blocks + u64::from(sb.reserved_gdt_blocks)
        } else {
            g_start + 1
        }
        .max(gd.block_bitmap + 1)
        .max(gd.inode_bitmap + 1)
        .max(gd.inode_table + it_blks);
        if g_meta_end > hard_min_blocks {
            hard_min_blocks = g_meta_end;
            if g > 0 {
                hard_blocker_reason = Some(format!(
                    "块组 {g} 含有已分配 inode，至少需保留至块 #{g_meta_end}"
                ));
            }
        }
    }

    // 若启用 COMPAT_RESIZE_INODE，保留足够块组使 gdt_blocks 不缩减
    if sb.feature_compat & COMPAT_RESIZE_INODE != 0 && old_gdt_blocks > 1 {
        let min_keep_groups = (old_gdt_blocks - 1) * descs_per_block + 1;
        let need_blk = first_data + (min_keep_groups - 1) * bpg + 1;
        if need_blk > hard_min_blocks {
            hard_min_blocks = need_blk;
            hard_blocker_reason = Some(
                "卷启用 resize_inode 且跨多个 GDT 块，收缩不可缩减 GDT 块数".into(),
            );
        }
    }

    // 2. 计算为容纳所有可搬移常规文件所需的最小总块数 min_blocks
    let total_reloc_blocks: u64 = relocatable_files
        .iter()
        .map(|(_, d, m)| d.len() as u64 + m.len() as u64 + 2)
        .sum();

    // 精确扫描低区容量：从 hard_min_blocks 起找到首个满足
    // 「< cut 区间内总容量 - 保留组元数据 - 不可搬移块 >= total_reloc_blocks + 8」的最小截断点
    let mut min_blocks = hard_min_blocks.min(old_blocks);
    loop {
        if min_blocks >= old_blocks {
            min_blocks = old_blocks;
            break;
        }
        let keep_groups = ((min_blocks - first_data).div_ceil(bpg)).max(1) as u32;
        // 确认所有保留组 0..keep_groups 的元数据都落在 < min_blocks 内
        let mut meta_needed = min_blocks;
        let mut meta_blocks_count = 0u64;
        for g in 0..keep_groups {
            let gd = groups[g as usize];
            let g_start = first_data + u64::from(g) * bpg;
            let super_cnt = if group_has_super(&sb, g) {
                1 + old_gdt_blocks + u64::from(sb.reserved_gdt_blocks)
            } else {
                0
            };
            meta_needed = meta_needed
                .max(g_start + super_cnt)
                .max(gd.block_bitmap + 1)
                .max(gd.inode_bitmap + 1)
                .max(gd.inode_table + it_blks);
            meta_blocks_count += super_cnt + 2 + it_blks;
        }
        if meta_needed > min_blocks {
            min_blocks = meta_needed;
            continue;
        }
        let fixed_cnt = fixed_nonmeta_blocks
            .iter()
            .filter(|&&b| b < min_blocks)
            .count() as u64;
        let usable_for_reloc = min_blocks
            .saturating_sub(first_data)
            .saturating_sub(meta_blocks_count)
            .saturating_sub(fixed_cnt);
        let need_space = total_reloc_blocks.saturating_add(16);
        if usable_for_reloc >= need_space {
            break;
        }
        min_blocks = min_blocks.saturating_add(need_space - usable_for_reloc);
    }

    Ok(ExtPlan {
        fs_name: detect_ext_name(&sb).to_owned(),
        block_size: bs,
        first_data_block: first_data,
        blocks_per_group: bpg,
        inodes_per_group: ipg,
        desc_size,
        old_blocks,
        old_groups,
        old_gdt_blocks,
        max_grow_blocks,
        hard_min_blocks,
        min_blocks,
        relocatable_files,
        hard_blocker_reason,
        max_used_inode_group,
    })
}

/// `Disk::assess_resize` 的 ext2/ext3/ext4 只读安全可行性评估入口。
pub(crate) fn assess_resize<R: Read + Seek>(
    r: &mut R,
    number: u32,
    ss: u32,
    current_sectors: u64,
    target_sectors: u64,
    max_sectors: u64,
) -> Result<ResizeAssessment> {
    let s = u64::from(ss);
    let old_len = current_sectors * s;
    let plan = match analyze_ext(r, old_len) {
        Ok(p) => p,
        Err(e) => {
            return Ok(ResizeAssessment {
                partition: number,
                fs: "ext".into(),
                current_sectors,
                target_sectors,
                min_sectors: current_sectors,
                max_sectors: current_sectors,
                feasible: false,
                relocation_bytes: 0,
                warnings: Vec::new(),
                blockers: vec![ResizeBlocker {
                    code: "EXT_NOT_ELIGIBLE".into(),
                    detail: e.to_string(),
                    blocking_sector: None,
                }],
            });
        }
    };

    let bs = plan.block_size;
    let min_sectors = (plan.min_blocks * bs).div_ceil(s).min(current_sectors);
    let gdt_max_sectors = (plan.max_grow_blocks.saturating_mul(bs)) / s;
    let effective_max = max_sectors.min(gdt_max_sectors).max(current_sectors);

    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    let mut relocation_bytes = 0u64;

    let target_bytes = target_sectors.saturating_mul(s);
    if target_sectors == 0 {
        blockers.push(ResizeBlocker {
            code: "INVALID_TARGET".into(),
            detail: "目标容量不能为零".into(),
            blocking_sector: Some(min_sectors),
        });
    } else if !target_bytes.is_multiple_of(bs) {
        blockers.push(ResizeBlocker {
            code: "EXT_UNALIGNED_TARGET".into(),
            detail: format!("ext 目标容量必须对齐到文件系统块大小（{bs} 字节）"),
            blocking_sector: None,
        });
    }

    if target_sectors > max_sectors {
        blockers.push(ResizeBlocker {
            code: "TARGET_EXCEEDS_MAX".into(),
            detail: format!("目标容量 {target_sectors} 扇区超出右侧最大可用 {max_sectors} 扇区"),
            blocking_sector: Some(max_sectors),
        });
    } else if target_sectors > gdt_max_sectors {
        blockers.push(ResizeBlocker {
            code: "EXT_GDT_CAPACITY_LIMIT".into(),
            detail: format!(
                "目标容量超出当前 ext GDT 可扩容上限（最多 {gdt_max_sectors} 扇区）"
            ),
            blocking_sector: Some(gdt_max_sectors),
        });
    }

    if target_sectors > 0 && target_bytes.is_multiple_of(bs) {
        let target_blocks = target_bytes / bs;
        if target_blocks > plan.old_blocks {
            // 校验新增末块组是否放得下元数据
            let new_groups = (target_blocks - plan.first_data_block).div_ceil(plan.blocks_per_group) as u32;
            if new_groups > plan.old_groups {
                let sb_raw: [u8; 1024] = get(r, 1024, 1024)?.try_into().unwrap();
                let sb = SuperBlock::read_from(&sb_raw).map_err(fail)?;
                for g in plan.old_groups..new_groups {
                    let g_start = plan.first_data_block + u64::from(g) * plan.blocks_per_group;
                    let g_len = (target_blocks - g_start).min(plan.blocks_per_group);
                    let meta = new_group_meta_blocks(&sb, bs, plan.old_gdt_blocks, g);
                    if g_len <= meta {
                        blockers.push(ResizeBlocker {
                            code: "EXT_NEW_GROUP_TOO_SMALL".into(),
                            detail: format!(
                                "扩容后新增的末尾块组 {g} 仅剩 {g_len} 块，不足以容纳该组所需 {meta} 个元数据块"
                            ),
                            blocking_sector: Some(((g_start + meta + 1) * bs).div_ceil(s)),
                        });
                    }
                }
            }
        } else if target_blocks < plan.old_blocks {
            if target_blocks < plan.hard_min_blocks {
                let detail = plan.hard_blocker_reason.clone().unwrap_or_else(|| {
                    format!(
                        "目标容量低于不可搬移元数据边界（至少需 {} 扇区）",
                        (plan.hard_min_blocks * bs).div_ceil(s)
                    )
                });
                blockers.push(ResizeBlocker {
                    code: "EXT_TAIL_FIXED_BLOCK".into(),
                    detail,
                    blocking_sector: Some((plan.hard_min_blocks * bs).div_ceil(s)),
                });
            } else if target_blocks < plan.min_blocks {
                blockers.push(ResizeBlocker {
                    code: "EXT_INSUFFICIENT_LOW_FREE".into(),
                    detail: format!(
                        "低区空闲空间不足以容纳待搬移尾部数据，最小可收缩至 {min_sectors} 扇区"
                    ),
                    blocking_sector: Some(min_sectors),
                });
            } else {
                // 精确计算待搬移字节数
                let mut move_blks = 0u64;
                for (_, data_blks, _) in &plan.relocatable_files {
                    move_blks += data_blks.iter().filter(|&&b| b >= target_blocks).count() as u64;
                }
                relocation_bytes = move_blks * bs;
                if relocation_bytes > 0 {
                    warnings.push(format!(
                        "收缩前需将尾部 {} 个数据块（{} 字节）搬移至低区并逐块回读核验",
                        move_blks, relocation_bytes
                    ));
                }
            }
        }
    }

    Ok(ResizeAssessment {
        partition: number,
        fs: plan.fs_name,
        current_sectors,
        target_sectors,
        min_sectors,
        max_sectors: effective_max,
        feasible: blockers.is_empty(),
        relocation_bytes,
        warnings,
        blockers,
    })
}

/// 执行 ext2/ext3/ext4 离线无损扩容或有条件收缩（工作副本内就地修改）。
pub(crate) fn resize<R: Read + Write + Seek>(
    rw: &mut R,
    _ss: u32,
    old_len: u64,
    new_len: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    if new_len == old_len {
        return Ok(());
    }
    let total = old_len.max(new_len);
    progress(cb, 0, total)?;

    // 1. 先以只读方式做完整前置安全评估（任何不合法条件均零写入返回）
    let plan = analyze_ext(rw, old_len)?;
    let bs = plan.block_size;
    ensure(
        new_len.is_multiple_of(bs),
        format!("ext 文件系统目标容量必须对齐到块大小（{bs} 字节）"),
    )?;
    let new_blocks = new_len / bs;
    ensure(new_blocks >= 16, "ext 文件系统目标容量过小")?;

    if new_blocks > plan.old_blocks {
        grow(rw, old_len, new_len, &plan, cb)
    } else {
        shrink(rw, old_len, new_len, &plan, cb)
    }
}

fn grow<R: Read + Write + Seek>(
    rw: &mut R,
    old_len: u64,
    new_len: u64,
    plan: &ExtPlan,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let bs = plan.block_size;
    let new_blocks = new_len / bs;
    ensure(
        new_blocks <= plan.max_grow_blocks,
        format!(
            "目标容量超出当前 ext GDT 扩容上限（最大 {} 字节）",
            plan.max_grow_blocks * bs
        ),
    )?;
    let new_groups = u32::try_from((new_blocks - plan.first_data_block).div_ceil(plan.blocks_per_group))
        .map_err(|_| bad("扩容后块组数溢出"))?;
    let new_inodes = new_groups
        .checked_mul(plan.inodes_per_group)
        .ok_or_else(|| bad("扩容后 inode 总数超出 32 位上限"))?;

    // 在修改前先校验所有新增块组大小足以放下元数据
    let sb_check: SuperBlock = {
        let raw: [u8; 1024] = get(rw, 1024, 1024)?.try_into().unwrap();
        SuperBlock::read_from(&raw).map_err(fail)?
    };
    let new_gdt_blocks = (u64::from(new_groups) * plan.desc_size as u64).div_ceil(bs);
    let delta_gdt = new_gdt_blocks.saturating_sub(plan.old_gdt_blocks);
    ensure(
        delta_gdt == 0
            || (sb_check.feature_compat & COMPAT_RESIZE_INODE == 0
                && delta_gdt <= u64::from(sb_check.reserved_gdt_blocks)),
        "扩容所需 GDT 块数超出已预留上限",
    )?;
    for g in plan.old_groups..new_groups {
        let g_start = plan.first_data_block + u64::from(g) * plan.blocks_per_group;
        let g_len = (new_blocks - g_start).min(plan.blocks_per_group);
        let meta = new_group_meta_blocks(&sb_check, bs, new_gdt_blocks, g);
        ensure(
            g_len > meta,
            format!("扩容后末尾块组 {g} 仅有 {g_len} 块，不足以容纳该组所需 {meta} 个元数据块"),
        )?;
    }

    // 清零扩展新增区（保证新块组数据与元数据零残留）
    zero(rw, old_len, new_len - old_len, &mut |a, b| {
        cb(a.saturating_mul(new_len / b.max(1)) / 2, new_len)
    })?;

    let mut vol = ExtVol::open(rw, new_len)?;
    let old_groups = vol.group_count;
    let bpg = u64::from(vol.sb.blocks_per_group);
    let ipg = vol.sb.inodes_per_group;
    let first_data = u64::from(vol.sb.first_data_block);
    let it_blks = itable_blocks(&vol.sb, bs);
    let bbm_cov = (vol.sb.blocks_per_group / 8) as usize;
    let ibm_cov = ipg.div_ceil(8) as usize;

    // 1. 扩展原有最后一个块组（如果它原本未满 blocks_per_group）
    let last_old = old_groups - 1;
    let old_last_len = u64::from(group_block_count(&vol.sb, last_old));
    // 先把逻辑块总数更新为 new_blocks，使 write_block 允许写入新块组
    vol.sb.blocks_count = new_blocks;
    vol.sb.inodes_count = new_inodes;
    if delta_gdt > 0 {
        vol.sb.reserved_gdt_blocks -= delta_gdt as u16;
        w16(&mut vol.sb_raw, 0xCE, vol.sb.reserved_gdt_blocks);
    }

    let new_last_len = (new_blocks - (first_data + u64::from(last_old) * bpg)).min(bpg);
    if new_last_len > old_last_len {
        let mut bm = vol.load_block_bitmap(last_old, true)?;
        for rel in (old_last_len as usize)..(new_last_len as usize) {
            bm[rel / 8] &= !(1u8 << (rel % 8));
        }
        // 确保超出 new_last_len 的尾位保持为 1
        for rel in (new_last_len as usize)..(bs as usize * 8) {
            bm[rel / 8] |= 1u8 << (rel % 8);
        }
        let delta = (new_last_len - old_last_len) as u32;
        vol.groups[last_old as usize].free_blocks_count += delta;
        vol.sb.free_blocks_count += u64::from(delta);
        vol.set_block_bitmap_cache(last_old, bm);
    }

    // 2. 初始化每个新增块组 old_groups..new_groups
    let zero_blk = vec![0u8; bs as usize];
    for g in old_groups..new_groups {
        progress(
            cb,
            new_len / 2
                + (new_len / 2) * u64::from(g - old_groups) / u64::from((new_groups - old_groups).max(1)),
            new_len,
        )?;
        let g_start = first_data + u64::from(g) * bpg;
        let g_len = (new_blocks - g_start).min(bpg);
        let super_part = if group_has_super(&vol.sb, g) {
            1 + new_gdt_blocks + u64::from(vol.sb.reserved_gdt_blocks)
        } else {
            0
        };
        let bbm_blk = g_start + super_part;
        let ibm_blk = bbm_blk + 1;
        let itable_blk = ibm_blk + 1;
        let used_meta = super_part + 2 + it_blks;
        let free_blks = (g_len - used_meta) as u32;

        // 构造块位图：0..used_meta 标 1，used_meta..g_len 标 0，g_len..bs*8 标 1
        let mut bbm = vec![0u8; bs as usize];
        for rel in 0..(used_meta as usize) {
            bbm[rel / 8] |= 1u8 << (rel % 8);
        }
        for rel in (g_len as usize)..(bs as usize * 8) {
            bbm[rel / 8] |= 1u8 << (rel % 8);
        }
        vol.write_block(bbm_blk, &bbm)?;

        // 构造 inode 位图：0..ipg 全 0，ipg..bs*8 全 1
        let mut ibm = vec![0u8; bs as usize];
        for rel in (ipg as usize)..(bs as usize * 8) {
            ibm[rel / 8] |= 1u8 << (rel % 8);
        }
        vol.write_block(ibm_blk, &ibm)?;

        // 清零整个新块组 inode 表
        for b in itable_blk..itable_blk + it_blks {
            vol.write_block(b, &zero_blk)?;
        }

        let bbm_csum = if vol.has_csum {
            let c = crc32c(vol.base_seed, &bbm[..bbm_cov]);
            if vol.desc_size >= 64 { c } else { c & 0xFFFF }
        } else {
            0
        };
        let ibm_csum = if vol.has_csum {
            let c = crc32c(vol.base_seed, &ibm[..ibm_cov]);
            if vol.desc_size >= 64 { c } else { c & 0xFFFF }
        } else {
            0
        };
        let flags = if vol.has_csum || vol.has_gdt_csum {
            BG_INODE_ZEROED
        } else {
            0
        };
        let itable_unused = if vol.has_csum || vol.has_gdt_csum {
            ipg
        } else {
            0
        };

        let mut gd = GroupDescriptor::default();
        gd.block_bitmap = bbm_blk;
        gd.inode_bitmap = ibm_blk;
        gd.inode_table = itable_blk;
        gd.free_blocks_count = free_blks;
        gd.free_inodes_count = ipg;
        gd.used_dirs_count = 0;
        gd.flags = flags;
        gd.itable_unused = itable_unused;
        gd.block_bitmap_csum = bbm_csum;
        gd.inode_bitmap_csum = ibm_csum;

        let mut raw = vec![0u8; vol.desc_size];
        gd.write_to(&mut raw, vol.desc_size).map_err(fail)?;
        let csum = vol.group_desc_checksum(g, &raw);
        gd.checksum = csum;
        w16(&mut raw, GroupDescriptor::CHECKSUM_OFFSET, csum);

        vol.groups.push(gd);
        vol.groups_raw.push(raw);
        vol.mark_group_dirty(g);
        vol.sb.free_blocks_count += u64::from(free_blks);
        vol.sb.free_inodes_count += ipg;
    }

    vol.group_count = new_groups;
    vol.mark_sb_dirty();
    vol.commit()?;
    vol.sync_backup_superblocks_and_gdt()?;
    progress(cb, new_len, new_len)
}

fn shrink<R: Read + Write + Seek>(
    rw: &mut R,
    old_len: u64,
    new_len: u64,
    plan: &ExtPlan,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let bs = plan.block_size;
    let new_blocks = new_len / bs;
    ensure(
        new_blocks >= plan.hard_min_blocks,
        plan.hard_blocker_reason
            .clone()
            .unwrap_or_else(|| "目标容量低于不可搬移元数据边界，无法收缩".into()),
    )?;
    ensure(
        new_blocks >= plan.min_blocks,
        format!(
            "低区空闲空间不足以搬移尾部文件数据，最小可收缩至 {} 字节",
            plan.min_blocks * bs
        ),
    )?;
    let new_groups = u32::try_from((new_blocks - plan.first_data_block).div_ceil(plan.blocks_per_group))
        .map_err(|_| bad("收缩后块组数溢出"))?;
    ensure(
        new_groups > plan.max_used_inode_group,
        "目标范围试图裁减仍含已分配 inode 的块组",
    )?;

    let mut vol = ExtVol::open(rw, old_len)?;
    let old_groups = vol.group_count;
    let bpg = u64::from(vol.sb.blocks_per_group);
    let ipg = vol.sb.inodes_per_group;
    let first_data = u64::from(vol.sb.first_data_block);
    let it_blks = itable_blocks(&vol.sb, bs);

    // 若启用了 flex_bg，先收集被裁掉块组（new_groups..old_groups）中落入 < new_blocks 的元数据块
    // 注意：不能在搬移文件前释放它们（否则先被数据覆写），应在搬移完并准备裁组时统一释放！
    let mut dropped_low_meta: Vec<u64> = Vec::new();
    for g in new_groups..old_groups {
        let gd = vol.groups[g as usize];
        // 安全校验：确认被裁块组确实没有已分配 inode
        ensure(
            gd.free_inodes_count == ipg,
            format!("待裁减块组 {g} 仍存在已分配 inode"),
        )?;
        if gd.block_bitmap < new_blocks {
            dropped_low_meta.push(gd.block_bitmap);
        }
        if gd.inode_bitmap < new_blocks {
            dropped_low_meta.push(gd.inode_bitmap);
        }
        for b in gd.inode_table..gd.inode_table + it_blks {
            if b < new_blocks {
                dropped_low_meta.push(b);
            }
        }
    }

    // 阶段 1：搬移尾部常规文件的数据块与元索引块到 `< new_blocks`
    let files_to_move: Vec<&(u32, Vec<u64>, Vec<u64>)> = plan
        .relocatable_files
        .iter()
        .filter(|(_, d, m)| {
            d.iter().any(|&b| b >= new_blocks) || m.iter().any(|&b| b >= new_blocks)
        })
        .collect();
    let total_move_blks: u64 = files_to_move
        .iter()
        .map(|(_, d, _)| d.iter().filter(|&&b| b >= new_blocks).count() as u64)
        .sum();
    let mut moved_blks = 0u64;

    for (ino, old_data, old_meta) in files_to_move {
        let ino = *ino;
        let mut inode = vol.read_inode(ino)?;
        let need_data = old_data.iter().filter(|&&b| b >= new_blocks).count();
        let new_alloc = vol.alloc_blocks_below(need_data, new_blocks, 0)?;
        let mut alloc_iter = new_alloc.into_iter();
        let mut new_data = Vec::with_capacity(old_data.len());
        let mut replaced_old = Vec::with_capacity(need_data);

        for &blk in old_data {
            if blk >= new_blocks {
                let dst = alloc_iter
                    .next()
                    .ok_or_else(|| bad("低区分配块数与预期不符"))?;
                let payload = vol.read_block(blk)?;
                vol.write_block(dst, &payload)?;
                // 逐块回读校验，杜绝静默拷贝错误
                let verify = vol.read_block(dst)?;
                ensure(verify == payload, format!("搬移数据块 {blk} -> {dst} 后回读校验失败"))?;
                new_data.push(dst);
                replaced_old.push(blk);
                moved_blks += 1;
                if total_move_blks > 0 {
                    progress(cb, moved_blks * (old_len / 2) / total_move_blks, old_len)?;
                }
            } else {
                new_data.push(blk);
            }
        }

        // 先释放旧索引块与旧高区数据块，再在 `< new_blocks` 重建 extent/间接块映射
        for &m in old_meta {
            vol.free_block(m)?;
        }
        for old_b in replaced_old {
            vol.free_block(old_b)?;
        }
        vol.write_inode_dense_blocks_below(ino, &mut inode, &new_data, 0, new_blocks)?;
        vol.write_inode(ino, &inode)?;
    }

    // 阶段 2：最终核验尾部 [new_blocks .. old_blocks) 中不存在任何残留业务占用块
    let last_new = new_groups - 1;
    let old_last_len = u64::from(group_block_count(&vol.sb, last_new));
    let new_last_len = (new_blocks - (first_data + u64::from(last_new) * bpg)).min(bpg);
    if new_last_len < old_last_len {
        let bm = vol.load_block_bitmap(last_new, true)?;
        for rel in (new_last_len as usize)..(old_last_len as usize) {
            ensure(
                bm[rel / 8] & (1u8 << (rel % 8)) == 0,
                format!(
                    "收缩核验失败：末保留块组 {last_new} 偏移 {rel} 处仍存在未释放块"
                ),
            )?;
        }
    }

    // 阶段 3：释放被裁块组落在低区（flex_bg）里的元数据块
    for low_meta in dropped_low_meta {
        vol.free_block(low_meta)?;
    }

    // 阶段 4：截断最后保留块组的块位图尾部（将 [new_last_len .. old_last_len) 置 1）
    if new_last_len < old_last_len {
        let mut bm = vol.load_block_bitmap(last_new, true)?;
        for rel in (new_last_len as usize)..(old_last_len as usize) {
            bm[rel / 8] |= 1u8 << (rel % 8);
        }
        let cut_here = (old_last_len - new_last_len) as u32;
        vol.groups[last_new as usize].free_blocks_count = vol.groups[last_new as usize]
            .free_blocks_count
            .checked_sub(cut_here)
            .ok_or_else(|| bad("收缩末块组空闲计数下溢"))?;
        vol.set_block_bitmap_cache(last_new, bm);
    }

    // 阶段 5：裁减多余块组并精确汇总新自由块/自由 inode 计数
    vol.groups.truncate(new_groups as usize);
    vol.groups_raw.truncate(new_groups as usize);
    vol.group_count = new_groups;
    vol.sb.blocks_count = new_blocks;
    vol.sb.inodes_count = new_groups * ipg;
    vol.sb.free_blocks_count = vol
        .groups
        .iter()
        .map(|g| u64::from(g.free_blocks_count))
        .sum();
    vol.sb.free_inodes_count = vol.groups.iter().map(|g| g.free_inodes_count).sum();
    if vol.sb.r_blocks_count >= new_blocks / 2 {
        // 保持最多 5% 预留，避免 r_blocks_count >= blocks_count 引发 e2fsck 告警
        vol.sb.r_blocks_count = new_blocks / 20;
    }

    // 若新 GDT 块数减少（仅在无 resize_inode 时允许），释放各保留 has_super 组的多余 GDT 块
    let new_gdt_blocks = (u64::from(new_groups) * vol.desc_size as u64).div_ceil(bs);
    if new_gdt_blocks < plan.old_gdt_blocks {
        for g in 0..new_groups {
            if group_has_super(&vol.sb, g) {
                let g_start = first_data + u64::from(g) * bpg;
                for extra in (1 + new_gdt_blocks)..(1 + plan.old_gdt_blocks) {
                    vol.free_block(g_start + extra)?;
                }
            }
        }
    }

    vol.mark_sb_dirty();
    vol.commit()?;
    vol.sync_backup_superblocks_and_gdt()?;
    progress(cb, old_len, old_len)
}
