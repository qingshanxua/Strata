//! 纯 Rust HFS+ / HFSX 卷格式化器（遵循 Apple TN1150 磁盘格式规范）。
//! 构造大端序主/备 Volume Header、Allocation File (CNID 6, MSB-first 位图)、
//! Extents Overflow B-tree (CNID 3) 与 Catalog B-tree (CNID 4, 根目录 CNID 2 + Thread)。
use crate::format::zero;
use crate::util::*;
use std::io::{Result, Seek, Write};
use uuid::Uuid;

/// Mac HFS+ 纪元偏移：1904-01-01 00:00:00 UTC 到 1970-01-01 00:00:00 UTC 的秒数。
const MAC_EPOCH_OFFSET: u64 = 2_082_844_800;

/// HFS+ 卷标默认回退名（TN1150 要求 Catalog 根目录键名长度在 1..=255 个 UTF-16 单元之间）。
const DEFAULT_VOLUME_NAME: &str = "Untitled";

/// B-tree 节点固定大小（4096 B，适用于标准 HFS+ / HFSX 卷并兼容 fsck.hfsplus）。
const BTREE_NODE_SIZE: u32 = 4096;

fn mac_now() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    unix.saturating_add(MAC_EPOCH_OFFSET).min(u64::from(u32::MAX)) as u32
}

fn w16be(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_be_bytes());
}
fn w32be(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_be_bytes());
}
fn w64be(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_be_bytes());
}

fn write_fork(
    dst: &mut [u8],
    logical_size: u64,
    clump_size: u32,
    start_block: u32,
    block_count: u32,
) {
    w64be(dst, 0, logical_size);
    w32be(dst, 8, clump_size);
    w32be(dst, 12, block_count);
    w32be(dst, 16, start_block);
    w32be(dst, 20, block_count);
}

/// 构造 B-tree Header Node（Node 0）：NodeDescriptor + BTHeaderRec + UserData + MapRecord + 尾偏移表。
#[allow(clippy::too_many_arguments)]
fn build_btree_header_node(
    tree_depth: u16,
    root_node: u32,
    leaf_records: u32,
    first_leaf: u32,
    last_leaf: u32,
    max_key_len: u16,
    total_nodes: u32,
    used_nodes: u32,
    clump_size: u32,
    key_compare_type: u8,
    attributes: u32,
) -> Vec<u8> {
    let node_size = BTREE_NODE_SIZE as usize;
    let mut node = vec![0u8; node_size];

    // BTNodeDescriptor (14 B)
    // fLink = 0, bLink = 0, kind = 1 (kBTHeaderNode), height = 0, numRecords = 3, reserved = 0
    node[8] = 1;
    node[9] = 0;
    w16be(&mut node, 10, 3);

    // Record 0 @ 14: BTHeaderRec (106 B)
    let h = 14;
    w16be(&mut node, h, tree_depth);
    w32be(&mut node, h + 2, root_node);
    w32be(&mut node, h + 6, leaf_records);
    w32be(&mut node, h + 10, first_leaf);
    w32be(&mut node, h + 14, last_leaf);
    w16be(&mut node, h + 18, BTREE_NODE_SIZE as u16);
    w16be(&mut node, h + 20, max_key_len);
    w32be(&mut node, h + 22, total_nodes);
    w32be(&mut node, h + 26, total_nodes.saturating_sub(used_nodes));
    // reserved1 = 0 (2B)
    w32be(&mut node, h + 32, clump_size);
    node[h + 36] = 0; // btreeType = kHFSBTreeType
    node[h + 37] = key_compare_type;
    w32be(&mut node, h + 38, attributes);
    // reserved3 (64B) = 0

    // Record 1 @ 120: UserDataRecord (128 B, all zeros)
    // Record 2 @ 248: MapRecord (node_size - 248 - 8 = 3840 B), MSB-first
    let map_off = 248;
    for idx in 0..used_nodes as usize {
        node[map_off + idx / 8] |= 0x80u8 >> (idx % 8);
    }

    // Node record offsets at end of node (reverse order: free_space, rec2, rec1, rec0)
    let free_off = (node_size - 8) as u16;
    w16be(&mut node, node_size - 8, free_off);
    w16be(&mut node, node_size - 6, 248);
    w16be(&mut node, node_size - 4, 120);
    w16be(&mut node, node_size - 2, 14);
    node
}

/// 构造 Catalog B-tree 根叶节点（Node 1）：包含根目录记录（CNID 2）与目录线程记录（Thread）。
fn build_catalog_root_leaf(name_utf16: &[u16], now: u32) -> Vec<u8> {
    let node_size = BTREE_NODE_SIZE as usize;
    let mut node = vec![0u8; node_size];

    // BTNodeDescriptor (14 B): kind = -1 (0xFF, kBTLeafNode), height = 1, numRecords = 2
    node[8] = 0xFF;
    node[9] = 1;
    w16be(&mut node, 10, 2);

    let name_len = name_utf16.len() as u16;
    let name_bytes = name_utf16.len() * 2;

    // Record 0 @ 14: Root Folder Record (parentID = 1, name = vol_name, folderID = 2)
    let rec0 = 14usize;
    let key0_len = (6 + name_bytes) as u16;
    w16be(&mut node, rec0, key0_len);
    w32be(&mut node, rec0 + 2, 1); // kHFSRootParentID
    w16be(&mut node, rec0 + 6, name_len);
    for (i, &u) in name_utf16.iter().enumerate() {
        w16be(&mut node, rec0 + 8 + i * 2, u);
    }
    let val0 = rec0 + 2 + key0_len as usize;
    w16be(&mut node, val0, 0x0001); // kHFSPlusFolderRecord
    w16be(&mut node, val0 + 2, 0); // flags
    w32be(&mut node, val0 + 4, 0); // valence (0 children)
    w32be(&mut node, val0 + 8, 2); // kHFSRootFolderID
    w32be(&mut node, val0 + 12, now); // createDate
    w32be(&mut node, val0 + 16, now); // contentModDate
    w32be(&mut node, val0 + 20, now); // attributeModDate
    w32be(&mut node, val0 + 24, now); // accessDate
    w32be(&mut node, val0 + 28, 0); // backupDate
    // HFSPlusBSDInfo (16 B @ val0 + 32): ownerID=0, groupID=0, adminFlags=0, ownerFlags=0, fileMode=0o040755
    w16be(&mut node, val0 + 42, 0o040755);
    // userInfo (16B) + finderInfo (16B) + textEncoding (4B) + reserved (4B) = 0
    let rec1 = val0 + 88;

    // Record 1 @ rec1: Root Folder Thread Record (parentID = 2, name = "", value.parentID = 1, value.name = vol_name)
    w16be(&mut node, rec1, 6); // keyLength = 6 (parentID 4B + nameLen 2B)
    w32be(&mut node, rec1 + 2, 2); // kHFSRootFolderID
    w16be(&mut node, rec1 + 6, 0); // empty name
    let val1 = rec1 + 8;
    w16be(&mut node, val1, 0x0003); // kHFSPlusFolderThreadRecord
    w16be(&mut node, val1 + 2, 0); // reserved
    w32be(&mut node, val1 + 4, 1); // parentID = kHFSRootParentID
    w16be(&mut node, val1 + 8, name_len);
    for (i, &u) in name_utf16.iter().enumerate() {
        w16be(&mut node, val1 + 10 + i * 2, u);
    }
    let free_off = val1 + 10 + name_bytes;

    // Offsets table at end of node (3 entries: free_off, rec1, rec0)
    w16be(&mut node, node_size - 6, free_off as u16);
    w16be(&mut node, node_size - 4, rec1 as u16);
    w16be(&mut node, node_size - 2, rec0 as u16);
    node
}

/// 格式化有界区域为标准 HFS+（大小写不敏感）或 HFSX（大小写敏感）。
pub(crate) fn format_hfs(
    rw: &mut (impl Write + Seek),
    bytes: u64,
    sector_size: u32,
    label: &str,
    cluster: u32,
    hfsx: bool,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let bs = if cluster == 0 {
        4096u32.max(sector_size)
    } else {
        cluster
    };
    ensure(
        bs.is_power_of_two() && (512..=65536).contains(&bs) && bs >= sector_size,
        "HFS+ 分配块大小需为 512..=65536 字节且不小于逻辑扇区的 2 次幂",
    )?;
    let bs64 = u64::from(bs);
    ensure(
        bytes >= 2 * 1024 * 1024,
        "HFS+ 分区容量至少需要 2 MiB",
    )?;

    let total_blocks_u64 = bytes / bs64;
    ensure(
        total_blocks_u64 >= 64 && total_blocks_u64 <= u64::from(u32::MAX),
        "HFS+ 分配块数量超出 32 位合法范围",
    )?;
    let total_blocks = total_blocks_u64 as u32;
    let vol_bytes = total_blocks_u64 * bs64;

    // 卷标：若用户未提供，采用标准默认名 "Untitled"（TN1150 要求根目录名非空，最多 255 UTF-16 单元）
    let effective_label = if label.is_empty() {
        DEFAULT_VOLUME_NAME
    } else {
        label
    };
    ensure(
        !effective_label.contains(':') && !effective_label.contains('/'),
        "HFS+ 卷标不可包含 ':' 或 '/'",
    )?;
    let name_utf16: Vec<u16> = effective_label.encode_utf16().collect();
    ensure(
        !name_utf16.is_empty() && name_utf16.len() <= 255,
        "HFS+ 卷标长度需在 1..=255 个 UTF-16 字符之间",
    )?;

    // 计算系统文件几何布局
    let head_blocks = 1536u64.div_ceil(bs64) as u32;
    let tail_blocks = 1024u64.div_ceil(bs64) as u32;

    // 1. Allocation File (CNID 6)
    let alloc_bytes = align(total_blocks_u64.div_ceil(8), bs64);
    let alloc_blocks = (alloc_bytes / bs64) as u32;
    let alloc_start = head_blocks;

    // 2. Extents Overflow B-tree (CNID 3): 大小需同时为 BTREE_NODE_SIZE 与 bs 的整数倍
    let unit = u64::from(BTREE_NODE_SIZE).max(bs64);
    let ext_bytes = align(((vol_bytes / 128).clamp(32 * 1024, 1024 * 1024)).max(unit), unit);
    let ext_blocks = (ext_bytes / bs64) as u32;
    let ext_nodes = (ext_bytes / u64::from(BTREE_NODE_SIZE)) as u32;
    let ext_start = alloc_start
        .checked_add(alloc_blocks)
        .ok_or_else(|| bad("HFS+ 元数据块号溢出"))?;

    // 3. Catalog B-tree (CNID 4): 至少 2 个节点（Header + Root Leaf）
    let cat_min = (64 * 1024u64).max(unit * 2);
    let cat_bytes = align(((vol_bytes / 64).clamp(cat_min, 4 * 1024 * 1024)).max(cat_min), unit);
    let cat_blocks = (cat_bytes / bs64) as u32;
    let cat_nodes = (cat_bytes / u64::from(BTREE_NODE_SIZE)) as u32;
    let cat_start = ext_start
        .checked_add(ext_blocks)
        .ok_or_else(|| bad("HFS+ 元数据块号溢出"))?;

    let meta_end = cat_start
        .checked_add(cat_blocks)
        .ok_or_else(|| bad("HFS+ 元数据块号溢出"))?;
    let used_blocks = meta_end
        .checked_add(tail_blocks)
        .ok_or_else(|| bad("HFS+ 元数据块号溢出"))?;
    ensure(
        used_blocks < total_blocks,
        "HFS+ 分区太小，不足以容纳系统元数据与可用空间",
    )?;
    let free_blocks = total_blocks - used_blocks;

    // 清零前部元数据区（包含主卷头、Allocation、Extents、Catalog）以及尾部保留块（包含备卷头）
    let prefix_bytes = u64::from(meta_end) * bs64;
    let tail_off = vol_bytes - u64::from(tail_blocks) * bs64;
    let tail_len = bytes - tail_off;
    zero(rw, 0, prefix_bytes, &mut |a, b| {
        cb(a.saturating_mul(bytes / b.max(1)) / 2, bytes)
    })?;
    zero(rw, tail_off, tail_len, &mut |_, _| true)?;

    // 写入 Allocation File 位图（MSB-first：bit 7 = block 0）
    let mut bitmap = vec![0u8; alloc_bytes as usize];
    let mut mark_used = |blk: u32| {
        let idx = blk as usize;
        bitmap[idx / 8] |= 0x80u8 >> (idx % 8);
    };
    for blk in 0..meta_end {
        mark_used(blk);
    }
    for blk in (total_blocks - tail_blocks)..total_blocks {
        mark_used(blk);
    }
    put(rw, u64::from(alloc_start) * bs64, &bitmap)?;

    // 写入 Extents Overflow B-tree Header Node (Node 0)
    // kBTBigKeysMask = 0x0000_0002
    let ext_hdr = build_btree_header_node(
        0,
        0,
        0,
        0,
        0,
        10,
        ext_nodes,
        1,
        ext_bytes as u32,
        0,
        0x0000_0002,
    );
    put(rw, u64::from(ext_start) * bs64, &ext_hdr)?;

    // 写入 Catalog B-tree Header Node (Node 0) 与 Root Leaf Node (Node 1)
    // HFS+: keyCompareType = 0xCF (CaseFolding); HFSX: 0xBC (BinaryCompare, 大小写敏感)
    // attributes = kBTBigKeysMask (2) | kBTVariableIndexKeysMask (4) = 6
    let now = mac_now();
    let cat_hdr = build_btree_header_node(
        1,
        1,
        2,
        1,
        1,
        516,
        cat_nodes,
        2,
        cat_bytes as u32,
        if hfsx { 0xBC } else { 0xCF },
        0x0000_0006,
    );
    let cat_leaf = build_catalog_root_leaf(&name_utf16, now);
    let cat_off = u64::from(cat_start) * bs64;
    put(rw, cat_off, &cat_hdr)?;
    put(rw, cat_off + u64::from(BTREE_NODE_SIZE), &cat_leaf)?;

    // 构造主/备 Volume Header (512 B)
    let mut vh = [0u8; 512];
    if hfsx {
        vh[0..2].copy_from_slice(b"HX");
        w16be(&mut vh, 2, 5);
    } else {
        vh[0..2].copy_from_slice(b"H+");
        w16be(&mut vh, 2, 4);
    }
    w32be(&mut vh, 4, 0x0000_0100); // kHFSVolumeUnmountedBit
    vh[8..12].copy_from_slice(b"10.0"); // lastMountedVersion
    w32be(&mut vh, 12, 0); // journalInfoBlock
    w32be(&mut vh, 16, now); // createDate
    w32be(&mut vh, 20, now); // modifyDate
    w32be(&mut vh, 24, 0); // backupDate
    w32be(&mut vh, 28, now); // checkedDate
    w32be(&mut vh, 32, 0); // fileCount
    w32be(&mut vh, 36, 0); // folderCount (根目录不计入)
    w32be(&mut vh, 40, bs);
    w32be(&mut vh, 44, total_blocks);
    w32be(&mut vh, 48, free_blocks);
    w32be(&mut vh, 52, meta_end); // nextAllocation
    let default_clump = bs.max(65536);
    w32be(&mut vh, 56, default_clump); // rsrcClumpSize
    w32be(&mut vh, 60, default_clump); // dataClumpSize
    w32be(&mut vh, 64, 16); // nextCatalogID (kHFSFirstUserCatalogNodeID)
    w32be(&mut vh, 68, 0); // writeCount
    w64be(&mut vh, 72, 1); // encodingsBitmap (bit 0 = MacRoman/UTF-8)
    // finderInfo[6..8] (offset 104..112): 随机 64-bit 卷 ID
    let uid = Uuid::new_v4();
    vh[104..112].copy_from_slice(&uid.as_bytes()[..8]);

    write_fork(
        &mut vh[112..192],
        alloc_bytes,
        alloc_bytes as u32,
        alloc_start,
        alloc_blocks,
    );
    write_fork(
        &mut vh[192..272],
        ext_bytes,
        ext_bytes as u32,
        ext_start,
        ext_blocks,
    );
    write_fork(
        &mut vh[272..352],
        cat_bytes,
        cat_bytes as u32,
        cat_start,
        cat_blocks,
    );

    // 写入主 Volume Header (offset 1024) 与 Alternate Volume Header (vol_bytes - 1024)
    put(rw, 1024, &vh)?;
    put(rw, vol_bytes - 1024, &vh)?;
    progress(cb, bytes, bytes)
}
