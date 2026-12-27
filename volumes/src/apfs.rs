//! APFS containers, live unencrypted volumes, historical snapshots,
//! Space Manager allocation bitmaps, and historical-checkpoint deleted-file recovery.
//! Each live data read checks the same container checkpoint, volume ID (and snapshot XID)
//! before addressing the inode. Encrypted, sealed, and Fusion volumes report explicit
//! diagnostics instead of guessing.
use super::decoded::{ReadAt, Window};
use super::*;
use ferrosys::apfs::{
    ondisk::{
        child_oid, container_incompat, extended_fields, inode_field, inode_number, kind, record_kind,
        role_name, verify, volume_flags, volume_incompat, xattr_flags, xattr_name,
        CHECKPOINT_AREA_IS_TREE, CI_COUNT_MASK, CheckpointMap, ChunkInfo, ChunkList,
        ContainerSuperblock, DataStream, EntryKey, EntrySizes, EntryValue, FileExtent, InodeValue,
        KeyHeader, MapKey, MapValue, Node as ApfsBtreeNode, ObjectHeader, ObjectMap, SpaceManager,
        VolumeSuperblock, XattrValue, DECMPFS_XATTR, INTERNAL_EVER_CLONED, MAP_VALUE_DELETED,
        RESOURCE_FORK_XATTR, SYMLINK_XATTR,
    },
    Container, OpenOptions, ReadError, Reader, Snapshot as ApfsSnapshot, VolumeSelector,
};
use std::cell::RefCell;

#[derive(Debug, Clone, Copy)]
struct Identity {
    container: [u8; 16],
    xid: u64,
    slot: usize,
    volume: [u8; 16],
}
struct Volume {
    key: Identity,
    name: String,
    reason: Option<String>,
}
pub(super) struct Apfs {
    container_uuid: [u8; 16],
    live_xid: u64,
    block_size: u32,
    block_count: u64,
    volumes: Vec<Volume>,
    multi: bool,
    unreadable_count: usize,
}
#[derive(Debug, Clone)]
pub(super) struct Locator {
    part: Part,
    key: Identity,
    snapshot: Option<(Vec<u8>, u64)>,
    inode: u64,
    size: u64,
}

fn error(e: ReadError) -> io::Error {
    invalid(format!("APFS 元数据或文件读取失败 · {e}"))
}
fn options(len: u64) -> ferrosys::OpenOptions {
    ferrosys::OpenOptions::new()
        .len(len)
        .limits(ferrosys::Limits::new().max_file_bytes(64 << 20))
}

fn diagnose_volume_boundary(sb: &VolumeSuperblock) -> Option<String> {
    if !sb.is_unencrypted() {
        let mode = if sb.flags & volume_flags::ONE_KEY != 0 {
            "单密钥加密（FileVault / 卷级加密）"
        } else {
            "逐文件密钥加密（软件或硬件 AES-XTS）"
        };
        return Some(format!(
            "卷已启用 {mode}，无法离线解密。请先在 macOS 解锁后导出明文镜像再读取"
        ));
    }
    if sb.encryption_rolling_oid != 0
        || (sb.incompatible_features & volume_incompat::ENCRYPTION_ROLLED) != 0
    {
        return Some("卷正在执行加密/解密滚动迁移（encryption_rolling），仅列出卷信息".into());
    }
    if sb.incompatible_features & volume_incompat::SEALED != 0 {
        return Some("卷为 macOS 密封系统卷（Sealed / SSV），超出当前离线只读边界".into());
    }
    if sb.incompatible_features & volume_incompat::INCOMPLETE_RESTORE != 0 {
        return Some("卷处于未完成恢复状态（INCOMPLETE_RESTORE），仅列出卷信息".into());
    }
    None
}

fn compression_label(method: u32) -> &'static str {
    match method {
        3 => "zlib 内联",
        4 => "zlib 资源分支",
        7 => "LZVN 内联",
        8 => "LZVN 资源分支",
        11 => "LZFSE 内联",
        12 => "LZFSE 资源分支",
        13 => "LZBitmap 内联",
        14 => "LZBitmap 资源分支",
        _ => "系统压缩",
    }
}

fn apfs_time(nanos: i64) -> String {
    if nanos == 0 {
        String::new()
    } else {
        utc(nanos.div_euclid(1_000_000_000))
    }
}

pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    b: &[u8],
) -> io::Result<(Apfs, VolumeInfo)> {
    let block = le32(b, 36);
    let blocks = le64(b, 40);
    require(
        block.is_power_of_two() && (4096..=65536).contains(&block) && blocks > 0,
        "APFS 容器块大小或数量无效",
    )?;
    let bytes = mul(block as u64, blocks)?;
    s.part = s.part.within(bytes)?;
    let part = s.part;
    let stop = s.stop;
    let mut read = |off: u64, dst: &mut [u8]| {
        s.tick(dst.len() as u64)?;
        read_exact_at(s.r, part.abs(off, dst.len() as u64)?, dst, stop)
    };
    let v = Container::open_with(
        Window {
            len: bytes,
            pos: 0,
            read_at: &mut read,
        },
        &options(bytes),
    )
    .map_err(error);
    check(stop)?;
    let c = v?;
    require(
        c.block_size() == block && c.superblock().block_count == blocks,
        "APFS 选定检查点与容器几何不符",
    )?;
    let unreadable_count = c.unreadable_volumes().len();
    let count = c.volumes().len() + unreadable_count;
    let id = c.superblock().uuid;
    let live_xid = c.xid();
    let mut volumes = Vec::new();
    let mut details = vec![
        ("容器 UUID".into(), uuid(&id)),
        ("当前检查点事务 ID".into(), live_xid.to_string()),
        ("当前检查点物理块".into(), c.checkpoint_address().to_string()),
        ("跳过的历史检查点数".into(), c.passed_over().len().to_string()),
        ("容器内卷数".into(), count.to_string()),
        (
            "读写边界".into(),
            "只读（未加密 APFS 卷当前检查点、历史快照、历史检查点删除恢复与 SpaceManager 已用块识别；加密/密封卷仅诊断）".into(),
        ),
    ];
    for item in c.volumes() {
        let sb = &item.superblock;
        let name =
            component(&String::from_utf8_lossy(item.name())).unwrap_or_else(|| "未命名卷".into());
        let role = role_name(sb.role).unwrap_or("custom");
        let reason = diagnose_volume_boundary(sb)
            .or_else(|| item.refusal().map(|e| format!("卷不受当前只读模式支持 · {e}")));
        let status = reason.clone().unwrap_or_else(|| {
            format!(
                "未加密 · 角色 {role} · {} 个文件，{} 个目录，{} 个快照",
                sb.file_count, sb.directory_count, sb.snapshot_count
            )
        });
        details.push((format!("卷 {} · {name}", item.slot), status));
        volumes.push(Volume {
            name,
            reason,
            key: Identity {
                container: id,
                xid: live_xid,
                slot: item.slot,
                volume: sb.uuid,
            },
        });
    }
    for bad in c.unreadable_volumes() {
        details.push((
            format!("卷 {}", bad.slot),
            format!("卷头读取失败 · {}", bad.error),
        ));
    }
    let label = volumes
        .iter()
        .map(|v| v.name.as_str())
        .collect::<Vec<_>>()
        .join("、");
    let info = VolumeInfo {
        fs: "APFS".into(),
        label,
        bytes,
        block_size: block,
        details,
    };
    Ok((
        Apfs {
            container_uuid: id,
            live_xid,
            block_size: block,
            block_count: blocks,
            volumes,
            multi: count > 1,
            unreadable_count,
        },
        info,
    ))
}

// ---------------------------------------------------------------------------
// Low-level verified APFS block / SpaceManager / historical checkpoint helpers
// ---------------------------------------------------------------------------

fn read_apfs_block<R: Read + Seek>(
    s: &mut Source<'_, R>,
    bs: u64,
    total_blocks: u64,
    blk: u64,
) -> io::Result<Vec<u8>> {
    require(blk < total_blocks, "APFS 物理块号超出容器边界")?;
    s.read(mul(blk, bs)?, bs as usize)
}

fn read_verified_apfs_block<R: Read + Seek>(
    s: &mut Source<'_, R>,
    bs: u64,
    total_blocks: u64,
    blk: u64,
) -> io::Result<(ObjectHeader, Vec<u8>)> {
    let raw = read_apfs_block(s, bs, total_blocks, blk)?;
    require(verify(&raw), "APFS 对象块 Fletcher-64 校验失败")?;
    let hdr = ObjectHeader::read_from(&raw).map_err(|e| invalid(format!("APFS 对象头无效 · {e}")))?;
    Ok((hdr, raw))
}

fn merge_block_ranges(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable();
    let mut out = 0usize;
    for i in 0..ranges.len() {
        let (start, end) = ranges[i];
        if start >= end {
            continue;
        }
        if out > 0 && start <= ranges[out - 1].1 {
            ranges[out - 1].1 = ranges[out - 1].1.max(end);
        } else {
            ranges[out] = (start, end);
            out += 1;
        }
    }
    ranges.truncate(out);
}

struct ParsedSpaceManager {
    sb: ContainerSuperblock,
    sm: SpaceManager,
    chunks: Vec<ChunkInfo>,
    protected_blocks: Vec<(u64, u64)>,
}

/// Locate and verify the live checkpoint's Space Manager, CAB/CIB lists, and chunk descriptors.
fn load_space_manager<R: Read + Seek>(
    s: &mut Source<'_, R>,
    container_uuid: [u8; 16],
    live_xid: u64,
    block_size: u32,
    block_count: u64,
) -> io::Result<ParsedSpaceManager> {
    let bs = u64::from(block_size);
    let blk0 = read_apfs_block(s, bs, block_count, 0)?;
    let b0_sb = ContainerSuperblock::read_from(&blk0)
        .map_err(|e| invalid(format!("APFS 块 0 容器头无效 · {e}")))?;
    let desc_blocks_raw = b0_sb.checkpoint.desc_blocks;
    require(
        desc_blocks_raw & CHECKPOINT_AREA_IS_TREE == 0,
        "APFS 检查点描述区为树结构，保守保留全卷",
    )?;
    let desc_blocks = u64::from(desc_blocks_raw);
    let desc_base = b0_sb.checkpoint.desc_base;
    require(
        desc_blocks > 0
            && desc_blocks <= 4096
            && add(desc_base, desc_blocks)? <= block_count,
        "APFS 检查点描述区几何越界",
    )?;

    // Scan checkpoint descriptor area once to collect the live NXSB and its CPM blocks.
    let mut live_sb: Option<ContainerSuperblock> = None;
    let mut cpm_blocks: Vec<(u64, Vec<u8>)> = Vec::new();
    for i in 0..desc_blocks {
        check(s.stop)?;
        let blk = desc_base + i;
        let Ok((hdr, raw)) = read_verified_apfs_block(s, bs, block_count, blk) else {
            continue;
        };
        if hdr.xid != live_xid {
            continue;
        }
        match hdr.kind() {
            kind::CONTAINER_SUPERBLOCK => {
                if let Ok(sb) = ContainerSuperblock::read_from(&raw) {
                    if sb.uuid == container_uuid
                        && sb.block_size == block_size
                        && sb.block_count == block_count
                    {
                        live_sb = Some(sb);
                    }
                }
            }
            kind::CHECKPOINT_MAP => {
                cpm_blocks.push((blk, raw));
            }
            _ => {}
        }
    }
    let sb = live_sb.ok_or_else(|| invalid("APFS 描述区未找到当前检查点容器超级块"))?;
    require(
        sb.incompatible_features & container_incompat::FUSION == 0
            && sb.checkpoint.data_blocks & CHECKPOINT_AREA_IS_TREE == 0
            && sb.blocked_out.count == 0
            && sb.evict_mapping_tree_oid == 0,
        "APFS 容器处于 Fusion、树状检查点或缩容迁移状态",
    )?;
    let data_blocks = u64::from(sb.checkpoint.data_blocks);
    let data_base = sb.checkpoint.data_base;
    require(
        data_blocks > 0 && add(data_base, data_blocks)? <= block_count,
        "APFS 检查点数据区几何越界",
    )?;

    // Find the SpaceManager mapping among the live checkpoint's CPM blocks.
    let mut sm_addr = None;
    let mut sm_size = 0u32;
    for (_, raw) in &cpm_blocks {
        if let Ok((_, mappings)) = CheckpointMap::read_from(raw) {
            for m in mappings {
                if m.oid == sb.space_manager_oid && m.kind() == kind::SPACE_MANAGER {
                    sm_addr = Some(m.address);
                    sm_size = m.size;
                    break;
                }
            }
        }
        if sm_addr.is_some() {
            break;
        }
    }
    let sm_blk = sm_addr.ok_or_else(|| invalid("APFS 当前检查点未映射 SpaceManager"))?;
    require(
        sm_blk >= data_base && sm_blk < data_base + data_blocks && sm_size as u64 >= bs,
        "APFS SpaceManager 地址不在检查点数据区内",
    )?;
    let sm_blks = u64::from(sm_size).div_ceil(bs);
    require(
        sm_blks <= 64 && add(sm_blk, sm_blks)? <= data_base + data_blocks,
        "APFS SpaceManager 块长度异常",
    )?;
    let mut sm_raw = Vec::with_capacity((sm_blks * bs) as usize);
    for i in 0..sm_blks {
        sm_raw.extend_from_slice(&read_apfs_block(s, bs, block_count, sm_blk + i)?);
    }
    require(verify(&sm_raw), "APFS SpaceManager Fletcher-64 校验失败")?;
    let sm = SpaceManager::read_from(&sm_raw)
        .map_err(|e| invalid(format!("APFS SpaceManager 解析失败 · {e}")))?;
    let main = &sm.devices[SpaceManager::MAIN];
    let expected_per_chunk = bs * 8;
    let expected_chunks = block_count.div_ceil(expected_per_chunk);
    require(
        sm.header.oid == sb.space_manager_oid
            && sm.header.xid <= live_xid
            && sm.block_size == block_size
            && u64::from(sm.blocks_per_chunk) == expected_per_chunk
            && main.block_count == block_count
            && main.chunk_count == expected_chunks
            && sm.devices[1].block_count == 0,
        "APFS SpaceManager 几何参数与容器不符",
    )?;

    let mut protected = vec![
        (0u64, 1u64),
        (desc_base, desc_base + desc_blocks),
        (data_base, data_base + data_blocks),
    ];
    if sm.ip_block_count > 0 {
        require(
            add(sm.ip_base, sm.ip_block_count)? <= block_count,
            "APFS 内部池越界",
        )?;
        protected.push((sm.ip_base, sm.ip_base + sm.ip_block_count));
    }
    if sm.ip_bm_block_count > 0 {
        let bm_cnt = u64::from(sm.ip_bm_block_count);
        require(add(sm.ip_bm_base, bm_cnt)? <= block_count, "APFS 内部池位图越界")?;
        protected.push((sm.ip_bm_base, sm.ip_bm_base + bm_cnt));
    }
    if sb.keylocker.count > 0 && add(sb.keylocker.start, sb.keylocker.count)? <= block_count {
        protected.push((sb.keylocker.start, sb.keylocker.start + sb.keylocker.count));
    }
    if sb.media_keybag.count > 0
        && add(sb.media_keybag.start, sb.media_keybag.count)? <= block_count
    {
        protected.push((
            sb.media_keybag.start,
            sb.media_keybag.start + sb.media_keybag.count,
        ));
    }
    if sb.efi_jumpstart != 0 && sb.efi_jumpstart < block_count {
        protected.push((sb.efi_jumpstart, sb.efi_jumpstart + 1));
    }
    if sb.object_map_oid != 0 && sb.object_map_oid < block_count {
        protected.push((sb.object_map_oid, sb.object_map_oid + 1));
    }

    let addrs = sm
        .addresses(SpaceManager::MAIN, &sm_raw)
        .map_err(|e| invalid(format!("APFS SpaceManager 地址表解析失败 · {e}")))?;
    let mut cib_addrs = Vec::new();
    let mut seen_meta = HashSet::new();
    if main.cab_count != 0 {
        for cab_blk in addrs {
            check(s.stop)?;
            require(
                seen_meta.insert(cab_blk) && seen_meta.len() <= 65536,
                "APFS CAB 地址重复或过多",
            )?;
            let (hdr, raw) = read_verified_apfs_block(s, bs, block_count, cab_blk)?;
            require(
                hdr.kind() == kind::SPACE_MANAGER_CAB && hdr.xid <= live_xid,
                "APFS CAB 对象类型或事务 ID 异常",
            )?;
            protected.push((cab_blk, cab_blk + 1));
            let list = ChunkList::read_from(&raw)
                .map_err(|e| invalid(format!("APFS CAB 列表头无效 · {e}")))?;
            let listed = list
                .addresses(&raw)
                .map_err(|e| invalid(format!("APFS CAB 条目无效 · {e}")))?;
            cib_addrs.extend(listed);
        }
    } else {
        cib_addrs = addrs;
    }
    require(
        cib_addrs.len() == main.cib_count as usize,
        "APFS CIB 数量与 SpaceManager 记录不符",
    )?;

    let mut chunks = Vec::with_capacity(main.chunk_count as usize);
    let mut expected_addr = 0u64;
    let mut sum_free = 0u64;
    for cib_blk in cib_addrs {
        check(s.stop)?;
        require(
            seen_meta.insert(cib_blk) && seen_meta.len() <= 131_072,
            "APFS CIB 地址重复或过多",
        )?;
        let (hdr, raw) = read_verified_apfs_block(s, bs, block_count, cib_blk)?;
        require(
            hdr.kind() == kind::SPACE_MANAGER_CIB && hdr.xid <= live_xid,
            "APFS CIB 对象类型或事务 ID 异常",
        )?;
        protected.push((cib_blk, cib_blk + 1));
        let list = ChunkList::read_from(&raw)
            .map_err(|e| invalid(format!("APFS CIB 列表头无效 · {e}")))?;
        let items = list
            .chunks(&raw)
            .map_err(|e| invalid(format!("APFS CIB 分块条目无效 · {e}")))?;
        for ci in items {
            let cnt = u64::from(ci.block_count & CI_COUNT_MASK);
            let free = u64::from(ci.free_count & CI_COUNT_MASK);
            let remain = block_count.saturating_sub(expected_addr);
            let want = expected_per_chunk.min(remain);
            require(
                ci.address == expected_addr && cnt == want && free <= cnt && ci.xid <= live_xid,
                "APFS ChunkInfo 地址、块数或空闲计数异常",
            )?;
            if ci.bitmap != 0 {
                require(ci.bitmap < block_count, "APFS Chunk 位图块地址越界")?;
                protected.push((ci.bitmap, ci.bitmap + 1));
            }
            expected_addr += cnt;
            sum_free = add(sum_free, free)?;
            chunks.push(ci);
        }
    }
    require(
        expected_addr == block_count
            && chunks.len() as u64 == main.chunk_count
            && sum_free == main.free_count,
        "APFS Chunk 总块数或总空闲计数与 SpaceManager 不一致",
    )?;
    merge_block_ranges(&mut protected);
    Ok(ParsedSpaceManager {
        sb,
        sm,
        chunks,
        protected_blocks: protected,
    })
}

/// On-demand APFS SpaceManager block allocation oracle for deleted-file conflict scoring.
struct ApfsSpaceOracle {
    block_size: u64,
    block_count: u64,
    blocks_per_chunk: u64,
    chunks: Vec<ChunkInfo>,
    bitmap_cache: HashMap<usize, Vec<u8>>,
}

impl ApfsSpaceOracle {
    fn from_parsed(p: &ParsedSpaceManager) -> Self {
        Self {
            block_size: u64::from(p.sb.block_size),
            block_count: p.sb.block_count,
            blocks_per_chunk: u64::from(p.sm.blocks_per_chunk),
            chunks: p.chunks.clone(),
            bitmap_cache: HashMap::new(),
        }
    }

    fn is_allocated<R: Read + Seek>(&mut self, s: &mut Source<'_, R>, blk: u64) -> io::Result<bool> {
        if blk >= self.block_count {
            return Ok(true);
        }
        let cidx = (blk / self.blocks_per_chunk) as usize;
        let Some(ci) = self.chunks.get(cidx).copied() else {
            return Ok(true);
        };
        if ci.bitmap == 0 {
            return Ok(false);
        }
        if !self.bitmap_cache.contains_key(&cidx) {
            if self.bitmap_cache.len() >= 128 {
                self.bitmap_cache.clear();
            }
            let raw = read_apfs_block(s, self.block_size, self.block_count, ci.bitmap)?;
            self.bitmap_cache.insert(cidx, raw);
        }
        let bit = (blk - ci.address) as usize;
        let bm = &self.bitmap_cache[&cidx];
        Ok(bm
            .get(bit / 8)
            .is_none_or(|&byte| byte & (1u8 << (bit % 8)) != 0))
    }

    fn score_extents<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        extents: &[FileExtent],
        file_size: u64,
    ) -> io::Result<RecoveryHealth> {
        let bs = self.block_size;
        let mut total_blocks = 0u64;
        let mut conflicted = 0u64;
        let mut first_conflicted = false;
        let mut saw_first = false;
        for ext in extents {
            if ext.logical >= file_size || ext.physical_block == 0 || ext.length == 0 {
                continue;
            }
            let take = ext.length.min(file_size - ext.logical);
            let nblks = take.div_ceil(bs);
            for i in 0..nblks {
                check(s.stop)?;
                let alloc = self.is_allocated(s, ext.physical_block + i)?;
                if !saw_first {
                    first_conflicted = alloc;
                    saw_first = true;
                }
                if alloc {
                    conflicted += 1;
                }
                total_blocks += 1;
                if total_blocks >= 65536 {
                    break;
                }
            }
            if total_blocks >= 65536 {
                break;
            }
        }
        Ok(RecoveryHealth::from_conflicts(
            total_blocks,
            conflicted,
            first_conflicted,
            false,
            "块",
        ))
    }
}

/// Lookup virtual `oid` at transaction `<= max_xid` in an APFS physical ObjectMap B-tree.
fn omap_lookup<R: Read + Seek>(
    s: &mut Source<'_, R>,
    bs: u64,
    block_count: u64,
    tree_root_blk: u64,
    oid: u64,
    max_xid: u64,
) -> io::Result<Option<MapValue>> {
    let mut blk = tree_root_blk;
    let mut sizes = EntrySizes { key: 16, value: 16 };
    let mut depth = 0usize;
    let mut seen = HashSet::new();
    while depth < 16 && seen.insert(blk) {
        check(s.stop)?;
        let (hdr, raw) = read_verified_apfs_block(s, bs, block_count, blk)?;
        if !matches!(hdr.kind(), kind::BTREE_ROOT | kind::BTREE_NODE) {
            return Ok(None);
        }
        let node = ApfsBtreeNode::frame(&raw, sizes)
            .map_err(|e| invalid(format!("APFS Omap 节点格式无效 · {e}")))?;
        if depth == 0 {
            if let Some(info) = node.tree_info() {
                if info.key_size != 0 && info.value_size != 0 {
                    sizes = EntrySizes {
                        key: info.key_size,
                        value: info.value_size,
                    };
                }
            }
        }
        if node.header().is_leaf() {
            let mut best: Option<(u64, MapValue)> = None;
            for i in 0..node.len() {
                let Ok((k, Some(v))) = node.entry(i) else {
                    continue;
                };
                let Ok(mk) = MapKey::read_from(k) else {
                    continue;
                };
                if mk.oid == oid && mk.xid <= max_xid {
                    if let Ok(mv) = MapValue::read_from(v) {
                        if best.is_none_or(|(bx, _)| mk.xid >= bx) {
                            best = Some((mk.xid, mv));
                        }
                    }
                }
            }
            return Ok(best
                .map(|(_, mv)| mv)
                .filter(|mv| mv.flags & MAP_VALUE_DELETED == 0));
        } else {
            let mut chosen: Option<u64> = None;
            for i in 0..node.len() {
                let Ok((k, Some(v))) = node.entry(i) else {
                    continue;
                };
                let Ok(mk) = MapKey::read_from(k) else {
                    continue;
                };
                if (mk.oid, mk.xid) <= (oid, max_xid) {
                    if let Ok(next) = child_oid(v) {
                        chosen = Some(next);
                    }
                } else {
                    break;
                }
            }
            let Some(next) = chosen else {
                return Ok(None);
            };
            blk = next;
            depth += 1;
        }
    }
    Ok(None)
}

struct HistInode {
    val: InodeValue,
    size: u64,
    meta_abs: u64,
}
struct HistDrec {
    name: String,
    file_id: u64,
}

/// Walk an entire unencrypted historical APFS FS-tree via its historical ObjectMap.
#[allow(clippy::too_many_arguments)]
fn walk_hist_fstree<R: Read + Seek>(
    s: &mut Source<'_, R>,
    bs: u64,
    block_count: u64,
    omap_tree_blk: u64,
    root_oid: u64,
    max_xid: u64,
    inodes: &mut HashMap<u64, HistInode>,
    dirs: &mut HashMap<u64, Vec<HistDrec>>,
    extents: &mut HashMap<u64, Vec<FileExtent>>,
    symlinks: &mut HashMap<u64, Vec<u8>>,
    compressed: &mut HashSet<u64>,
) -> io::Result<()> {
    let Some(root_mv) = omap_lookup(s, bs, block_count, omap_tree_blk, root_oid, max_xid)? else {
        return Ok(());
    };
    let mut stack = vec![root_mv.address];
    let mut seen = HashSet::new();
    let mut visited_records = 0u64;
    let var_sizes = EntrySizes { key: 0, value: 0 };
    while let Some(blk) = stack.pop() {
        check(s.stop)?;
        if !seen.insert(blk) || seen.len() > 16384 {
            continue;
        }
        let Ok((hdr, raw)) = read_verified_apfs_block(s, bs, block_count, blk) else {
            continue;
        };
        if !matches!(hdr.kind(), kind::BTREE_ROOT | kind::BTREE_NODE)
            || hdr.subtype as u16 != kind::FS_TREE
        {
            continue;
        }
        let Ok(node) = ApfsBtreeNode::frame(&raw, var_sizes) else {
            continue;
        };
        let meta_abs = s.part.abs(mul(blk, bs)?, bs)?;
        if node.header().is_leaf() {
            for i in 0..node.len() {
                visited_records += 1;
                if visited_records > s.opt.max_records.min(500_000) {
                    return Ok(());
                }
                let Ok((k, Some(v))) = node.entry(i) else {
                    continue;
                };
                let Ok(kh) = KeyHeader::read_from(k) else {
                    continue;
                };
                match kh.kind {
                    record_kind::INODE => {
                        if let Ok(iv) = InodeValue::read_from(v) {
                            let mut size = iv.uncompressed_size;
                            if v.len() > InodeValue::SIZE {
                                if let Ok(fields) = extended_fields(&v[InodeValue::SIZE..]) {
                                    for f in fields {
                                        if f.kind == inode_field::DATA_STREAM {
                                            if let Ok(ds) = DataStream::read_from(f.data) {
                                                size = ds.size;
                                            }
                                        }
                                    }
                                }
                            }
                            inodes.insert(
                                kh.id,
                                HistInode {
                                    val: iv,
                                    size,
                                    meta_abs,
                                },
                            );
                        }
                    }
                    record_kind::DIR_ENTRY => {
                        if let (Ok(ek), Ok(ev)) = (EntryKey::read_from(k), EntryValue::read_from(v))
                        {
                            if let Some(name) = component(&String::from_utf8_lossy(ek.name)) {
                                dirs.entry(kh.id).or_default().push(HistDrec {
                                    name,
                                    file_id: ev.file_id,
                                });
                            }
                        }
                    }
                    record_kind::FILE_EXTENT => {
                        if let Ok(fe) = FileExtent::read_from(k, v) {
                            let list = extents.entry(kh.id).or_default();
                            if list.len() < 4096 {
                                list.push(fe);
                            }
                        }
                    }
                    record_kind::XATTR => {
                        if let (Ok(aname), Ok(xv)) = (xattr_name(k), XattrValue::read_from(v)) {
                            if aname == DECMPFS_XATTR {
                                compressed.insert(kh.id);
                            } else if aname == SYMLINK_XATTR
                                && (xv.flags & xattr_flags::EMBEDDED) != 0
                            {
                                symlinks.insert(kh.id, xv.data.to_vec());
                            }
                        }
                    }
                    _ => {}
                }
            }
        } else {
            for i in (0..node.len()).rev() {
                if let Ok((_, Some(v))) = node.entry(i) {
                    if let Ok(child_id) = child_oid(v) {
                        if let Ok(Some(cmv)) =
                            omap_lookup(s, bs, block_count, omap_tree_blk, child_id, max_xid)
                        {
                            stack.push(cmv.address);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

impl Identity {
    fn open<'a>(
        &self,
        len: u64,
        read: &'a mut ReadAt<'a>,
        snapshot: Option<&[u8]>,
    ) -> io::Result<Reader<Window<'a>>> {
        let mut opts = OpenOptions::new()
            .common(options(len))
            .volume(VolumeSelector::Slot(self.slot));
        if let Some(name) = snapshot {
            opts = opts.snapshot(name.to_vec());
        }
        let r = Reader::open_with(
            Window {
                len,
                pos: 0,
                read_at: read,
            },
            &opts,
        )
        .map_err(error)?;
        require(
            r.container().xid() == self.xid
                && r.container().superblock().uuid == self.container
                && r.volume().superblock.uuid == self.volume
                && r.volume().superblock.is_unencrypted(),
            "APFS 容器检查点或卷标识发生变化，需重新扫描",
        )?;
        Ok(r)
    }
}

impl Apfs {
    fn scan_historical_deleted<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        live_paths: &HashSet<String>,
        vol_prefixes: &HashMap<[u8; 16], String>,
    ) -> io::Result<()> {
        let bs = u64::from(self.block_size);
        let blk0 = match read_apfs_block(s, bs, self.block_count, 0) {
            Ok(b) => b,
            Err(_) => return Ok(()),
        };
        let Ok(b0_sb) = ContainerSuperblock::read_from(&blk0) else {
            return Ok(());
        };
        if b0_sb.checkpoint.desc_blocks & CHECKPOINT_AREA_IS_TREE != 0 {
            return Ok(());
        }
        let desc_blocks = u64::from(b0_sb.checkpoint.desc_blocks);
        let desc_base = b0_sb.checkpoint.desc_base;
        if desc_blocks == 0
            || desc_blocks > 4096
            || desc_base.saturating_add(desc_blocks) > self.block_count
        {
            return Ok(());
        }

        // Load live SpaceManager bitmap oracle (optional; falls back to Unknown health if unavailable).
        let mut oracle = load_space_manager(
            s,
            self.container_uuid,
            self.live_xid,
            self.block_size,
            self.block_count,
        )
        .ok()
        .map(|p| ApfsSpaceOracle::from_parsed(&p));

        // Collect all valid older container superblocks in the checkpoint descriptor ring.
        let mut hist_sbs: Vec<ContainerSuperblock> = Vec::new();
        let mut seen_xids = HashSet::new();
        for i in 0..desc_blocks {
            check(s.stop)?;
            let Ok((hdr, raw)) = read_verified_apfs_block(s, bs, self.block_count, desc_base + i)
            else {
                continue;
            };
            if hdr.kind() == kind::CONTAINER_SUPERBLOCK
                && hdr.xid < self.live_xid
                && seen_xids.insert(hdr.xid)
            {
                if let Ok(sb) = ContainerSuperblock::read_from(&raw) {
                    if sb.uuid == self.container_uuid
                        && sb.block_size == self.block_size
                        && sb.block_count == self.block_count
                    {
                        hist_sbs.push(sb);
                    }
                }
            }
        }
        // Newest historical checkpoint first so each deleted path recovers its freshest state.
        hist_sbs.sort_by_key(|sb| std::cmp::Reverse(sb.header.xid));

        let mut recovered_paths = HashSet::new();
        let mut found_any = 0usize;

        for old_sb in hist_sbs.into_iter().take(32) {
            check(s.stop)?;
            let old_xid = old_sb.header.xid;
            let Ok((omap_hdr, omap_raw)) =
                read_verified_apfs_block(s, bs, self.block_count, old_sb.object_map_oid)
            else {
                continue;
            };
            if omap_hdr.kind() != kind::OBJECT_MAP {
                continue;
            }
            let Ok(container_omap) = ObjectMap::read_from(&omap_raw) else {
                continue;
            };

            for &vol_oid in &old_sb.volume_oids {
                if vol_oid == 0 {
                    continue;
                }
                check(s.stop)?;
                let Ok(Some(vol_mv)) = omap_lookup(
                    s,
                    bs,
                    self.block_count,
                    container_omap.tree_oid,
                    vol_oid,
                    old_xid,
                ) else {
                    continue;
                };
                let Ok((vhdr, vraw)) =
                    read_verified_apfs_block(s, bs, self.block_count, vol_mv.address)
                else {
                    continue;
                };
                if vhdr.kind() != kind::VOLUME_SUPERBLOCK {
                    continue;
                }
                let Ok(vsb) = VolumeSuperblock::read_from(&vraw) else {
                    continue;
                };
                if !vsb.is_unencrypted() || diagnose_volume_boundary(&vsb).is_some() {
                    continue;
                }
                let Some(prefix) = vol_prefixes.get(&vsb.uuid) else {
                    continue;
                };
                let Ok((vomap_hdr, vomap_raw)) =
                    read_verified_apfs_block(s, bs, self.block_count, vsb.object_map_oid)
                else {
                    continue;
                };
                if vomap_hdr.kind() != kind::OBJECT_MAP {
                    continue;
                }
                let Ok(vol_omap) = ObjectMap::read_from(&vomap_raw) else {
                    continue;
                };

                let mut inodes = HashMap::new();
                let mut dirs = HashMap::new();
                let mut extents = HashMap::new();
                let mut symlinks = HashMap::new();
                let mut compressed = HashSet::new();
                if walk_hist_fstree(
                    s,
                    bs,
                    self.block_count,
                    vol_omap.tree_oid,
                    vsb.root_tree_oid,
                    old_xid,
                    &mut inodes,
                    &mut dirs,
                    &mut extents,
                    &mut symlinks,
                    &mut compressed,
                )
                .is_err()
                {
                    continue;
                }

                // BFS from root directory (CNID 2) to reconstruct original paths.
                let mut queue = VecDeque::from([(inode_number::ROOT, prefix.clone(), 0usize)]);
                let mut visited_dirs = HashSet::from([inode_number::ROOT]);
                while let Some((dir_id, base, depth)) = queue.pop_front() {
                    check(s.stop)?;
                    if depth >= s.opt.max_depth.min(512) {
                        continue;
                    }
                    let Some(children) = dirs.get(&dir_id) else {
                        continue;
                    };
                    for child in children {
                        check(s.stop)?;
                        let path = format!("{base}/{}", child.name);
                        let Some(inode) = inodes.get(&child.file_id) else {
                            continue;
                        };
                        let mode_kind = (inode.val.mode >> 12) & 0xF;
                        let is_dir = mode_kind == 4;
                        if is_dir && visited_dirs.insert(child.file_id) {
                            queue.push_back((child.file_id, path.clone(), depth + 1));
                        }
                        if live_paths.contains(&path) || !recovered_paths.insert(path.clone()) {
                            continue;
                        }
                        let is_file = mode_kind == 8;
                        let is_link = mode_kind == 10;
                        let size = if is_dir {
                            0
                        } else if is_link {
                            symlinks.get(&child.file_id).map_or(0, |v| v.len() as u64)
                        } else {
                            inode.size
                        };
                        let mut e = Entry::new(path, is_dir, true, size, Some(inode.meta_abs));
                        e.created = apfs_time(inode.val.create_time);
                        e.modified = apfs_time(inode.val.modify_time);
                        e.accessed = apfs_time(inode.val.access_time);
                        e.attributes = posix_mode(inode.val.mode);
                        e.annotate(format!("APFS 历史检查点 XID {old_xid} 已删除项"));

                        if is_dir {
                            e.set_recovery(RecoveryHealth::metadata_only(
                                "已删除目录（源自历史检查点）",
                            ));
                        } else if is_link {
                            if let Some(target) = symlinks.get(&child.file_id) {
                                let mut m = Map::new(1);
                                m.inline(target.clone())?;
                                e.set_data(m.finish(target.len() as u64)?);
                                e.set_recovery(RecoveryHealth::resident(
                                    "历史检查点内联符号链接",
                                ));
                            } else {
                                e.set_recovery(RecoveryHealth::metadata_only(
                                    "历史符号链接内容缺失",
                                ));
                            }
                        } else if is_file {
                            if compressed.contains(&child.file_id)
                                || (inode.val.bsd_flags & 0x20) != 0
                            {
                                e.annotate("历史压缩文件仅保留元数据");
                                e.set_recovery(RecoveryHealth::metadata_only(
                                    "APFS 历史检查点压缩文件暂仅展示元数据",
                                ));
                            } else if size == 0 {
                                let m = Map::new(1);
                                e.set_data(m.finish(0)?);
                                e.set_recovery(RecoveryHealth::resident("空文件（0 字节）"));
                            } else {
                                let stream_id = if inode.val.private_id != 0 {
                                    inode.val.private_id
                                } else {
                                    child.file_id
                                };
                                let mut exts = extents.get(&stream_id).cloned().unwrap_or_default();
                                exts.sort_by_key(|x| x.logical);
                                let mut map = Map::new(s.opt.max_fragments);
                                let mut valid = !exts.is_empty();
                                for ext in &exts {
                                    if ext.logical >= size {
                                        break;
                                    }
                                    if ext.logical < map.mapped {
                                        valid = false;
                                        break;
                                    }
                                    if map.pad_to(ext.logical).is_err() {
                                        valid = false;
                                        break;
                                    }
                                    let take = ext.length.min(size - ext.logical);
                                    if ext.physical_block == 0 {
                                        if map.zero(take).is_err() {
                                            valid = false;
                                            break;
                                        }
                                    } else {
                                        let nblks = take.div_ceil(bs);
                                        if ext.physical_block.saturating_add(nblks)
                                            > self.block_count
                                        {
                                            valid = false;
                                            break;
                                        }
                                        let off = match mul(ext.physical_block, bs) {
                                            Ok(v) => v,
                                            Err(_) => {
                                                valid = false;
                                                break;
                                            }
                                        };
                                        if map.disk(s.part, off, take).is_err() {
                                            valid = false;
                                            break;
                                        }
                                    }
                                }
                                if valid && map.mapped < size {
                                    if map.pad_to(size).is_err() {
                                        valid = false;
                                    }
                                }
                                if valid {
                                    if let Ok(finished) = map.finish(size) {
                                        let health = match oracle.as_mut() {
                                            Some(o) => o
                                                .score_extents(s, &exts, size)
                                                .unwrap_or_else(|_| {
                                                    RecoveryHealth::unknown(
                                                        "SpaceManager 位图核查异常",
                                                    )
                                                }),
                                            None => RecoveryHealth::unknown(
                                                "无法读取 SpaceManager 位图，覆盖风险未知",
                                            ),
                                        };
                                        let attach = health.conflicted_units == 0
                                            || s.opt.allow_overwritten;
                                        if health.conflicted_units > 0 && !health.reason.is_empty()
                                        {
                                            e.annotate(&health.reason);
                                        }
                                        e.set_recovery(health);
                                        if attach {
                                            e.set_data(finished);
                                        }
                                    } else {
                                        e.set_recovery(RecoveryHealth::metadata_only(
                                            "历史数据区段映射异常",
                                        ));
                                    }
                                } else {
                                    e.set_recovery(RecoveryHealth::metadata_only(
                                        "历史检查点未找到完整物理区段",
                                    ));
                                }
                            }
                        } else {
                            e.set_recovery(RecoveryHealth::metadata_only("特殊文件仅显示元数据"));
                        }
                        s.push(e)?;
                        found_any += 1;
                    }
                }
            }
        }
        if found_any > 0 {
            s.detail("历史检查点找回已删除项", found_any);
        }
        Ok(())
    }

    pub fn scan<R: Read + Seek>(&self, s: &mut Source<'_, R>) -> io::Result<()> {
        if self.volumes.is_empty() {
            return Err(unsupported("APFS 容器内没有可读取的卷头"));
        }
        let mut scanned = 0;
        let mut vol_prefixes = HashMap::new();
        for v in &self.volumes {
            check(s.stop)?;
            if let Some(reason) = &v.reason {
                s.truncate(format!("{} · {reason}", v.name));
                continue;
            }
            let prefix = if self.multi {
                let path = format!("/[{}] {}", v.key.slot, v.name);
                let mut e = Entry::new(path.clone(), true, false, 0, None);
                e.annotate("APFS 容器内的卷");
                s.push(e)?;
                path
            } else {
                String::new()
            };
            vol_prefixes.insert(v.key.volume, prefix.clone());
            if let Err(e) = v.scan(s, &prefix) {
                if !self.multi {
                    return Err(e);
                }
                s.skip(&v.name, e)?;
            } else {
                scanned += 1;
            }
        }
        if scanned == 0 {
            return Err(unsupported(format!(
                "APFS 容器中没有可浏览的未加密卷 · {}",
                s.catalog.warnings.join("，")
            )));
        }
        if s.opt.include_deleted {
            let live_paths: HashSet<String> = s
                .catalog
                .entries
                .iter()
                .filter(|e| !e.deleted)
                .map(|e| e.path.clone())
                .collect();
            if let Err(e) = self.scan_historical_deleted(s, &live_paths, &vol_prefixes) {
                if e.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(e);
                }
                s.warn(format!("APFS 历史检查点删除扫描部分跳过 · {e}"));
            }
        }
        Ok(())
    }

    pub(super) fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        if self.unreadable_count > 0 || self.volumes.iter().any(|v| v.reason.is_some()) {
            a.warn("APFS 容器含加密、密封或不可读卷，为保证安全完整保留容器");
            return Ok(());
        }
        let parsed = match load_space_manager(
            s,
            self.container_uuid,
            self.live_xid,
            self.block_size,
            self.block_count,
        ) {
            Ok(p) => p,
            Err(e) => {
                if e.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(e);
                }
                a.warn(format!(
                    "APFS SpaceManager 解析或校验未通过，保守完整保留容器 · {e}"
                ));
                return Ok(());
            }
        };
        let bs = u64::from(parsed.sb.block_size);
        let total_chunks = parsed.chunks.len() as u64;

        // Protect all container metadata, checkpoint areas, internal pool, CAB/CIB, and bitmap blocks.
        for &(start_blk, end_blk) in &parsed.protected_blocks {
            let off = mul(start_blk, bs)?;
            let len = mul(end_blk - start_blk, bs)?;
            a.protect(s.part.abs(off, len)?, len)?;
        }

        // First validate every chunk bitmap's free bit count before advertising any free ranges.
        let mut bitmaps: Vec<Option<Vec<u8>>> = Vec::with_capacity(parsed.chunks.len());
        let mut verified_free = 0u64;
        for (idx, ci) in parsed.chunks.iter().enumerate() {
            check(s.stop)?;
            a.progress(idx as u64, total_chunks * 2);
            let cnt = u64::from(ci.block_count & CI_COUNT_MASK);
            let rec_free = u64::from(ci.free_count & CI_COUNT_MASK);
            if ci.bitmap == 0 {
                if rec_free != cnt {
                    a.warn("APFS 空分块空闲计数不一致，保守完整保留容器");
                    return Ok(());
                }
                verified_free += cnt;
                bitmaps.push(None);
            } else {
                let raw = match read_apfs_block(s, bs, parsed.sb.block_count, ci.bitmap) {
                    Ok(v) => v,
                    Err(e) => {
                        if e.kind() == io::ErrorKind::Interrupted || s.stopped {
                            return Err(e);
                        }
                        a.warn(format!("APFS 分块位图读取失败，保守完整保留容器 · {e}"));
                        return Ok(());
                    }
                };
                let mut used = 0u64;
                let full_bytes = (cnt / 8) as usize;
                for &byte in &raw[..full_bytes] {
                    used += u64::from(byte.count_ones());
                }
                let rem = (cnt % 8) as usize;
                if rem > 0 {
                    let mask = (1u8 << rem) - 1;
                    used += u64::from((raw[full_bytes] & mask).count_ones());
                }
                let actual_free = cnt.saturating_sub(used);
                if actual_free != rec_free {
                    a.warn(format!(
                        "APFS 分块 #{idx} 位图空闲块数（{actual_free}）与 ChunkInfo（{rec_free}）不符，保守完整保留容器"
                    ));
                    return Ok(());
                }
                verified_free += actual_free;
                bitmaps.push(Some(raw));
            }
        }
        if verified_free != parsed.sm.devices[SpaceManager::MAIN].free_count {
            a.warn("APFS SpaceManager 总空闲块数与位图累计不符，保守完整保留容器");
            return Ok(());
        }

        // Emit free ranges chunk-by-chunk while forcing every protected block bit to 1 (occupied).
        let mut p_idx = 0usize;
        let protected = &parsed.protected_blocks;
        for (idx, (ci, maybe_bm)) in parsed.chunks.iter().zip(bitmaps.into_iter()).enumerate() {
            check(s.stop)?;
            a.progress(total_chunks + idx as u64, total_chunks * 2);
            let cnt = u64::from(ci.block_count & CI_COUNT_MASK);
            let chunk_start = ci.address;
            let chunk_end = chunk_start + cnt;

            while p_idx < protected.len() && protected[p_idx].1 <= chunk_start {
                p_idx += 1;
            }
            let has_protected = p_idx < protected.len() && protected[p_idx].0 < chunk_end;

            if maybe_bm.is_none() && !has_protected {
                a.free(mul(chunk_start, bs)?, mul(cnt, bs)?)?;
            } else {
                let mut bm = maybe_bm.unwrap_or_else(|| vec![0u8; cnt.div_ceil(8) as usize]);
                let mut j = p_idx;
                while j < protected.len() && protected[j].0 < chunk_end {
                    let lo = protected[j].0.max(chunk_start) - chunk_start;
                    let hi = protected[j].1.min(chunk_end) - chunk_start;
                    for bit in lo..hi {
                        bm[(bit / 8) as usize] |= 1u8 << (bit % 8);
                    }
                    j += 1;
                }
                a.bits(&bm, cnt, mul(chunk_start, bs)?, bs)?;
            }
        }
        a.progress(total_chunks * 2, total_chunks * 2);
        Ok(())
    }
}

impl Volume {
    #[allow(clippy::too_many_arguments)]
    fn walk_reader<R: Read + Seek>(
        &self,
        part: Part,
        stop: &AtomicBool,
        reader: &mut Reader<Window<'_>>,
        source: &RefCell<&mut Source<'_, R>>,
        prefix: &str,
        snapshot: Option<(Vec<u8>, u64)>,
        base_depth: usize,
    ) -> io::Result<()> {
        let root = reader.root().map_err(error)?;
        let mut dirs = HashSet::from([root.inode]);
        let mut queue = VecDeque::from([(root, None::<usize>, base_depth)]);
        while let Some((dir, index, depth)) = queue.pop_front() {
            check(stop)?;
            let base = index.map_or_else(
                || prefix.to_string(),
                |i| source.borrow().catalog.entries[i].path.clone(),
            );
            let children = match reader.read_dir(&dir).map_err(error) {
                Ok(list) => list,
                Err(e) if index.is_none() && snapshot.is_none() => return Err(e),
                Err(e) => {
                    source.borrow_mut().skip(&base, e)?;
                    continue;
                }
            };
            for slot in children {
                check(stop)?;
                if !source.borrow_mut().depth(depth + 1) {
                    break;
                }
                let Some(name) = component(&String::from_utf8_lossy(&slot.name)) else {
                    continue;
                };
                let path = format!("{base}/{name}");
                let node = match reader.inode(slot.file_id).map_err(error) {
                    Ok(node) => node,
                    Err(e) => {
                        source.borrow_mut().skip(&path, e)?;
                        continue;
                    }
                };
                let is_dir = node.is_dir();
                let size = if is_dir { 0 } else { node.size() };
                let mut e = Entry::new(path.clone(), is_dir, false, size, None);
                e.modified = utc(node.modify_time().secs);
                e.created = utc(node.birth_time().secs);
                e.accessed = utc(node.access_time().secs);
                e.attributes = posix_mode(node.value.mode);
                if snapshot.is_some() {
                    e.annotate("APFS 历史快照文件");
                }
                if is_dir {
                    if dirs.insert(node.inode) {
                        queue.push_back((
                            node.clone(),
                            Some(source.borrow().catalog.entries.len()),
                            depth + 1,
                        ));
                    } else {
                        source.borrow_mut().truncate("APFS 目录引用重复或形成环路");
                    }
                } else if node.is_symlink() {
                    e.annotate("符号链接，仅导出链接文本");
                    match reader.link_target(&node).map_err(error) {
                        Ok(bytes) => {
                            require(bytes.len() <= 1 << 20, "APFS 符号链接过长")?;
                            let mut m = Map::new(1);
                            e.size = bytes.len() as u64;
                            m.inline(bytes)?;
                            e.set_data(m.finish(e.size)?);
                        }
                        Err(err) => {
                            e.annotate(err.to_string());
                            source.borrow_mut().skip(&e.path, err)?;
                        }
                    }
                } else if node.is_file() {
                    if node.links() > 1 {
                        e.annotate(format!("硬链接 ({})", node.links()));
                    }
                    if node.value.internal_flags & INTERNAL_EVER_CLONED != 0
                        || (node.value.private_id != 0 && node.value.private_id != node.inode)
                    {
                        e.annotate("APFS 写时复制克隆文件 (Clone)");
                    }
                    if let Some(stream) = node.stream {
                        if stream.size > 0 && stream.allocated < stream.size {
                            e.annotate("APFS 稀疏区段");
                        }
                    }
                    if let Some(Err(fault)) = &node.compression {
                        e.annotate(format!("系统压缩文件仅显示元数据 · {fault}"));
                    } else {
                        if let Some(Ok(comp)) = &node.compression {
                            e.annotate(format!(
                                "APFS {} (method={})",
                                compression_label(comp.method),
                                comp.method
                            ));
                        } else if node.is_compressed() {
                            e.annotate("APFS 系统压缩文件");
                        }
                        e.decoded = Some(Arc::new(decoded::Stored::Apfs(Locator {
                            part,
                            key: self.key,
                            snapshot: snapshot.clone(),
                            inode: node.inode,
                            size,
                        })));
                    }
                } else {
                    e.annotate("特殊文件，仅显示元数据");
                }

                // Expose non-internal extended attributes as inline streams when requested.
                let mut xattr_entries = Vec::new();
                if source.borrow().opt.include_streams {
                    match reader.xattrs(&node) {
                        Ok(attrs) => {
                            let user_attrs: Vec<_> = attrs
                                .into_iter()
                                .filter(|a| {
                                    a.name.as_slice() != DECMPFS_XATTR
                                        && a.name.as_slice() != SYMLINK_XATTR
                                        && a.name.as_slice() != RESOURCE_FORK_XATTR
                                })
                                .collect();
                            if !user_attrs.is_empty() {
                                e.annotate(format!("扩展属性 {} 项", user_attrs.len()));
                                for attr in user_attrs {
                                    let Some(aname) =
                                        component(&String::from_utf8_lossy(&attr.name))
                                    else {
                                        continue;
                                    };
                                    let mut xe = Entry::new(
                                        format!("{path}:xattr.{aname}"),
                                        false,
                                        false,
                                        attr.value.len() as u64,
                                        None,
                                    );
                                    xe.modified = e.modified.clone();
                                    xe.created = e.created.clone();
                                    xe.accessed = e.accessed.clone();
                                    xe.annotate("APFS 扩展属性 (xattr)");
                                    let mut map = Map::new(1);
                                    map.inline(attr.value)?;
                                    xe.set_data(map.finish(xe.size)?);
                                    xattr_entries.push(xe);
                                }
                            }
                        }
                        Err(err) => {
                            source
                                .borrow_mut()
                                .skip(&format!("{path} 扩展属性"), error(err))?;
                        }
                    }
                }
                let mut s = source.borrow_mut();
                s.push(e)?;
                for xe in xattr_entries {
                    s.push(xe)?;
                }
            }
        }
        Ok(())
    }

    fn scan<R: Read + Seek>(&self, s: &mut Source<'_, R>, prefix: &str) -> io::Result<()> {
        let part = s.part;
        let stop = s.stop;
        let source = RefCell::new(s);
        let snapshots: Vec<ApfsSnapshot>;
        {
            let mut read = |off: u64, dst: &mut [u8]| {
                let mut s = source.borrow_mut();
                s.tick(dst.len() as u64)?;
                read_exact_at(s.r, part.abs(off, dst.len() as u64)?, dst, stop)
            };
            let result = (|| {
                let mut reader = self.key.open(part.len, &mut read, None)?;
                self.walk_reader(
                    part,
                    stop,
                    &mut reader,
                    &source,
                    prefix,
                    None,
                    usize::from(!prefix.is_empty()),
                )?;
                let snaps = reader.snapshots().map_err(error)?;
                Ok::<Vec<ApfsSnapshot>, io::Error>(snaps)
            })();
            check(stop)?;
            snapshots = result?;
        }

        if !snapshots.is_empty() {
            source.borrow_mut().detail(
                &format!("卷 {} 历史快照数", self.key.slot),
                snapshots.len(),
            );
        }
        for snap in snapshots {
            check(stop)?;
            let snap_name = component(&String::from_utf8_lossy(&snap.name))
                .unwrap_or_else(|| format!("xid-{}", snap.xid));
            let created = utc(snap.created.secs);
            source.borrow_mut().detail(
                &format!("快照 · {snap_name}"),
                format!("XID {} · 创建 {created}", snap.xid),
            );
            let snap_path = format!("{prefix}/[快照] {snap_name}");
            let mut dir_entry = Entry::new(snap_path.clone(), true, false, 0, None);
            dir_entry.created = created.clone();
            dir_entry.modified = created;
            if snap.flags & 0x3 != 0 {
                dir_entry.annotate(format!(
                    "APFS 快照不可读（flags={:#x}，无数据或合并中）",
                    snap.flags
                ));
                source.borrow_mut().push(dir_entry)?;
                continue;
            }
            dir_entry.annotate(format!("APFS 只读历史快照 (XID {})", snap.xid));
            source.borrow_mut().push(dir_entry)?;

            let mut read = |off: u64, dst: &mut [u8]| {
                let mut s = source.borrow_mut();
                s.tick(dst.len() as u64)?;
                read_exact_at(s.r, part.abs(off, dst.len() as u64)?, dst, stop)
            };
            let snap_res = (|| {
                let mut snap_reader = self.key.open(part.len, &mut read, Some(&snap.name))?;
                self.walk_reader(
                    part,
                    stop,
                    &mut snap_reader,
                    &source,
                    &snap_path,
                    Some((snap.name.clone(), snap.xid)),
                    usize::from(!prefix.is_empty()) + 1,
                )
            })();
            check(stop)?;
            if let Err(err) = snap_res {
                source.borrow_mut().skip(&snap_path, err)?;
            }
        }
        Ok(())
    }
}

impl Locator {
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn copy<R: Read + Seek, W: Write, F: FnMut(u64, u64)>(
        &self,
        r: &mut R,
        out: &mut W,
        start: u64,
        n: u64,
        stop: &AtomicBool,
        notify: F,
    ) -> io::Result<u64> {
        require(add(start, n)? <= self.size, "APFS 读取范围超过文件长度")?;
        check(stop)?;
        let mut read = |off: u64, dst: &mut [u8]| {
            read_exact_at(r, self.part.abs(off, dst.len() as u64)?, dst, stop)
        };
        let result = (|| {
            let snap_name = self.snapshot.as_ref().map(|(name, _)| name.as_slice());
            let mut reader = self.key.open(self.part.len, &mut read, snap_name)?;
            if let Some((_, expected_xid)) = &self.snapshot {
                let actual = reader.snapshot().map(|s| s.xid);
                require(
                    actual == Some(*expected_xid),
                    "APFS 快照事务 ID 发生变化，请重新扫描",
                )?;
            }
            let node = reader.inode(self.inode).map_err(error)?;
            require(
                node.is_file() && node.size() == self.size,
                "APFS 文件已变化，请重新扫描",
            )?;
            decoded::stream(out, start, n, stop, notify, |pos, dst| {
                reader.read_into(&node, pos, dst).map_err(error)
            })
        })();
        check(stop)?;
        result
    }
}
