//! ext2/ext3/ext4 离线卷读写内核与文件写入引擎（新建目录、导入文件、改名/移动、删除）。
//! 支持 1/2/4 KiB 块、extent 树（含多层外部索引节点）与经典直接/多级间接块、
//! 线性 `dir_entry_2` 目录、可选 `metadata_csum` CRC32C 与 `uninit_bg` CRC16、32/64 字节 GDT。
//! 遇到脏日志、错误状态或不支持的特性（bigalloc/meta_bg/inline_data/encrypt/htree 等）时
//! 在零写入状态下安全拒绝并返回明确中文说明。
use crate::format::fail;
use crate::util::*;
use ferrosys::{
    Timestamp, crc32c,
    ext::{
        ExtentNode,
        extent::{
            MAX_EXTENT_LEN, build_tree, node_capacity, parse_node, plan_tree, tail_offset,
            write_node,
        },
        ondisk::{
            BG_BLOCK_UNINIT, BG_INODE_UNINIT, BG_INODE_ZEROED, DIR_TAIL_LEN, DirEntry,
            ExtentHeader, ExtentLeaf, FileType, GroupDescriptor, Inode, InodeFlags, STATE_ERRORS,
            SUPERBLOCK_MAGIC, SuperBlock, extra_isize_for, min_rec_len, superblock_checksum,
            write_dir_tail,
        },
    },
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Result, Seek, Write};

// ---- ext 特性标志位 ----
pub(crate) const COMPAT_SPARSE_SUPER2: u32 = 0x0200;

pub(crate) const INCOMPAT_FILETYPE: u32 = 0x0002;
pub(crate) const INCOMPAT_RECOVER: u32 = 0x0004;
pub(crate) const INCOMPAT_JOURNAL_DEV: u32 = 0x0008;
pub(crate) const INCOMPAT_META_BG: u32 = 0x0010;
pub(crate) const INCOMPAT_EXTENTS: u32 = 0x0040;
pub(crate) const INCOMPAT_64BIT: u32 = 0x0080;
pub(crate) const INCOMPAT_MMP: u32 = 0x0100;
pub(crate) const INCOMPAT_FLEX_BG: u32 = 0x0200;
pub(crate) const INCOMPAT_EA_INODE: u32 = 0x0400;
pub(crate) const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub(crate) const INCOMPAT_LARGEDIR: u32 = 0x4000;
pub(crate) const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub(crate) const INCOMPAT_ENCRYPT: u32 = 0x1_0000;
pub(crate) const INCOMPAT_CASEFOLD: u32 = 0x2_0000;

pub(crate) const RO_COMPAT_SPARSE_SUPER: u32 = 0x0001;
pub(crate) const RO_COMPAT_LARGE_FILE: u32 = 0x0002;
pub(crate) const RO_COMPAT_GDT_CSUM: u32 = 0x0010;
pub(crate) const RO_COMPAT_DIR_NLINK: u32 = 0x0020;
pub(crate) const RO_COMPAT_BIGALLOC: u32 = 0x0200;
pub(crate) const RO_COMPAT_METADATA_CSUM: u32 = 0x0400;

const SUPPORTED_INCOMPAT_MASK: u32 = INCOMPAT_FILETYPE
    | INCOMPAT_EXTENTS
    | INCOMPAT_64BIT
    | INCOMPAT_FLEX_BG
    | INCOMPAT_EA_INODE
    | INCOMPAT_CSUM_SEED
    | INCOMPAT_LARGEDIR
    | INCOMPAT_INLINE_DATA
    | INCOMPAT_ENCRYPT;

pub(crate) const ROOT_INO: u32 = 2;
const GOOD_OLD_SIZE: usize = 128;

pub(crate) fn now_ts() -> Timestamp {
    Timestamp::from_secs(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64,
    )
}

fn is_power_of(mut n: u32, base: u32) -> bool {
    if n == 0 || base <= 1 {
        return false;
    }
    while n > 1 {
        if !n.is_multiple_of(base) {
            return false;
        }
        n /= base;
    }
    true
}

/// 判断块组 `group` 是否按当前超级块配置存储备份超级块与备份 GDT。
pub(crate) fn group_has_super(sb: &SuperBlock, group: u32) -> bool {
    if group == 0 {
        return true;
    }
    if sb.feature_compat & COMPAT_SPARSE_SUPER2 != 0 {
        return (sb.backup_bgs[0] != 0 && sb.backup_bgs[0] == group)
            || (sb.backup_bgs[1] != 0 && sb.backup_bgs[1] == group);
    }
    if sb.feature_ro_compat & RO_COMPAT_SPARSE_SUPER != 0 {
        return group == 1 || is_power_of(group, 3) || is_power_of(group, 5) || is_power_of(group, 7);
    }
    true
}

/// 计算 `uninit_bg` (`RO_COMPAT_GDT_CSUM`) 的块组描述符 CRC16。
pub(crate) fn group_desc_crc16(uuid: &[u8; 16], group: u32, desc: &[u8]) -> u16 {
    let field = GroupDescriptor::CHECKSUM_OFFSET;
    let after = desc.get(field + 2..).unwrap_or_default();
    [
        uuid.as_slice(),
        &group.to_le_bytes(),
        &desc[..field.min(desc.len())],
        after,
    ]
    .iter()
    .flat_map(|part| part.iter())
    .fold(0xFFFF_u16, |crc, &byte| {
        (0..8).fold(crc ^ u16::from(byte), |c, _| {
            if c & 1 == 0 {
                c >> 1
            } else {
                (c >> 1) ^ 0xA001
            }
        })
    })
}

/// 计算块组 `g` 拥有的实际块数（最后一个块组可能不满 `blocks_per_group`）。
pub(crate) fn group_block_count(sb: &SuperBlock, group: u32) -> u32 {
    let first = u64::from(sb.first_data_block) + u64::from(group) * u64::from(sb.blocks_per_group);
    sb.blocks_count
        .saturating_sub(first)
        .min(u64::from(sb.blocks_per_group)) as u32
}

/// 校验 ext 超级块是否满足离线安全修改的前置条件。
pub(crate) fn validate_sb_for_edit(sb: &SuperBlock, sb_raw: &[u8; 1024], vol_bytes: u64) -> Result<()> {
    ensure(sb.magic == SUPERBLOCK_MAGIC, "无效的 ext 超级块魔数")?;
    let bs = 1024u64
        .checked_shl(sb.log_block_size)
        .ok_or_else(|| bad("ext 块大小位移溢出"))?;
    ensure(
        matches!(bs, 1024 | 2048 | 4096),
        format!("当前离线修改仅支持 1/2/4 KiB 块的 ext2/3/4 卷（当前 {bs} B）"),
    )?;
    ensure(
        sb.blocks_per_group > 0
            && sb.inodes_per_group > 0
            && sb.blocks_per_group.is_multiple_of(8)
            && sb.inodes_per_group.is_multiple_of(8),
        "ext 块组几何参数异常",
    )?;
    ensure(
        sb.blocks_count >= 16
            && sb.blocks_count
                .checked_mul(bs)
                .is_some_and(|n| n <= vol_bytes),
        "ext 声明容量超出分区边界",
    )?;
    if sb.feature_ro_compat & RO_COMPAT_METADATA_CSUM != 0 {
        let expected = superblock_checksum(sb_raw);
        let stored = u32le(sb_raw, 1020);
        ensure(
            expected == stored,
            "ext4 超级块 CRC32C 校验失败，请先核查镜像完整性",
        )?;
    }
    ensure(
        sb.feature_incompat & INCOMPAT_RECOVER == 0,
        "ext3/ext4 存在未重放的脏日志（NEEDS_RECOVERY），请先正常挂载或执行 e2fsck 恢复后再做离线修改",
    )?;
    ensure(
        sb.state & STATE_ERRORS == 0,
        "ext 文件系统已标记包含未修复错误（ERRORS_FS），禁止在带错卷上执行离线修改",
    )?;
    ensure(
        sb.feature_incompat & INCOMPAT_JOURNAL_DEV == 0,
        "不支持对外部日志设备卷执行离线修改",
    )?;
    ensure(
        sb.feature_incompat & INCOMPAT_MMP == 0,
        "不支持对启用多主机保护（MMP）的 ext 卷执行离线修改",
    )?;
    ensure(
        sb.feature_incompat & INCOMPAT_META_BG == 0,
        "暂不支持对启用 meta_bg 特性的 ext 卷执行离线修改",
    )?;
    ensure(
        sb.feature_incompat & INCOMPAT_CASEFOLD == 0,
        "暂不支持对启用大小写折叠（casefold）的 ext 卷执行离线修改",
    )?;
    ensure(
        sb.feature_ro_compat & RO_COMPAT_BIGALLOC == 0,
        "暂不支持对启用 bigalloc 特性的 ext 卷执行离线修改",
    )?;
    ensure(
        sb.feature_incompat & !SUPPORTED_INCOMPAT_MASK == 0,
        format!(
            "ext 卷包含暂不支持的不兼容特性位 {:#x}，已安全拒绝修改",
            sb.feature_incompat & !SUPPORTED_INCOMPAT_MASK
        ),
    )?;
    let desc_size = effective_desc_size(sb);
    ensure(
        desc_size == GroupDescriptor::SIZE_32 || desc_size == GroupDescriptor::SIZE_64,
        format!("不支持的 ext 块组描述符长度 {desc_size}"),
    )?;
    ensure(
        sb.inode_size as usize >= GOOD_OLD_SIZE
            && sb.inode_size.is_power_of_two()
            && u64::from(sb.inode_size) <= bs,
        "ext inode 尺寸无效",
    )?;
    Ok(())
}

pub(crate) fn effective_desc_size(sb: &SuperBlock) -> usize {
    if sb.feature_incompat & INCOMPAT_64BIT != 0 {
        usize::from(sb.desc_size).max(GroupDescriptor::SIZE_64)
    } else {
        GroupDescriptor::SIZE_32
    }
}

pub(crate) fn gdt_start_block(block_size: u64) -> u64 {
    if block_size == 1024 { 2 } else { 1 }
}

pub(crate) fn itable_blocks(sb: &SuperBlock, block_size: u64) -> u64 {
    (u64::from(sb.inodes_per_group) * u64::from(sb.inode_size)).div_ceil(block_size)
}

/// 内存中维护的 ext2/3/4 离线卷会话，所有变更先在缓存中同步并在 `commit()` 时统一刷回。
pub(crate) struct ExtVol<'a, R> {
    pub(crate) rw: &'a mut R,
    pub(crate) vol_bytes: u64,
    pub(crate) sb_raw: [u8; 1024],
    pub(crate) sb: SuperBlock,
    pub(crate) block_size: u64,
    pub(crate) desc_size: usize,
    pub(crate) group_count: u32,
    pub(crate) has_csum: bool,
    pub(crate) has_gdt_csum: bool,
    pub(crate) has_extents: bool,
    pub(crate) has_64bit: bool,
    pub(crate) has_filetype: bool,
    pub(crate) base_seed: u32,
    pub(crate) groups: Vec<GroupDescriptor>,
    pub(crate) groups_raw: Vec<Vec<u8>>,
    bbm_cache: HashMap<u32, Vec<u8>>,
    ibm_cache: HashMap<u32, Vec<u8>>,
    dirty_bbm: HashSet<u32>,
    dirty_ibm: HashSet<u32>,
    dirty_gdt: HashSet<u32>,
    dirty_sb: bool,
}

impl<'a, R: Read + Write + Seek> ExtVol<'a, R> {
    pub(crate) fn open(rw: &'a mut R, vol_bytes: u64) -> Result<Self> {
        ensure(vol_bytes >= 2048, "镜像太小，无法包含 ext 超级块")?;
        let raw_vec = get(rw, 1024, 1024)?;
        let sb_raw: [u8; 1024] = raw_vec.try_into().unwrap();
        let sb = SuperBlock::read_from(&sb_raw).map_err(fail)?;
        validate_sb_for_edit(&sb, &sb_raw, vol_bytes)?;

        let block_size = 1024u64 << sb.log_block_size;
        let desc_size = effective_desc_size(&sb);
        let data_blocks = sb
            .blocks_count
            .checked_sub(u64::from(sb.first_data_block))
            .ok_or_else(|| bad("ext 块计数异常"))?;
        let group_count_u64 = data_blocks.div_ceil(u64::from(sb.blocks_per_group));
        let group_count =
            u32::try_from(group_count_u64).map_err(|_| bad("ext 块组数量超出 32 位上限"))?;
        ensure(
            u64::from(group_count) * u64::from(sb.inodes_per_group) == u64::from(sb.inodes_count),
            "ext 超级块总 inode 数与块组数不匹配",
        )?;

        let has_csum = sb.feature_ro_compat & RO_COMPAT_METADATA_CSUM != 0;
        let has_gdt_csum = !has_csum && (sb.feature_ro_compat & RO_COMPAT_GDT_CSUM != 0);
        let has_extents = sb.feature_incompat & INCOMPAT_EXTENTS != 0;
        let has_64bit = sb.feature_incompat & INCOMPAT_64BIT != 0;
        let has_filetype = sb.feature_incompat & INCOMPAT_FILETYPE != 0;
        let base_seed = if !has_csum {
            0
        } else if sb.feature_incompat & INCOMPAT_CSUM_SEED != 0 {
            sb.checksum_seed
        } else {
            crc32c(!0, &sb.uuid)
        };

        let gdt_off = gdt_start_block(block_size) * block_size;
        let gdt_bytes = usize::try_from(u64::from(group_count) * desc_size as u64)
            .map_err(|_| bad("GDT 尺寸溢出"))?;
        ensure(
            gdt_off + gdt_bytes as u64 <= vol_bytes,
            "ext 块组描述符表超出分区范围",
        )?;
        let gdt_buf = get(rw, gdt_off, gdt_bytes)?;
        let mut groups = Vec::with_capacity(group_count as usize);
        let mut groups_raw = Vec::with_capacity(group_count as usize);
        for g in 0..group_count {
            let start = g as usize * desc_size;
            let slice = &gdt_buf[start..start + desc_size];
            let gd = GroupDescriptor::read_from(slice, desc_size).map_err(fail)?;
            groups.push(gd);
            groups_raw.push(slice.to_vec());
        }

        Ok(Self {
            rw,
            vol_bytes,
            sb_raw,
            sb,
            block_size,
            desc_size,
            group_count,
            has_csum,
            has_gdt_csum,
            has_extents,
            has_64bit,
            has_filetype,
            base_seed,
            groups,
            groups_raw,
            bbm_cache: HashMap::new(),
            ibm_cache: HashMap::new(),
            dirty_bbm: HashSet::new(),
            dirty_ibm: HashSet::new(),
            dirty_gdt: HashSet::new(),
            dirty_sb: false,
        })
    }

    pub(crate) fn read_block(&mut self, blk: u64) -> Result<Vec<u8>> {
        let off = blk
            .checked_mul(self.block_size)
            .ok_or_else(|| bad("ext 块号乘法溢出"))?;
        ensure(
            blk < self.sb.blocks_count && off + self.block_size <= self.vol_bytes,
            format!("ext 块号 {blk} 超出卷范围"),
        )?;
        get(self.rw, off, self.block_size as usize)
    }

    pub(crate) fn write_block(&mut self, blk: u64, data: &[u8]) -> Result<()> {
        ensure(data.len() == self.block_size as usize, "块写入长度与块大小不符")?;
        let off = blk
            .checked_mul(self.block_size)
            .ok_or_else(|| bad("ext 块号乘法溢出"))?;
        ensure(
            blk < self.sb.blocks_count && off + self.block_size <= self.vol_bytes,
            format!("ext 块号 {blk} 超出卷范围"),
        )?;
        put(self.rw, off, data)
    }

    pub(crate) fn inode_seed(&self, ino: u32, generation: u32) -> u32 {
        if !self.has_csum {
            return 0;
        }
        let c = crc32c(self.base_seed, &ino.to_le_bytes());
        crc32c(c, &generation.to_le_bytes())
    }

    pub(crate) fn group_desc_checksum(&self, group: u32, desc_raw: &[u8]) -> u16 {
        if self.has_csum {
            let mut tmp = desc_raw.to_vec();
            let off = GroupDescriptor::CHECKSUM_OFFSET;
            tmp[off] = 0;
            tmp[off + 1] = 0;
            let c = crc32c(self.base_seed, &group.to_le_bytes());
            (crc32c(c, &tmp) & 0xFFFF) as u16
        } else if self.has_gdt_csum {
            group_desc_crc16(&self.sb.uuid, group, desc_raw)
        } else {
            0
        }
    }

    pub(crate) fn inode_location(&self, ino: u32) -> Result<(u32, u32, u64)> {
        ensure(
            ino >= 1 && ino <= self.sb.inodes_count,
            format!("无效的 inode 编号 {ino}"),
        )?;
        let idx = ino - 1;
        let group = idx / self.sb.inodes_per_group;
        let local = idx % self.sb.inodes_per_group;
        let gd = self
            .groups
            .get(group as usize)
            .ok_or_else(|| bad("inode 对应块组越界"))?;
        let off = gd
            .inode_table
            .checked_mul(self.block_size)
            .and_then(|base| base.checked_add(u64::from(local) * u64::from(self.sb.inode_size)))
            .ok_or_else(|| bad("inode 偏移计算溢出"))?;
        ensure(
            off + u64::from(self.sb.inode_size) <= self.vol_bytes,
            "inode 位置超出卷范围",
        )?;
        Ok((group, local, off))
    }

    pub(crate) fn read_inode(&mut self, ino: u32) -> Result<Inode> {
        let (_, _, off) = self.inode_location(ino)?;
        let raw = get(self.rw, off, usize::from(self.sb.inode_size))?;
        Inode::read_from(&raw, self.sb.inode_size).map_err(fail)
    }

    pub(crate) fn write_inode(&mut self, ino: u32, inode: &Inode) -> Result<()> {
        let (_, _, off) = self.inode_location(ino)?;
        let isize = self.sb.inode_size;
        let mut raw = vec![0u8; usize::from(isize)];
        inode.write_to(&mut raw, isize).map_err(fail)?;
        if self.has_csum {
            // 先清零校验字段再算 CRC32C
            raw[Inode::CHECKSUM_LO_OFFSET] = 0;
            raw[Inode::CHECKSUM_LO_OFFSET + 1] = 0;
            let has_hi = Inode::has_checksum_hi(isize, inode.extra_isize);
            if has_hi {
                raw[Inode::CHECKSUM_HI_OFFSET] = 0;
                raw[Inode::CHECKSUM_HI_OFFSET + 1] = 0;
            }
            let csum = crc32c(self.inode_seed(ino, inode.generation), &raw);
            w16(&mut raw, Inode::CHECKSUM_LO_OFFSET, (csum & 0xFFFF) as u16);
            if has_hi {
                w16(&mut raw, Inode::CHECKSUM_HI_OFFSET, (csum >> 16) as u16);
            }
        }
        put(self.rw, off, &raw)
    }

    /// 物化并加载块组 `group` 的块位图（若带 `BG_BLOCK_UNINIT` 则按标准规则物化并清除标志）。
    pub(crate) fn load_block_bitmap(&mut self, group: u32, materialize_uninit: bool) -> Result<Vec<u8>> {
        if let Some(bm) = self.bbm_cache.get(&group) {
            if !materialize_uninit || (self.groups[group as usize].flags & BG_BLOCK_UNINIT == 0) {
                return Ok(bm.clone());
            }
        }
        let gd = self.groups[group as usize];
        let bs = self.block_size as usize;
        let mut bm = if gd.flags & BG_BLOCK_UNINIT != 0 {
            self.synthesize_uninit_block_bitmap(group)
        } else {
            self.read_block(gd.block_bitmap)?
        };
        if bm.len() != bs {
            bm.resize(bs, 0xFF);
        }
        if materialize_uninit && gd.flags & BG_BLOCK_UNINIT != 0 {
            self.groups[group as usize].flags &= !BG_BLOCK_UNINIT;
            self.dirty_bbm.insert(group);
            self.dirty_gdt.insert(group);
        }
        self.bbm_cache.insert(group, bm.clone());
        Ok(bm)
    }

    /// 针对 `BG_BLOCK_UNINIT` 块组按 Linux `ext4_init_block_bitmap` 规范合成完整块位图。
    fn synthesize_uninit_block_bitmap(&self, group: u32) -> Vec<u8> {
        let bs = self.block_size as usize;
        let mut bm = vec![0u8; bs];
        let group_start =
            u64::from(self.sb.first_data_block) + u64::from(group) * u64::from(self.sb.blocks_per_group);
        let group_len = u64::from(group_block_count(&self.sb, group));
        let group_end = group_start + group_len;
        let mark = |bm: &mut [u8], blk: u64| {
            if blk >= group_start && blk < group_end {
                let rel = (blk - group_start) as usize;
                bm[rel / 8] |= 1u8 << (rel % 8);
            }
        };

        // 1. 备份超级块 + GDT + 预留 GDT
        if group_has_super(&self.sb, group) {
            let gdt_blks = (u64::from(self.group_count) * self.desc_size as u64).div_ceil(self.block_size);
            let total = 1 + gdt_blks + u64::from(self.sb.reserved_gdt_blocks);
            for b in group_start..group_start + total {
                mark(&mut bm, b);
            }
        }
        // 2. 任意块组（含 flex_bg 打包到本组的其他块组）的位图与 inode 表
        let it_blks = itable_blocks(&self.sb, self.block_size);
        for other in &self.groups {
            mark(&mut bm, other.block_bitmap);
            mark(&mut bm, other.inode_bitmap);
            for b in other.inode_table..other.inode_table + it_blks {
                mark(&mut bm, b);
            }
        }
        // 3. 组尾超出 group_len 的位全置 1（直到 blocks_per_group 与块尾）
        for rel in (group_len as usize)..(bs * 8) {
            bm[rel / 8] |= 1u8 << (rel % 8);
        }
        bm
    }

    /// 加载块组 `group` 的 inode 位图（若带 `BG_INODE_UNINIT` 且需要写入，则初始化位图并按需清零 inode 表）。
    pub(crate) fn load_inode_bitmap(&mut self, group: u32, materialize_uninit: bool) -> Result<Vec<u8>> {
        if let Some(bm) = self.ibm_cache.get(&group) {
            if !materialize_uninit || (self.groups[group as usize].flags & BG_INODE_UNINIT == 0) {
                return Ok(bm.clone());
            }
        }
        let gd = self.groups[group as usize];
        let bs = self.block_size as usize;
        let ipg = self.sb.inodes_per_group as usize;
        let bm = if gd.flags & BG_INODE_UNINIT != 0 {
            let mut v = vec![0u8; bs];
            // 超出 inodes_per_group 的剩余位填 1（标准 ext4 位图填充规则）
            for bit in ipg..(bs * 8) {
                v[bit / 8] |= 1u8 << (bit % 8);
            }
            v
        } else {
            self.read_block(gd.inode_bitmap)?
        };
        if materialize_uninit && gd.flags & BG_INODE_UNINIT != 0 {
            // 若 inode 表尚未清零，立即整表清零并标记 BG_INODE_ZEROED
            if gd.flags & BG_INODE_ZEROED == 0 {
                let it_blks = itable_blocks(&self.sb, self.block_size);
                let zero_blk = vec![0u8; bs];
                for b in gd.inode_table..gd.inode_table + it_blks {
                    self.write_block(b, &zero_blk)?;
                }
                self.groups[group as usize].flags |= BG_INODE_ZEROED;
            }
            self.groups[group as usize].flags &= !BG_INODE_UNINIT;
            self.dirty_ibm.insert(group);
            self.dirty_gdt.insert(group);
        }
        self.ibm_cache.insert(group, bm.clone());
        Ok(bm)
    }

    /// 在指定优先块组（或全卷）分配最多 `count` 个尽量连续的空闲物理块。
    pub(crate) fn alloc_blocks(&mut self, count: usize, prefer_group: u32) -> Result<Vec<u64>> {
        self.alloc_blocks_below(count, self.sb.blocks_count, prefer_group)
    }

    /// 仅在物理块号 `< limit_block` 的范围内分配 `count` 个空闲物理块（供收缩搬移专用）。
    pub(crate) fn alloc_blocks_below(
        &mut self,
        count: usize,
        limit_block: u64,
        prefer_group: u32,
    ) -> Result<Vec<u64>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        ensure(
            self.sb.free_blocks_count >= count as u64,
            "ext 分区空闲空间不足",
        )?;
        let mut out = Vec::with_capacity(count);
        let total_groups = self.group_count;
        for step in 0..total_groups {
            if out.len() == count {
                break;
            }
            let g = (prefer_group + step) % total_groups;
            let g_start = u64::from(self.sb.first_data_block)
                + u64::from(g) * u64::from(self.sb.blocks_per_group);
            if g_start >= limit_block || self.groups[g as usize].free_blocks_count == 0 {
                continue;
            }
            let max_rel = (limit_block - g_start).min(u64::from(group_block_count(&self.sb, g))) as usize;
            if max_rel == 0 {
                continue;
            }
            let mut bm = self.load_block_bitmap(g, true)?;
            let mut allocated_here = 0u32;
            for rel in 0..max_rel {
                if out.len() == count {
                    break;
                }
                let byte = bm[rel / 8];
                let mask = 1u8 << (rel % 8);
                if byte & mask == 0 {
                    bm[rel / 8] |= mask;
                    out.push(g_start + rel as u64);
                    allocated_here += 1;
                }
            }
            if allocated_here > 0 {
                self.bbm_cache.insert(g, bm);
                self.dirty_bbm.insert(g);
                self.groups[g as usize].free_blocks_count = self.groups[g as usize]
                    .free_blocks_count
                    .checked_sub(allocated_here)
                    .ok_or_else(|| bad("块组空闲块计数下溢"))?;
                self.sb.free_blocks_count = self
                    .sb
                    .free_blocks_count
                    .checked_sub(u64::from(allocated_here))
                    .ok_or_else(|| bad("超级块空闲块计数下溢"))?;
                self.dirty_gdt.insert(g);
                self.dirty_sb = true;
            }
        }
        ensure(out.len() == count, "ext 分区低区可用块不足")?;
        Ok(out)
    }

    pub(crate) fn set_block_bitmap_cache(&mut self, group: u32, bm: Vec<u8>) {
        self.bbm_cache.insert(group, bm);
        self.dirty_bbm.insert(group);
        self.dirty_gdt.insert(group);
    }

    pub(crate) fn mark_group_dirty(&mut self, group: u32) {
        self.dirty_gdt.insert(group);
    }

    pub(crate) fn mark_sb_dirty(&mut self) {
        self.dirty_sb = true;
    }

    /// 同步所有 `g >= 1` 且应存放备份超级块与备份 GDT 的块组（用于扩/缩容后保持全卷备份一致）。
    pub(crate) fn sync_backup_superblocks_and_gdt(&mut self) -> Result<()> {
        let gdt_bytes_len = self.group_count as usize * self.desc_size;
        let gdt_blks = (gdt_bytes_len as u64).div_ceil(self.block_size);
        let mut gdt_padded = vec![0u8; (gdt_blks * self.block_size) as usize];
        for g in 0..self.group_count as usize {
            let off = g * self.desc_size;
            gdt_padded[off..off + self.desc_size].copy_from_slice(&self.groups_raw[g]);
        }
        // 同时将整段主 GDT（含末尾补零）回写，避免收缩后残留旧块组描述符字节
        let main_gdt_off = gdt_start_block(self.block_size) * self.block_size;
        put(self.rw, main_gdt_off, &gdt_padded)?;

        for g in 1..self.group_count {
            if !group_has_super(&self.sb, g) {
                continue;
            }
            let bak_sb_blk = u64::from(self.sb.first_data_block)
                + u64::from(g) * u64::from(self.sb.blocks_per_group);
            let mut bak_sb = self.sb_raw;
            w16(&mut bak_sb, 0x5A, g as u16); // s_block_group_nr
            if self.has_csum {
                let csum = superblock_checksum(&bak_sb);
                w32(&mut bak_sb, 1020, csum);
            }
            let mut sb_blk_buf = vec![0u8; self.block_size as usize];
            sb_blk_buf[..1024].copy_from_slice(&bak_sb);
            self.write_block(bak_sb_blk, &sb_blk_buf)?;

            let gdt_off = (bak_sb_blk + 1) * self.block_size;
            put(self.rw, gdt_off, &gdt_padded)?;
        }
        self.rw.flush()
    }

    /// 释放单个物理块，更新块位图、块组描述符与超级块空闲计数。
    pub(crate) fn free_block(&mut self, blk: u64) -> Result<()> {
        ensure(
            blk >= u64::from(self.sb.first_data_block) && blk < self.sb.blocks_count,
            format!("待释放块号 {blk} 越界"),
        )?;
        let adj = blk - u64::from(self.sb.first_data_block);
        let g = (adj / u64::from(self.sb.blocks_per_group)) as u32;
        let rel = (adj % u64::from(self.sb.blocks_per_group)) as usize;
        let mut bm = self.load_block_bitmap(g, true)?;
        let mask = 1u8 << (rel % 8);
        if bm[rel / 8] & mask != 0 {
            bm[rel / 8] &= !mask;
            self.bbm_cache.insert(g, bm);
            self.dirty_bbm.insert(g);
            self.groups[g as usize].free_blocks_count += 1;
            self.sb.free_blocks_count += 1;
            self.dirty_gdt.insert(g);
            self.dirty_sb = true;
        }
        Ok(())
    }

    /// 分配 1 个新 inode，优先落在 `prefer_group`，同步维护 `itable_unused` 与位图。
    pub(crate) fn alloc_inode(&mut self, prefer_group: u32, is_dir: bool) -> Result<u32> {
        ensure(self.sb.free_inodes_count > 0, "ext 分区空闲 inode 已耗尽")?;
        let ipg = self.sb.inodes_per_group;
        let first_ino = self.sb.first_ino.max(11);
        for step in 0..self.group_count {
            let g = (prefer_group + step) % self.group_count;
            if self.groups[g as usize].free_inodes_count == 0 {
                continue;
            }
            let mut bm = self.load_inode_bitmap(g, true)?;
            let start_local = if g == 0 { first_ino - 1 } else { 0 };
            for local in start_local..ipg {
                let idx = local as usize;
                let mask = 1u8 << (idx % 8);
                if bm[idx / 8] & mask == 0 {
                    bm[idx / 8] |= mask;
                    self.ibm_cache.insert(g, bm);
                    self.dirty_ibm.insert(g);
                    let gd = &mut self.groups[g as usize];
                    gd.free_inodes_count = gd
                        .free_inodes_count
                        .checked_sub(1)
                        .ok_or_else(|| bad("块组空闲 inode 计数下溢"))?;
                    if is_dir {
                        gd.used_dirs_count += 1;
                    }
                    // 关键：保证 itable_unused 不覆盖已使用的 inode（1-based local+1）
                    let max_unused = ipg - (local + 1);
                    if gd.itable_unused > max_unused {
                        gd.itable_unused = max_unused;
                    }
                    self.sb.free_inodes_count -= 1;
                    self.dirty_gdt.insert(g);
                    self.dirty_sb = true;
                    return Ok(g * ipg + local + 1);
                }
            }
        }
        Err(bad("ext 分区未能找到空闲 inode"))
    }

    /// 释放 1 个 inode，更新 inode 位图与空闲计数。
    pub(crate) fn free_inode(&mut self, ino: u32, is_dir: bool) -> Result<()> {
        let (g, local, _) = self.inode_location(ino)?;
        let mut bm = self.load_inode_bitmap(g, true)?;
        let idx = local as usize;
        let mask = 1u8 << (idx % 8);
        if bm[idx / 8] & mask != 0 {
            bm[idx / 8] &= !mask;
            self.ibm_cache.insert(g, bm);
            self.dirty_ibm.insert(g);
            let gd = &mut self.groups[g as usize];
            gd.free_inodes_count += 1;
            if is_dir && gd.used_dirs_count > 0 {
                gd.used_dirs_count -= 1;
            }
            self.sb.free_inodes_count += 1;
            self.dirty_gdt.insert(g);
            self.dirty_sb = true;
        }
        Ok(())
    }

    /// 将所有脏块位图、inode 位图、块组描述符与超级块就地刷盘并重算全部校验和。
    pub(crate) fn commit(&mut self) -> Result<()> {
        let bbm_cov = (self.sb.blocks_per_group / 8) as usize;
        let ibm_cov = self.sb.inodes_per_group.div_ceil(8) as usize;

        // 1. 刷回脏块位图并更新 GDT 中的 block_bitmap_csum
        let dirty_bbms: Vec<u32> = self.dirty_bbm.drain().collect();
        for g in dirty_bbms {
            if let Some(bm) = self.bbm_cache.get(&g).cloned() {
                let blk = self.groups[g as usize].block_bitmap;
                self.write_block(blk, &bm)?;
                if self.has_csum {
                    let csum = crc32c(self.base_seed, &bm[..bbm_cov]);
                    self.groups[g as usize].block_bitmap_csum = if self.desc_size >= 64 {
                        csum
                    } else {
                        csum & 0xFFFF
                    };
                }
                self.dirty_gdt.insert(g);
            }
        }

        // 2. 刷回脏 inode 位图并更新 GDT 中的 inode_bitmap_csum
        let dirty_ibms: Vec<u32> = self.dirty_ibm.drain().collect();
        for g in dirty_ibms {
            if let Some(bm) = self.ibm_cache.get(&g).cloned() {
                let blk = self.groups[g as usize].inode_bitmap;
                self.write_block(blk, &bm)?;
                if self.has_csum {
                    let csum = crc32c(self.base_seed, &bm[..ibm_cov]);
                    self.groups[g as usize].inode_bitmap_csum = if self.desc_size >= 64 {
                        csum
                    } else {
                        csum & 0xFFFF
                    };
                }
                self.dirty_gdt.insert(g);
            }
        }

        // 3. 刷回脏块组描述符（就地修补原字节并重算 bg_checksum）
        let gdt_off = gdt_start_block(self.block_size) * self.block_size;
        let dirty_gdts: Vec<u32> = self.dirty_gdt.drain().collect();
        for g in dirty_gdts {
            let mut raw = self.groups_raw[g as usize].clone();
            patch_group_desc_raw(&mut raw, &self.groups[g as usize], self.desc_size);
            let csum = self.group_desc_checksum(g, &raw);
            self.groups[g as usize].checksum = csum;
            w16(&mut raw, GroupDescriptor::CHECKSUM_OFFSET, csum);
            self.groups_raw[g as usize] = raw.clone();
            put(self.rw, gdt_off + u64::from(g) * self.desc_size as u64, &raw)?;
        }

        // 4. 刷回主超级块（就地修补变动字段并重算 s_checksum）
        if self.dirty_sb {
            let now_secs = now_ts().secs.max(0) as u64;
            patch_superblock_counts(&mut self.sb_raw, &self.sb, self.has_64bit, now_secs);
            if self.has_csum {
                let csum = superblock_checksum(&self.sb_raw);
                w32(&mut self.sb_raw, 1020, csum);
            }
            put(self.rw, 1024, &self.sb_raw)?;
            self.dirty_sb = false;
        }
        self.rw.flush()
    }

    // ---- 块映射解析与写入（支持 extent 树与经典直接/多级间接块）----

    /// 读取 inode 的全部数据块列表（按逻辑顺序，允许空洞为 `None`）以及所有元数据索引块列表。
    pub(crate) fn read_inode_map(
        &mut self,
        inode: &Inode,
    ) -> Result<(Vec<Option<u64>>, Vec<u64>)> {
        let mut data = Vec::new();
        let mut meta = Vec::new();
        if inode.flags.contains(InodeFlags::EXTENTS) {
            let root = parse_node(&inode.block).map_err(fail)?;
            self.walk_extent_node(&root, &mut data, &mut meta)?;
            return Ok((data, meta));
        }

        // 经典块图：12 个直接块 + 1/2/3 级间接块
        let mut words = [0u32; 15];
        for i in 0..15 {
            words[i] = u32le(&inode.block, i * 4);
        }
        let needed_blocks = inode.size.div_ceil(self.block_size) as usize;
        for &w in &words[0..12] {
            if data.len() >= needed_blocks && w == 0 {
                continue;
            }
            data.push((w != 0).then_some(u64::from(w)));
        }
        if words[12] != 0 {
            self.walk_indirect(u64::from(words[12]), 1, &mut data, &mut meta)?;
        }
        if words[13] != 0 {
            self.walk_indirect(u64::from(words[13]), 2, &mut data, &mut meta)?;
        }
        if words[14] != 0 {
            self.walk_indirect(u64::from(words[14]), 3, &mut data, &mut meta)?;
        }
        while data.last() == Some(&None) {
            data.pop();
        }
        Ok((data, meta))
    }

    fn walk_extent_node(
        &mut self,
        node: &ExtentNode,
        data: &mut Vec<Option<u64>>,
        meta: &mut Vec<u64>,
    ) -> Result<()> {
        match node {
            ExtentNode::Leaves(leaves) => {
                for leaf in leaves {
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
                    let raw = self.read_block(idx.leaf)?;
                    let child = parse_node(&raw).map_err(fail)?;
                    self.walk_extent_node(&child, data, meta)?;
                }
            }
        }
        Ok(())
    }

    fn walk_indirect(
        &mut self,
        blk: u64,
        level: u8,
        data: &mut Vec<Option<u64>>,
        meta: &mut Vec<u64>,
    ) -> Result<()> {
        meta.push(blk);
        let raw = self.read_block(blk)?;
        let ptrs = self.block_size as usize / 4;
        for i in 0..ptrs {
            let p = u32le(&raw, i * 4);
            if level == 1 {
                data.push((p != 0).then_some(u64::from(p)));
            } else if p != 0 {
                self.walk_indirect(u64::from(p), level - 1, data, meta)?;
            } else {
                // 空洞按子级容量推进，但仅在有后续数据时有意义，这里做安全保护
                let sub = ptrs.pow(u32::from(level - 1));
                if data.len().saturating_add(sub) <= 16_777_216 {
                    data.resize(data.len() + sub, None);
                }
            }
        }
        Ok(())
    }

    /// 将按逻辑顺序排列的致密物理块列表写入 inode（自动选择 extent 树或经典直接/间接块），
    /// 返回占用的总文件系统块数（数据块 + 元数据索引块）。
    pub(crate) fn write_inode_dense_blocks(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        blocks: &[u64],
        prefer_group: u32,
    ) -> Result<u64> {
        self.write_inode_dense_blocks_below(ino, inode, blocks, prefer_group, self.sb.blocks_count)
    }

    pub(crate) fn write_inode_dense_blocks_below(
        &mut self,
        ino: u32,
        inode: &mut Inode,
        blocks: &[u64],
        prefer_group: u32,
        limit_block: u64,
    ) -> Result<u64> {
        let bs = self.block_size as usize;
        let sectors_per_block = self.block_size / 512;

        if self.has_extents {
            // 将连续物理块压缩为 ExtentLeaf 列表
            let mut leaves: Vec<ExtentLeaf> = Vec::new();
            for (logical, &phys) in blocks.iter().enumerate() {
                let l = u32::try_from(logical).map_err(|_| bad("文件逻辑块号超出 32 位范围"))?;
                if let Some(last) = leaves.last_mut()
                    && u64::from(last.block) + u64::from(last.len) == u64::from(l)
                    && last.start + u64::from(last.len) == phys
                    && u32::from(last.len) < MAX_EXTENT_LEN
                {
                    last.len += 1;
                } else {
                    leaves.push(ExtentLeaf {
                        block: l,
                        len: 1,
                        start: phys,
                        initialized: true,
                    });
                }
            }

            let ext_cap = node_capacity(bs);
            let shape = plan_tree(leaves.len(), 4, ext_cap).map_err(fail)?;
            let node_blks = if shape.node_blocks > 0 {
                self.alloc_blocks_below(shape.node_blocks, limit_block, prefer_group)?
            } else {
                Vec::new()
            };
            let tree = build_tree(&leaves, 4, ext_cap, &node_blks).map_err(fail)?;
            inode.block.fill(0);
            if leaves.is_empty() {
                let hdr = ExtentHeader {
                    entries: 0,
                    max: 4,
                    depth: 0,
                    generation: 0,
                };
                inode.block[0..12].copy_from_slice(&hdr.to_bytes());
            } else {
                write_node(&tree.root, 4, &mut inode.block).map_err(fail)?;
            }

            let t_off = tail_offset(bs);
            let seed = self.inode_seed(ino, inode.generation);
            for ext_node in &tree.nodes {
                let mut buf = vec![0u8; bs];
                write_node(&ext_node.node, ext_cap, &mut buf).map_err(fail)?;
                if self.has_csum {
                    let csum = crc32c(seed, &buf[..t_off]);
                    w32(&mut buf, t_off, csum);
                }
                self.write_block(ext_node.block, &buf)?;
            }

            inode.flags |= InodeFlags::EXTENTS;
            let total_blks = blocks.len() as u64 + node_blks.len() as u64;
            inode.blocks = total_blks * sectors_per_block;
            return Ok(total_blks);
        }

        // 经典直接/一级/二级间接块（ext2/ext3）
        let ptrs = bs / 4;
        let max_supported = 12 + ptrs + ptrs * ptrs;
        ensure(
            blocks.len() <= max_supported,
            "经典 ext2/ext3 单文件块数超出二级间接块容量",
        )?;
        for &b in blocks {
            ensure(b <= u64::from(u32::MAX), "经典 ext2/ext3 块号超出 32 位上限")?;
        }
        inode.block.fill(0);
        let mut meta_count = 0u64;

        // 12 个直接块
        for (i, &b) in blocks.iter().take(12).enumerate() {
            w32(&mut inode.block, i * 4, b as u32);
        }
        // 一级间接块
        if blocks.len() > 12 {
            let slice = &blocks[12..blocks.len().min(12 + ptrs)];
            let ind = self.alloc_blocks_below(1, limit_block, prefer_group)?[0];
            ensure(ind <= u64::from(u32::MAX), "间接块号超出 32 位上限")?;
            let mut buf = vec![0u8; bs];
            for (i, &b) in slice.iter().enumerate() {
                w32(&mut buf, i * 4, b as u32);
            }
            self.write_block(ind, &buf)?;
            w32(&mut inode.block, 12 * 4, ind as u32);
            meta_count += 1;
        }
        // 二级间接块
        if blocks.len() > 12 + ptrs {
            let rest = &blocks[12 + ptrs..];
            let l1_needed = rest.len().div_ceil(ptrs);
            let ind_blks = self.alloc_blocks_below(1 + l1_needed, limit_block, prefer_group)?;
            let dind = ind_blks[0];
            ensure(dind <= u64::from(u32::MAX), "二级间接块号超出 32 位上限")?;
            let mut dind_buf = vec![0u8; bs];
            for (chunk_idx, chunk) in rest.chunks(ptrs).enumerate() {
                let l1_blk = ind_blks[1 + chunk_idx];
                ensure(l1_blk <= u64::from(u32::MAX), "二级间接子块号超出 32 位上限")?;
                w32(&mut dind_buf, chunk_idx * 4, l1_blk as u32);
                let mut l1_buf = vec![0u8; bs];
                for (j, &b) in chunk.iter().enumerate() {
                    w32(&mut l1_buf, j * 4, b as u32);
                }
                self.write_block(l1_blk, &l1_buf)?;
            }
            self.write_block(dind, &dind_buf)?;
            w32(&mut inode.block, 13 * 4, dind as u32);
            meta_count += 1 + l1_needed as u64;
        }

        let total_blks = blocks.len() as u64 + meta_count;
        inode.blocks = total_blks * sectors_per_block;
        Ok(total_blks)
    }

    // ---- 目录查询与线性目录项维护 ----

    fn dir_usable_len(&self) -> usize {
        if self.has_csum {
            self.block_size as usize - DIR_TAIL_LEN
        } else {
            self.block_size as usize
        }
    }

    fn check_inode_supported_for_read(inode: &Inode, desc: &str) -> Result<()> {
        ensure(
            !inode.flags.contains(InodeFlags::INLINE_DATA),
            format!("{desc} 使用 inline_data 特性，暂不支持离线操作"),
        )?;
        ensure(
            !inode.flags.contains(InodeFlags::ENCRYPT),
            format!("{desc} 已加密（EXT4_ENCRYPT_FL），禁止离线修改"),
        )?;
        ensure(
            !inode.flags.contains(InodeFlags::CASEFOLD),
            format!("{desc} 启用了大小写折叠特性，暂不支持离线操作"),
        )?;
        Ok(())
    }

    fn check_dir_writable(inode: &Inode, desc: &str) -> Result<()> {
        Self::check_inode_supported_for_read(inode, desc)?;
        ensure(
            inode.mode & 0o170000 == 0o040000,
            format!("{desc} 不是目录"),
        )?;
        ensure(
            !inode.flags.contains(InodeFlags::INDEX),
            format!("{desc} 启用了 htree 哈希索引，暂不支持离线增删改名以避免破坏索引树"),
        )?;
        Ok(())
    }

    fn stamp_dir_block(&self, dir_ino: u32, dir_gen: u32, blk: &mut [u8]) -> Result<()> {
        if self.has_csum {
            let usable = self.dir_usable_len();
            let csum = crc32c(self.inode_seed(dir_ino, dir_gen), &blk[..usable]);
            write_dir_tail(&mut blk[usable..], csum).map_err(fail)?;
        }
        Ok(())
    }

    /// 遍历目录全部有效目录项（返回 `(name_bytes, inode, file_type)`）。
    pub(crate) fn list_dir(&mut self, dir_ino: u32) -> Result<Vec<(Vec<u8>, u32, FileType)>> {
        let inode = self.read_inode(dir_ino)?;
        Self::check_inode_supported_for_read(&inode, "目录")?;
        ensure(inode.mode & 0o170000 == 0o040000, "目标路径不是目录")?;
        let (blks, _) = self.read_inode_map(&inode)?;
        let usable = self.dir_usable_len();
        let bs = self.block_size as usize;
        let mut out = Vec::new();
        for blk_opt in blks {
            let Some(blk_no) = blk_opt else { continue };
            let raw = self.read_block(blk_no)?;
            let mut pos = 0usize;
            while pos + 8 <= usable {
                let (entry, rec_len) = DirEntry::read_from(&raw[pos..usable], bs).map_err(fail)?;
                if rec_len == 0 {
                    break;
                }
                if entry.inode != 0 {
                    out.push((entry.name, entry.inode, entry.file_type));
                }
                pos += rec_len;
            }
        }
        Ok(out)
    }

    fn lookup_in_dir(&mut self, dir_ino: u32, name: &[u8]) -> Result<Option<(u32, FileType)>> {
        for (n, ino, ft) in self.list_dir(dir_ino)? {
            if n == name {
                return Ok(Some((ino, ft)));
            }
        }
        Ok(None)
    }

    /// 解析相对路径 `/a/b/c` -> `(parent_dir_ino, leaf_name_bytes)`，要求所有父目录存在。
    fn resolve_parent(&mut self, norm_path: &str) -> Result<(u32, Vec<u8>)> {
        let trimmed = norm_path.trim_start_matches('/');
        ensure(!trimmed.is_empty(), "路径不能为空")?;
        let parts: Vec<&str> = trimmed.split('/').collect();
        let mut cur = ROOT_INO;
        for seg in &parts[..parts.len() - 1] {
            let (child, _) = self
                .lookup_in_dir(cur, seg.as_bytes())?
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, format!("父目录不存在：{seg}")))?;
            let child_inode = self.read_inode(child)?;
            ensure(
                child_inode.mode & 0o170000 == 0o040000,
                format!("路径段 {seg} 不是目录"),
            )?;
            cur = child;
        }
        let leaf = parts[parts.len() - 1].as_bytes().to_vec();
        ensure(
            !leaf.is_empty() && leaf.len() <= 255 && !leaf.contains(&0),
            "ext 文件名长度须在 1..=255 UTF-8 字节之间",
        )?;
        Ok((cur, leaf))
    }

    /// 向目录 `dir_ino` 插入新目录项；优先复用现有块中 slack 空间，不足时自动扩展目录块。
    fn dir_insert(
        &mut self,
        dir_ino: u32,
        name: &[u8],
        child_ino: u32,
        file_type: FileType,
    ) -> Result<()> {
        let mut dir_inode = self.read_inode(dir_ino)?;
        Self::check_dir_writable(&dir_inode, "目标父目录")?;
        ensure(
            self.lookup_in_dir(dir_ino, name)?.is_none(),
            "目标文件或目录已存在",
        )?;

        let need = usize::from(min_rec_len(name.len()));
        let usable = self.dir_usable_len();
        let bs = self.block_size as usize;
        let stored_ft = if self.has_filetype {
            file_type
        } else {
            FileType::Unknown
        };
        let new_entry = DirEntry {
            inode: child_ino,
            file_type: stored_ft,
            name: name.to_vec(),
        };

        let (blks_opt, old_meta) = self.read_inode_map(&dir_inode)?;
        for blk_opt in &blks_opt {
            let Some(blk_no) = *blk_opt else { continue };
            let mut raw = self.read_block(blk_no)?;
            let mut pos = 0usize;
            while pos + 8 <= usable {
                let (cur, rec_len) = DirEntry::read_from(&raw[pos..usable], bs).map_err(fail)?;
                if rec_len == 0 {
                    break;
                }
                if cur.inode == 0 && rec_len >= need {
                    // 复用已删除的空槽位
                    raw[pos..pos + rec_len].fill(0);
                    new_entry
                        .write_to(&mut raw[pos..pos + rec_len], rec_len, bs)
                        .map_err(fail)?;
                    self.stamp_dir_block(dir_ino, dir_inode.generation, &mut raw)?;
                    self.write_block(blk_no, &raw)?;
                    let ts = now_ts();
                    dir_inode.mtime = ts;
                    dir_inode.ctime = ts;
                    self.write_inode(dir_ino, &dir_inode)?;
                    return Ok(());
                }
                let actual = usize::from(min_rec_len(cur.name.len()));
                if cur.inode != 0 && rec_len >= actual + need {
                    let rem = rec_len - actual;
                    // 缩短前项并把新项放入后半段
                    cur.write_to(&mut raw[pos..pos + actual], actual, bs)
                        .map_err(fail)?;
                    raw[pos + actual..pos + rec_len].fill(0);
                    new_entry
                        .write_to(&mut raw[pos + actual..pos + rec_len], rem, bs)
                        .map_err(fail)?;
                    self.stamp_dir_block(dir_ino, dir_inode.generation, &mut raw)?;
                    self.write_block(blk_no, &raw)?;
                    let ts = now_ts();
                    dir_inode.mtime = ts;
                    dir_inode.ctime = ts;
                    self.write_inode(dir_ino, &dir_inode)?;
                    return Ok(());
                }
                pos += rec_len;
            }
        }

        // 所有现有目录块均已满：分配 1 个新目录块并追加到目录映射
        let (dir_group, _, _) = self.inode_location(dir_ino)?;
        let new_blk = self.alloc_blocks(1, dir_group)?[0];
        let mut new_raw = vec![0u8; bs];
        new_entry
            .write_to(&mut new_raw[..usable], usable, bs)
            .map_err(fail)?;
        self.stamp_dir_block(dir_ino, dir_inode.generation, &mut new_raw)?;
        self.write_block(new_blk, &new_raw)?;

        // 重建目录块映射（释放旧元索引块后按完整列表重写）
        let mut dense: Vec<u64> = Vec::with_capacity(blks_opt.len() + 1);
        for b in blks_opt {
            dense.push(b.ok_or_else(|| bad("目录包含稀疏空洞块，禁止离线扩展"))?);
        }
        dense.push(new_blk);
        for m in old_meta {
            self.free_block(m)?;
        }
        self.write_inode_dense_blocks(dir_ino, &mut dir_inode, &dense, dir_group)?;
        dir_inode.size = dense.len() as u64 * self.block_size;
        let ts = now_ts();
        dir_inode.mtime = ts;
        dir_inode.ctime = ts;
        self.write_inode(dir_ino, &dir_inode)?;
        Ok(())
    }

    /// 从目录 `dir_ino` 移除目录项 `name`，返回被移除的 `(child_ino, file_type)`。
    fn dir_remove(&mut self, dir_ino: u32, name: &[u8]) -> Result<(u32, FileType)> {
        let mut dir_inode = self.read_inode(dir_ino)?;
        Self::check_dir_writable(&dir_inode, "源父目录")?;
        let usable = self.dir_usable_len();
        let bs = self.block_size as usize;
        let (blks_opt, _) = self.read_inode_map(&dir_inode)?;

        for blk_opt in blks_opt {
            let Some(blk_no) = blk_opt else { continue };
            let mut raw = self.read_block(blk_no)?;
            let mut pos = 0usize;
            let mut prev_pos: Option<(usize, usize)> = None;
            while pos + 8 <= usable {
                let (cur, rec_len) = DirEntry::read_from(&raw[pos..usable], bs).map_err(fail)?;
                if rec_len == 0 {
                    break;
                }
                if cur.inode != 0 && cur.name == name {
                    if let Some((p_off, p_len)) = prev_pos {
                        // 将当前项并入前驱项的 rec_len
                        let merged = p_len + rec_len;
                        w16(
                            &mut raw,
                            p_off + 4,
                            ferrosys::ext::ondisk::rec_len_to_disk(merged, bs),
                        );
                        raw[pos..pos + rec_len].fill(0);
                    } else {
                        // 块首项：置 inode = 0 保留 rec_len
                        w32(&mut raw, pos, 0);
                        raw[pos + 6..pos + rec_len].fill(0);
                    }
                    self.stamp_dir_block(dir_ino, dir_inode.generation, &mut raw)?;
                    self.write_block(blk_no, &raw)?;
                    let ts = now_ts();
                    dir_inode.mtime = ts;
                    dir_inode.ctime = ts;
                    self.write_inode(dir_ino, &dir_inode)?;
                    return Ok((cur.inode, cur.file_type));
                }
                prev_pos = Some((pos, rec_len));
                pos += rec_len;
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "目录中找不到指定项",
        ))
    }

    /// 修改子目录首目录块中的 `..` 指向新的父目录 `new_parent_ino`。
    fn dir_update_dotdot(&mut self, dir_ino: u32, new_parent_ino: u32) -> Result<()> {
        let mut dir_inode = self.read_inode(dir_ino)?;
        Self::check_inode_supported_for_read(&dir_inode, "待移动目录")?;
        let (blks_opt, _) = self.read_inode_map(&dir_inode)?;
        let first_blk = blks_opt
            .first()
            .and_then(|&b| b)
            .ok_or_else(|| bad("待移动目录缺少首目录块"))?;
        let mut raw = self.read_block(first_blk)?;
        let usable = self.dir_usable_len();
        let bs = self.block_size as usize;
        let mut pos = 0usize;
        let mut updated = false;
        while pos + 8 <= usable {
            let (cur, rec_len) = DirEntry::read_from(&raw[pos..usable], bs).map_err(fail)?;
            if rec_len == 0 {
                break;
            }
            if cur.inode != 0 && cur.name == b".." {
                w32(&mut raw, pos, new_parent_ino);
                updated = true;
                break;
            }
            pos += rec_len;
        }
        ensure(updated, "待移动目录缺少 '..' 目录项")?;
        self.stamp_dir_block(dir_ino, dir_inode.generation, &mut raw)?;
        self.write_block(first_blk, &raw)?;
        let ts = now_ts();
        dir_inode.ctime = ts;
        self.write_inode(dir_ino, &dir_inode)?;
        Ok(())
    }

    fn inc_dir_links(&mut self, dir_ino: u32) -> Result<()> {
        let mut inode = self.read_inode(dir_ino)?;
        let has_dir_nlink = self.sb.feature_ro_compat & RO_COMPAT_DIR_NLINK != 0;
        if inode.links_count == 1 && has_dir_nlink {
            // 已处于 DIR_NLINK 溢出状态（1 表示 >=65000），保持为 1
            return Ok(());
        }
        if inode.links_count >= 65000 {
            if has_dir_nlink {
                inode.links_count = 1;
            } else {
                return Err(bad("ext 父目录子目录链接数已达 65000 上限"));
            }
        } else {
            inode.links_count += 1;
        }
        self.write_inode(dir_ino, &inode)
    }

    fn dec_dir_links(&mut self, dir_ino: u32) -> Result<()> {
        let mut inode = self.read_inode(dir_ino)?;
        let has_dir_nlink = self.sb.feature_ro_compat & RO_COMPAT_DIR_NLINK != 0;
        if inode.links_count == 1 && has_dir_nlink {
            return Ok(());
        }
        if inode.links_count > 2 {
            inode.links_count -= 1;
            self.write_inode(dir_ino, &inode)?;
        }
        Ok(())
    }

    // ---- 公开四大业务操作 ----

    pub(crate) fn mkdir(&mut self, norm_path: &str) -> Result<()> {
        let (parent_ino, leaf) = self.resolve_parent(norm_path)?;
        ensure(
            self.lookup_in_dir(parent_ino, &leaf)?.is_none(),
            "目标目录或文件已存在",
        )?;
        let parent_inode = self.read_inode(parent_ino)?;
        Self::check_dir_writable(&parent_inode, "目标父目录")?;

        let (parent_group, _, _) = self.inode_location(parent_ino)?;
        let child_ino = self.alloc_inode(parent_group, true)?;
        let (child_group, _, _) = self.inode_location(child_ino)?;
        let blk = self.alloc_blocks(1, child_group)?[0];

        let ts = now_ts();
        let mut child_inode = Inode::empty(self.sb.inode_size);
        child_inode.mode = 0o040755;
        child_inode.size = self.block_size;
        child_inode.links_count = 2;
        child_inode.atime = ts;
        child_inode.ctime = ts;
        child_inode.mtime = ts;
        child_inode.crtime = ts;
        child_inode.generation = 1;
        child_inode.extra_isize = extra_isize_for(self.sb.inode_size);

        // 初始化 `.` 和 `..` 目录块
        let bs = self.block_size as usize;
        let usable = self.dir_usable_len();
        let ft = if self.has_filetype {
            FileType::Dir
        } else {
            FileType::Unknown
        };
        let mut dir_blk = vec![0u8; bs];
        DirEntry {
            inode: child_ino,
            file_type: ft,
            name: b".".to_vec(),
        }
        .write_to(&mut dir_blk[0..12], 12, bs)
        .map_err(fail)?;
        DirEntry {
            inode: parent_ino,
            file_type: ft,
            name: b"..".to_vec(),
        }
        .write_to(&mut dir_blk[12..usable], usable - 12, bs)
        .map_err(fail)?;
        self.stamp_dir_block(child_ino, child_inode.generation, &mut dir_blk)?;
        self.write_block(blk, &dir_blk)?;

        self.write_inode_dense_blocks(child_ino, &mut child_inode, &[blk], child_group)?;
        self.write_inode(child_ino, &child_inode)?;

        self.dir_insert(parent_ino, &leaf, child_ino, FileType::Dir)?;
        self.inc_dir_links(parent_ino)?;
        self.commit()
    }

    pub(crate) fn write_file(
        &mut self,
        norm_path: &str,
        src: &mut dyn Read,
        len: u64,
        cb: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        let (parent_ino, leaf) = self.resolve_parent(norm_path)?;
        ensure(
            self.lookup_in_dir(parent_ino, &leaf)?.is_none(),
            "目标文件或目录已存在",
        )?;
        let parent_inode = self.read_inode(parent_ino)?;
        Self::check_dir_writable(&parent_inode, "目标父目录")?;

        let bs = self.block_size;
        let need_data_blocks = len.div_ceil(bs);
        // 预留少量索引块和目录扩展块
        let meta_overhead = (need_data_blocks / 256).saturating_add(4);
        ensure(
            self.sb.free_blocks_count >= need_data_blocks.saturating_add(meta_overhead),
            "ext 分区空闲空间不足以写入该文件",
        )?;
        ensure(self.sb.free_inodes_count > 0, "ext 分区空闲 inode 不足")?;

        let (parent_group, _, _) = self.inode_location(parent_ino)?;
        let file_ino = self.alloc_inode(parent_group, false)?;
        let (file_group, _, _) = self.inode_location(file_ino)?;

        // 流式分配数据块并写入文件内容
        let mut data_blocks: Vec<u64> = Vec::with_capacity(need_data_blocks as usize);
        let mut done = 0u64;
        let chunk_blocks = 256usize; // 每次批量分配最多 1 MiB 连续块
        let mut blk_buf = vec![0u8; bs as usize];
        while done < len {
            if !cb(done, len) {
                return Err(std::io::Error::other("已取消导入"));
            }
            let remain_blks = (len - done).div_ceil(bs) as usize;
            let batch = remain_blks.min(chunk_blocks);
            let alloc = self.alloc_blocks(batch, file_group)?;
            for phys in alloc {
                let take = (len - done).min(bs) as usize;
                src.read_exact(&mut blk_buf[..take])?;
                if take < bs as usize {
                    blk_buf[take..].fill(0);
                }
                self.write_block(phys, &blk_buf)?;
                data_blocks.push(phys);
                done += take as u64;
                if !cb(done, len) {
                    return Err(std::io::Error::other("已取消导入"));
                }
            }
        }
        if !cb(len, len) {
            return Err(std::io::Error::other("已取消导入"));
        }

        let ts = now_ts();
        let mut file_inode = Inode::empty(self.sb.inode_size);
        file_inode.mode = 0o100644;
        file_inode.size = len;
        file_inode.links_count = 1;
        file_inode.atime = ts;
        file_inode.ctime = ts;
        file_inode.mtime = ts;
        file_inode.crtime = ts;
        file_inode.generation = 1;
        file_inode.extra_isize = extra_isize_for(self.sb.inode_size);

        self.write_inode_dense_blocks(file_ino, &mut file_inode, &data_blocks, file_group)?;
        self.write_inode(file_ino, &file_inode)?;

        // 大于 2 GiB 文件自动置位 RO_COMPAT_LARGE_FILE
        if len > 0x7FFF_FFFF && self.sb.feature_ro_compat & RO_COMPAT_LARGE_FILE == 0 {
            self.sb.feature_ro_compat |= RO_COMPAT_LARGE_FILE;
            w32(&mut self.sb_raw, 100, self.sb.feature_ro_compat);
            self.dirty_sb = true;
        }

        self.dir_insert(parent_ino, &leaf, file_ino, FileType::RegFile)?;
        self.commit()
    }

    pub(crate) fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        ensure(from != to, "源路径与目标路径相同")?;
        let (src_parent, src_name) = self.resolve_parent(from)?;
        let (dst_parent, dst_name) = self.resolve_parent(to)?;
        ensure(
            !(src_parent == ROOT_INO && src_name == b"lost+found"),
            "禁止移动或重命名系统目录 lost+found",
        )?;
        ensure(
            self.lookup_in_dir(dst_parent, &dst_name)?.is_none(),
            "目标路径已存在",
        )?;

        let (target_ino, target_ft) = self
            .lookup_in_dir(src_parent, &src_name)?
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "源路径不存在"))?;
        let target_inode = self.read_inode(target_ino)?;
        Self::check_inode_supported_for_read(&target_inode, "源对象")?;
        let is_dir = target_inode.mode & 0o170000 == 0o040000;

        // 防止将目录移入自身或其子目录（沿 `..` 链追溯至根目录）
        if is_dir && src_parent != dst_parent {
            let mut probe = dst_parent;
            for _ in 0..256 {
                ensure(probe != target_ino, "目录不可移入自身或其子目录")?;
                if probe == ROOT_INO {
                    break;
                }
                let Some((up, _)) = self.lookup_in_dir(probe, b"..")? else {
                    break;
                };
                if up == probe {
                    break;
                }
                probe = up;
            }
        }

        // 先校验两个父目录均可写，避免删完源项后插入目标失败
        let sp_inode = self.read_inode(src_parent)?;
        Self::check_dir_writable(&sp_inode, "源父目录")?;
        if dst_parent != src_parent {
            let dp_inode = self.read_inode(dst_parent)?;
            Self::check_dir_writable(&dp_inode, "目标父目录")?;
        }

        let effective_ft = if target_ft != FileType::Unknown {
            target_ft
        } else {
            FileType::from_mode(target_inode.mode)
        };

        self.dir_remove(src_parent, &src_name)?;
        self.dir_insert(dst_parent, &dst_name, target_ino, effective_ft)?;

        if is_dir && src_parent != dst_parent {
            self.dir_update_dotdot(target_ino, dst_parent)?;
            self.dec_dir_links(src_parent)?;
            self.inc_dir_links(dst_parent)?;
        }

        let mut fresh_target = self.read_inode(target_ino)?;
        fresh_target.ctime = now_ts();
        self.write_inode(target_ino, &fresh_target)?;
        self.commit()
    }

    pub(crate) fn delete(&mut self, norm_path: &str) -> Result<()> {
        let (parent_ino, leaf) = self.resolve_parent(norm_path)?;
        ensure(
            !(parent_ino == ROOT_INO && leaf == b"lost+found"),
            "禁止删除系统目录 lost+found",
        )?;
        let (target_ino, _) = self
            .lookup_in_dir(parent_ino, &leaf)?
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "目标路径不存在"))?;
        ensure(target_ino != ROOT_INO, "禁止删除根目录")?;

        let mut target_inode = self.read_inode(target_ino)?;
        Self::check_inode_supported_for_read(&target_inode, "待删除对象")?;
        ensure(
            !target_inode.flags.contains(InodeFlags::EA_INODE),
            "暂不支持离线删除扩展属性专用 inode",
        )?;
        ensure(
            target_inode.file_acl == 0,
            "目标包含外置扩展属性块（xattr block），暂不支持离线删除以避免误释共享块",
        )?;

        let is_dir = target_inode.mode & 0o170000 == 0o040000;
        if is_dir {
            let entries = self.list_dir(target_ino)?;
            let non_dot = entries
                .iter()
                .any(|(n, _, _)| n.as_slice() != b"." && n.as_slice() != b"..");
            ensure(!non_dot, "目录非空，请先删除目录内的子项")?;
        }

        // 先校验父目录可写并移除目录项
        self.dir_remove(parent_ino, &leaf)?;
        if is_dir {
            self.dec_dir_links(parent_ino)?;
        }

        // 递减链接计数：目录初始链接为 2（自身 . 与父目录项），删除即归零；普通文件递减 1
        let remaining_links = if is_dir {
            0
        } else {
            target_inode.links_count.saturating_sub(1)
        };

        if remaining_links == 0 {
            // 释放全部数据块与索引块
            let (data_blks, meta_blks) = self.read_inode_map(&target_inode)?;
            for b in data_blks.into_iter().flatten() {
                self.free_block(b)?;
            }
            for m in meta_blks {
                self.free_block(m)?;
            }

            let mut cleared = Inode::empty(self.sb.inode_size);
            cleared.dtime = now_ts().secs.max(0) as u32;
            cleared.generation = target_inode.generation;
            cleared.extra_isize = target_inode.extra_isize;
            self.write_inode(target_ino, &cleared)?;
            self.free_inode(target_ino, is_dir)?;
        } else {
            target_inode.links_count = remaining_links;
            target_inode.ctime = now_ts();
            self.write_inode(target_ino, &target_inode)?;
        }

        self.commit()
    }
}

/// 就地修补块组描述符原始字节中的动态字段（保留所有未知字节）。
pub(crate) fn patch_group_desc_raw(raw: &mut [u8], gd: &GroupDescriptor, desc_size: usize) {
    w32(raw, 0x00, gd.block_bitmap as u32);
    w32(raw, 0x04, gd.inode_bitmap as u32);
    w32(raw, 0x08, gd.inode_table as u32);
    w16(raw, 0x0C, gd.free_blocks_count as u16);
    w16(raw, 0x0E, gd.free_inodes_count as u16);
    w16(raw, 0x10, gd.used_dirs_count as u16);
    w16(raw, 0x12, gd.flags);
    w16(raw, 0x18, gd.block_bitmap_csum as u16);
    w16(raw, 0x1A, gd.inode_bitmap_csum as u16);
    w16(raw, 0x1C, gd.itable_unused as u16);
    if desc_size >= GroupDescriptor::SIZE_64 {
        w32(raw, 0x20, (gd.block_bitmap >> 32) as u32);
        w32(raw, 0x24, (gd.inode_bitmap >> 32) as u32);
        w32(raw, 0x28, (gd.inode_table >> 32) as u32);
        w16(raw, 0x2C, (gd.free_blocks_count >> 16) as u16);
        w16(raw, 0x2E, (gd.free_inodes_count >> 16) as u16);
        w16(raw, 0x30, (gd.used_dirs_count >> 16) as u16);
        w16(raw, 0x32, (gd.itable_unused >> 16) as u16);
        w16(raw, 0x38, (gd.block_bitmap_csum >> 16) as u16);
        w16(raw, 0x3A, (gd.inode_bitmap_csum >> 16) as u16);
    }
}

/// 就地修补超级块原始字节中的关键计数字段与时间戳（保留全部未建模字段）。
pub(crate) fn patch_superblock_counts(
    sb_raw: &mut [u8; 1024],
    sb: &SuperBlock,
    has_64bit: bool,
    wtime_secs: u64,
) {
    w32(sb_raw, 0x00, sb.inodes_count);
    w32(sb_raw, 0x04, sb.blocks_count as u32);
    w32(sb_raw, 0x08, sb.r_blocks_count as u32);
    w32(sb_raw, 0x0C, sb.free_blocks_count as u32);
    w32(sb_raw, 0x10, sb.free_inodes_count);
    w32(sb_raw, 0x30, wtime_secs as u32);
    w32(sb_raw, 0x64, sb.feature_ro_compat);
    if has_64bit {
        w32(sb_raw, 0x150, (sb.blocks_count >> 32) as u32);
        w32(sb_raw, 0x154, (sb.r_blocks_count >> 32) as u32);
        w32(sb_raw, 0x158, (sb.free_blocks_count >> 32) as u32);
    }
    // s_wtime_hi @ 0x195 (1 byte, bits 32..39)
    sb_raw[0x195] = ((wtime_secs >> 32) & 0xFF) as u8;
}
