//! Single-device Btrfs. Preserve checksummed extent decoding by reopening the
//! verified subvolume/inode for preview or a whole streaming export.
use super::decoded::{ReadAt, Window};
use super::*;
use ferrosys::btrfs::{
    ondisk::{
        for_each_packed, objectid, BlockGroupFlags, ChecksumType, Compression, DirItem, DiskKey,
        ExtentFlags, ExtentItem, ExtentKind, FileExtentItem, Header as BtrfsHeader, InodeExtref,
        InodeItem, InodeRef, Item as BtrfsItem, ItemType, RootBackup, RootItem, SuperFlags,
        BACKUP_ROOTS_OFFSET, MIRRORS, NUM_BACKUP_ROOTS, SUPER_INFO_SIZE,
    },
    ChunkMap, Node, ReadError, Reader, Subvolume, TreeRoot, Volume,
};
use std::cell::RefCell;

#[derive(Debug, Clone, Copy)]
pub(super) struct Btrfs {
    id: [u8; 16],
    generation: u64,
    sector: u32,
    node: u32,
}

#[derive(Debug, Clone)]
pub(super) struct Locator {
    part: Part,
    volume: Btrfs,
    tree: u64,
    inode: u64,
    generation: u64,
    transaction: u64,
    size: u64,
}

pub(super) fn open<R: Read + Seek>(s: &mut Source<'_, R>) -> io::Result<(Btrfs, VolumeInfo)> {
    let b = s.read(65536, 4096)?;
    require(
        &b[64..72] == b"_BHRfS_M" && le64(&b, 48) == 65536,
        "Btrfs 主超级块位置异常",
    )?;
    let checksum = match le16(&b, 196) {
        0 => {
            require(
                !crc(!0, &b[32..]) == le32(&b, 0),
                "Btrfs 主超级块 CRC32C 校验失败",
            )?;
            "CRC32C"
        }
        1 => "xxHash64",
        2 => "SHA-256",
        3 => "BLAKE2b-256",
        _ => return Err(unsupported("未支持的 Btrfs 校验类型")),
    };
    if le64(&b, 136) != 1 {
        return Err(unsupported("仅支持单设备 Btrfs 卷"));
    }
    let bytes = le64(&b, 112);
    let used = le64(&b, 120);
    let sector = le32(&b, 144);
    let node = le32(&b, 148);
    require(
        bytes >= 65536 + 4096
            && used <= bytes
            && sector.is_power_of_two()
            && (4096..=65536).contains(&sector)
            && node.is_power_of_two()
            && (sector..=65536).contains(&node),
        "Btrfs 卷长度或树节点大小无效",
    )?;
    s.part = s.part.within(bytes)?;
    let fs = Btrfs {
        id: b[32..48].try_into().unwrap(),
        generation: le64(&b, 72),
        sector,
        node,
    };
    let info = VolumeInfo {
        fs: "Btrfs".into(),
        label: utf8(&b[299..555]),
        bytes,
        block_size: sector,
        details: vec![
            ("UUID".into(), uuid(&fs.id)),
            ("设备数".into(), "1".into()),
            ("事务代数".into(), fs.generation.to_string()),
            ("树节点字节".into(), node.to_string()),
            ("校验类型".into(), checksum.into()),
            ("超级块已用字节".into(), used.to_string()),
            ("读写边界".into(), "只读（多子卷、zlib/lzo/zstd 压缩、稀疏、xattr 与已用块识别）".into()),
        ],
    };
    Ok((fs, info))
}

fn error(e: ReadError) -> io::Error {
    invalid(format!("Btrfs 读取或一致性校验失败 · {e}"))
}

#[derive(Default)]
struct ExtentSummary {
    zlib: bool,
    lzo: bool,
    zstd: bool,
    sparse: bool,
    inline_only: bool,
    extent_count: usize,
}

impl ExtentSummary {
    fn annotate(&self, e: &mut Entry) {
        let mut algos = Vec::new();
        if self.zlib {
            algos.push("zlib");
        }
        if self.lzo {
            algos.push("lzo");
        }
        if self.zstd {
            algos.push("zstd");
        }
        if !algos.is_empty() {
            e.annotate(format!("压缩区段 ({})", algos.join("/")));
        }
        if self.sparse {
            e.annotate("含稀疏或预分配空洞");
        } else if self.inline_only {
            e.annotate("内联区段");
        }
    }
}

fn summarize_extents<R: Read + Seek>(
    reader: &mut Reader<R>,
    roots: &HashMap<u64, TreeRoot>,
    node: &Node,
) -> Option<ExtentSummary> {
    let &root = roots.get(&node.tree)?;
    let mut summary = ExtentSummary::default();
    let mut covered = 0u64;
    let mut saw_regular = false;
    let mut saw_inline = false;
    let start = DiskKey::new(node.inode, ItemType::EXTENT_DATA, 0);
    let mut tree = reader.volume_mut().tree(root);
    let res = tree.for_each_item_from(start, |key, data| {
        if key.objectid != node.inode || key.kind != ItemType::EXTENT_DATA {
            return false;
        }
        if summary.extent_count >= 4096 {
            return false;
        }
        summary.extent_count += 1;
        if let Ok(ext) = FileExtentItem::read_from(data) {
            match ext.compression {
                Compression::Zlib => summary.zlib = true,
                Compression::Lzo => summary.lzo = true,
                Compression::Zstd => summary.zstd = true,
                _ => {}
            }
            if key.offset > covered {
                summary.sparse = true;
            }
            match ext.kind {
                ExtentKind::Inline => {
                    saw_inline = true;
                    covered = covered.max(key.offset.saturating_add(ext.ram_bytes));
                }
                ExtentKind::Prealloc => {
                    saw_regular = true;
                    summary.sparse = true;
                    covered = covered.max(key.offset.saturating_add(ext.num_bytes));
                }
                ExtentKind::Regular => {
                    saw_regular = true;
                    if ext.disk_bytenr == 0 {
                        summary.sparse = true;
                    }
                    covered = covered.max(key.offset.saturating_add(ext.num_bytes));
                }
                _ => {
                    saw_regular = true;
                }
            }
        }
        true
    });
    if res.is_err() {
        return None;
    }
    if node.item.size > 0 && covered < node.item.size {
        summary.sparse = true;
    }
    if saw_inline && !saw_regular {
        summary.inline_only = true;
    }
    Some(summary)
}

fn push_xattrs<R: Read + Seek>(
    reader: &mut Reader<Window<'_>>,
    source: &RefCell<&mut Source<'_, R>>,
    node: &Node,
    parent_entry: &mut Entry,
    path: &str,
) -> io::Result<()> {
    let want_streams = source.borrow().opt.include_streams;
    if !want_streams {
        return Ok(());
    }
    let attrs = match reader.xattrs(node) {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => return Ok(()),
        Err(e) => {
            source.borrow_mut().skip(path, error(e))?;
            return Ok(());
        }
    };
    parent_entry.annotate(format!("扩展属性 {} 项", attrs.len()));
    let modified = parent_entry.modified.clone();
    let created = parent_entry.created.clone();
    let accessed = parent_entry.accessed.clone();
    let mut xattr_entries = Vec::with_capacity(attrs.len());
    for attr in attrs {
        let Some(name) = component(&String::from_utf8_lossy(&attr.name)) else {
            continue;
        };
        let mut xe = Entry::new(
            format!("{path}:xattr.{name}"),
            false,
            false,
            attr.value.len() as u64,
            None,
        );
        xe.modified = modified.clone();
        xe.created = created.clone();
        xe.accessed = accessed.clone();
        xe.annotate("Btrfs 扩展属性 (xattr)");
        let mut map = Map::new(1);
        map.inline(attr.value)?;
        xe.set_data(map.finish(xe.size)?);
        xattr_entries.push(xe);
    }
    let mut s = source.borrow_mut();
    for xe in xattr_entries {
        s.push(xe)?;
    }
    Ok(())
}

fn merge_ranges(ranges: &mut Vec<(u64, u64)>) {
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

fn map_logical_to_physical(
    chunks: &ChunkMap,
    mut logical: u64,
    mut len: u64,
    part_len: u64,
    out: &mut Vec<(u64, u64)>,
) -> bool {
    while len > 0 {
        let Some(chunk) = chunks.chunk_at(logical) else {
            return false;
        };
        let within = logical - chunk.logical;
        let avail = chunk.length.saturating_sub(within);
        if avail == 0 {
            return false;
        }
        let take = len.min(avail);
        if chunk.copies.is_empty() {
            return false;
        }
        for &copy_base in &chunk.copies {
            let Some(phys_start) = copy_base.checked_add(within) else {
                return false;
            };
            let Some(phys_end) = phys_start.checked_add(take) else {
                return false;
            };
            if phys_end > part_len {
                return false;
            }
            out.push((phys_start, phys_end));
        }
        logical += take;
        len -= take;
    }
    true
}

impl Btrfs {
    fn reader<'a>(&self, len: u64, read: &'a mut ReadAt<'a>) -> io::Result<Reader<Window<'a>>> {
        let reader = Reader::open_with(
            Window {
                len,
                pos: 0,
                read_at: read,
            },
            &ferrosys::btrfs::OpenOptions::new().len(len),
        )
        .map_err(error)?;
        let sb = reader.volume().superblock();
        require(
            sb.fsid == self.id && sb.generation == self.generation,
            "Btrfs 卷或事务代数与目录快照不一致",
        )?;
        Ok(reader)
    }

    fn volume<'a>(&self, len: u64, read: &'a mut ReadAt<'a>) -> io::Result<Volume<Window<'a>>> {
        let vol = Volume::open_with(
            Window {
                len,
                pos: 0,
                read_at: read,
            },
            ferrosys::btrfs::OpenOptions::new().len(len),
        )
        .map_err(error)?;
        let sb = vol.superblock();
        require(
            sb.fsid == self.id && sb.generation == self.generation,
            "Btrfs 卷或事务代数与目录快照不一致",
        )?;
        Ok(vol)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_subtree<R: Read + Seek>(
        &self,
        part: Part,
        stop: &AtomicBool,
        reader: &mut Reader<Window<'_>>,
        source: &RefCell<&mut Source<'_, R>>,
        subvol_roots: &HashMap<u64, TreeRoot>,
        subvol_meta: &HashMap<u64, Subvolume>,
        start_node: Node,
        start_prefix: String,
        start_depth: usize,
        dirs: &mut HashSet<(u64, u64)>,
        visited_trees: &mut HashSet<u64>,
        live_inodes: &mut HashSet<(u64, u64)>,
        live_dir_paths: &mut HashMap<(u64, u64), String>,
    ) -> io::Result<()> {
        visited_trees.insert(start_node.tree);
        live_inodes.insert((start_node.tree, start_node.inode));
        live_dir_paths.insert((start_node.tree, start_node.inode), start_prefix.clone());
        let mut queue = VecDeque::from([(start_node, None::<usize>, start_prefix, start_depth)]);
        while let Some((parent, idx, fallback_base, depth)) = queue.pop_front() {
            check(stop)?;
            let base = idx.map_or(fallback_base, |i| {
                source.borrow().catalog.entries[i].path.clone()
            });
            let children = match reader.read_dir(&parent).map_err(error) {
                Ok(items) => items,
                Err(e) if idx.is_none() && base.is_empty() => return Err(e),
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
                let node = match reader.step(&parent, &slot).map_err(error) {
                    Ok(n) => n,
                    Err(e) => {
                        source.borrow_mut().skip(&path, e)?;
                        continue;
                    }
                };
                visited_trees.insert(node.tree);
                live_inodes.insert((node.tree, node.inode));
                let is_dir = node.is_dir();
                if is_dir {
                    live_dir_paths.insert((node.tree, node.inode), path.clone());
                }
                let size = if is_dir { 0 } else { node.item.size };
                let mut e = Entry::new(path.clone(), is_dir, false, size, None);
                e.modified = utc(node.item.mtime.secs);
                if node.item.otime.secs != 0 || node.item.otime.nanos != 0 {
                    e.created = utc(node.item.otime.secs);
                }
                e.accessed = utc(node.item.atime.secs);
                e.attributes = posix_mode(node.item.mode as u16);

                if is_dir {
                    if node.tree != parent.tree {
                        let ro = subvol_meta
                            .get(&node.tree)
                            .is_some_and(|sv| sv.read_only);
                        e.annotate(if ro {
                            format!("只读快照子卷 ID {}", node.tree)
                        } else {
                            format!("子卷 ID {}", node.tree)
                        });
                    }
                    if node.stub {
                        e.annotate("快照中的嵌套子卷占位目录");
                    } else if dirs.insert((node.tree, node.inode)) {
                        let next_idx = source.borrow().catalog.entries.len();
                        queue.push_back((node, Some(next_idx), String::new(), depth + 1));
                    } else {
                        source.borrow_mut().truncate("Btrfs 子目录或子卷引用重复");
                    }
                } else if node.is_file() {
                    if node.item.nlink > 1 {
                        e.annotate(format!("硬链接 ({})", node.item.nlink));
                    }
                    if let Some(summary) = summarize_extents(reader, subvol_roots, &node) {
                        summary.annotate(&mut e);
                    }
                    e.decoded = Some(Arc::new(decoded::Stored::Btrfs(Locator {
                        part,
                        volume: *self,
                        tree: node.tree,
                        inode: node.inode,
                        generation: node.item.generation,
                        transaction: node.item.transid,
                        size,
                    })));
                } else if node.is_symlink() {
                    e.annotate("符号链接，仅导出链接文本");
                    if let Ok(target) = reader.link_target(&node) {
                        let target_text = String::from_utf8_lossy(&target);
                        if !target_text.is_empty() && target_text.len() <= 256 {
                            e.annotate(format!("目标 -> {target_text}"));
                        }
                    }
                    e.decoded = Some(Arc::new(decoded::Stored::Btrfs(Locator {
                        part,
                        volume: *self,
                        tree: node.tree,
                        inode: node.inode,
                        generation: node.item.generation,
                        transaction: node.item.transid,
                        size,
                    })));
                } else {
                    e.annotate("特殊文件，仅显示元数据");
                }

                // Collect xattrs on regular files, symlinks, and non-stub directories.
                let mut pending_xattrs = Vec::new();
                if !node.stub && source.borrow().opt.include_streams {
                    match reader.xattrs(&node) {
                        Ok(attrs) if !attrs.is_empty() => {
                            e.annotate(format!("扩展属性 {} 项", attrs.len()));
                            for attr in attrs {
                                let Some(aname) = component(&String::from_utf8_lossy(&attr.name))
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
                                xe.annotate("Btrfs 扩展属性 (xattr)");
                                let mut map = Map::new(1);
                                map.inline(attr.value)?;
                                xe.set_data(map.finish(xe.size)?);
                                pending_xattrs.push(xe);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            source.borrow_mut().skip(&path, error(err))?;
                        }
                    }
                }
                let mut s = source.borrow_mut();
                s.push(e)?;
                for xe in pending_xattrs {
                    s.push(xe)?;
                }
            }
        }
        Ok(())
    }

    pub fn scan<R: Read + Seek>(&self, s: &mut Source<'_, R>) -> io::Result<()> {
        let part = s.part;
        let stop = s.stop;
        let mut post_deleted_state: Option<(
            HashSet<(u64, u64)>,
            HashSet<String>,
            HashMap<(u64, u64), String>,
            HashMap<u64, TreeRoot>,
        )> = None;
        let result: io::Result<()> = {
            let source = RefCell::new(&mut *s);
            let mut read = |offset: u64, b: &mut [u8]| {
                let mut s = source.borrow_mut();
                s.tick(b.len() as u64)?;
                read_exact_at(s.r, part.abs(offset, b.len() as u64)?, b, stop)
            };
            (|| {
                let mut reader = self.reader(part.len, &mut read)?;
                let subvolumes: Vec<Subvolume> = reader.subvolumes().to_vec();
                let subvol_roots: HashMap<u64, TreeRoot> =
                    subvolumes.iter().map(|sv| (sv.id, sv.root)).collect();
                let subvol_meta: HashMap<u64, Subvolume> =
                    subvolumes.iter().map(|sv| (sv.id, sv.clone())).collect();
                {
                    let mut s = source.borrow_mut();
                    let ro_count = subvolumes.iter().filter(|sv| sv.read_only).count();
                    s.detail("子卷数", subvolumes.len());
                    s.detail("只读快照子卷数", ro_count);
                    s.detail("默认子卷 ID", reader.default_subvolume());
                    s.detail("浏览起点", "顶层子卷（ID 5）及全部独立子卷");
                    for sv in subvolumes.iter().filter(|sv| sv.id != 5).take(16) {
                        let name = component(&String::from_utf8_lossy(&sv.name))
                            .unwrap_or_else(|| format!("ID {}", sv.id));
                        let kind = if sv.read_only { "只读快照" } else { "子卷" };
                        s.detail(
                            &format!("子卷 {} · {name}", sv.id),
                            format!("{kind} · UUID {}", uuid(&sv.uuid)),
                        );
                    }
                    if s.opt.include_deleted {
                        s.detail("删除恢复模式", "扫描历史代 backup_roots 与未覆写历史元数据叶节点");
                    }
                }
                let root = reader.root().map_err(error)?;
                let mut dirs = HashSet::from([(root.tree, root.inode)]);
                let mut visited_trees = HashSet::new();
                let mut live_inodes = HashSet::new();
                let mut live_dir_paths = HashMap::new();
                self.walk_subtree(
                    part,
                    stop,
                    &mut reader,
                    &source,
                    &subvol_roots,
                    &subvol_meta,
                    root,
                    String::new(),
                    0,
                    &mut dirs,
                    &mut visited_trees,
                    &mut live_inodes,
                    &mut live_dir_paths,
                )?;

                // Enumerate any additional standalone/unlinked subvolumes or snapshots
                // not directly linked into the top-level directory tree.
                for sv in &subvolumes {
                    check(stop)?;
                    if sv.id == 5 || visited_trees.contains(&sv.id) {
                        continue;
                    }
                    let sv_node = match reader.inode(sv.id, sv.root_dir).map_err(error) {
                        Ok(n) => n,
                        Err(e) => {
                            source
                                .borrow_mut()
                                .skip(&format!("子卷 {}", sv.id), e)?;
                            continue;
                        }
                    };
                    if !sv_node.is_dir() || !dirs.insert((sv_node.tree, sv_node.inode)) {
                        continue;
                    }
                    let label = component(&String::from_utf8_lossy(&sv.name))
                        .map(|n| format!("/[子卷 {}] {n}", sv.id))
                        .unwrap_or_else(|| format!("/[子卷 {}]", sv.id));
                    let mut ve = Entry::new(label.clone(), true, false, 0, None);
                    ve.modified = utc(sv_node.item.mtime.secs);
                    if sv_node.item.otime.secs != 0 || sv_node.item.otime.nanos != 0 {
                        ve.created = utc(sv_node.item.otime.secs);
                    }
                    ve.accessed = utc(sv_node.item.atime.secs);
                    ve.attributes = posix_mode(sv_node.item.mode as u16);
                    ve.annotate(if sv.read_only {
                        format!("独立只读快照子卷 ID {}", sv.id)
                    } else {
                        format!("独立子卷 ID {}", sv.id)
                    });
                    let _ = push_xattrs(&mut reader, &source, &sv_node, &mut ve, &label);
                    source.borrow_mut().push(ve)?;
                    self.walk_subtree(
                        part,
                        stop,
                        &mut reader,
                        &source,
                        &subvol_roots,
                        &subvol_meta,
                        sv_node,
                        label,
                        1,
                        &mut dirs,
                        &mut visited_trees,
                        &mut live_inodes,
                        &mut live_dir_paths,
                    )?;
                }

                if source.borrow().opt.include_deleted {
                    let live_paths: HashSet<String> = source
                        .borrow()
                        .catalog
                        .entries
                        .iter()
                        .filter(|e| !e.deleted)
                        .map(|e| e.path.clone())
                        .collect();
                    post_deleted_state =
                        Some((live_inodes, live_paths, live_dir_paths, subvol_roots));
                }
                Ok(())
            })()
        };
        check(stop)?;
        result?;
        if let Some((live_inodes, live_paths, live_dir_paths, subvol_roots)) = post_deleted_state {
            if let Err(err) = self.scan_deleted_history(
                s,
                &live_inodes,
                &live_paths,
                &live_dir_paths,
                &subvol_roots,
            ) {
                if err.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(err);
                }
                s.warn(format!("Btrfs 历史删除扫描部分跳过 · {err}"));
            }
        }
        Ok(())
    }

    fn collect_live_used_ranges(
        &self,
        vol: &mut Volume<Window<'_>>,
        part_len: u64,
        stop: &AtomicBool,
    ) -> Option<Vec<(u64, u64)>> {
        let chunks = vol.chunk_map().clone();
        let roots = vol.tree_roots().ok()?;
        let &extent_root = roots.iter().find(|r| r.objectid == objectid::EXTENT_TREE)?;
        let node_size = u64::from(self.node);
        let mut used = Vec::new();
        let mut overflow = false;
        let ok = vol.tree(extent_root).for_each_item(|key, _| {
            if stop.load(Ordering::Relaxed) || used.len() > 1_500_000 {
                overflow = true;
                return false;
            }
            match key.kind {
                ItemType::EXTENT_ITEM if key.offset > 0 => {
                    let _ = map_logical_to_physical(&chunks, key.objectid, key.offset, part_len, &mut used);
                }
                ItemType::METADATA_ITEM => {
                    let _ = map_logical_to_physical(&chunks, key.objectid, node_size, part_len, &mut used);
                }
                _ => {}
            }
            true
        });
        if ok.is_err() || overflow {
            return None;
        }
        merge_ranges(&mut used);
        Some(used)
    }

    fn scan_deleted_history<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        live_inodes: &HashSet<(u64, u64)>,
        live_paths: &HashSet<String>,
        live_dir_paths: &HashMap<(u64, u64), String>,
        live_subvol_roots: &HashMap<u64, TreeRoot>,
    ) -> io::Result<()> {
        let part = s.part;
        let stop = s.stop;
        let sector = u64::from(self.sector);
        let node_size = u64::from(self.node);
        let allow_overwritten = s.opt.allow_overwritten;
        let max_fragments = s.opt.max_fragments;

        // Read primary (and available backup) superblocks to inspect backup_roots[0..4].
        let mut backup_candidates: Vec<RootBackup> = Vec::new();
        for &mirror_at in &MIRRORS {
            if mirror_at + SUPER_INFO_SIZE as u64 > part.len {
                continue;
            }
            if let Ok(sb_raw) = s.read(mirror_at, SUPER_INFO_SIZE) {
                if &sb_raw[64..72] == b"_BHRfS_M" && sb_raw[32..48] == self.id {
                    for slot in 0..NUM_BACKUP_ROOTS {
                        let off = BACKUP_ROOTS_OFFSET + slot * RootBackup::SIZE;
                        if let Ok(br) = RootBackup::read_from(&sb_raw[off..off + RootBackup::SIZE])
                        {
                            if (br.tree_root != 0 && br.tree_root_gen > 0)
                                || (br.fs_root != 0 && br.fs_root_gen > 0)
                            {
                                backup_candidates.push(br);
                            }
                        }
                    }
                }
            }
        }
        backup_candidates.sort_by_key(|b| std::cmp::Reverse(b.tree_root_gen));

        // Open ferrosys Volume over a temporary read closure to get ChunkMap, checksum type,
        // live EXTENT_TREE used ranges, and walk historical backup roots.
        let source = RefCell::new(s);
        let chunks: ChunkMap;
        let csum_type: ChecksumType;
        let meta_uuid: [u8; 16];
        let live_used: Option<Vec<(u64, u64)>>;
        let mut hist_subvol_roots: Vec<(u64, TreeRoot)> = Vec::new();
        let mut seen_subvol_roots: HashSet<(u64, u64)> = live_subvol_roots
            .iter()
            .map(|(&id, tr)| (id, tr.bytenr))
            .collect();

        {
            let mut read = |offset: u64, b: &mut [u8]| {
                let mut s = source.borrow_mut();
                s.tick(b.len() as u64)?;
                read_exact_at(s.r, part.abs(offset, b.len() as u64)?, b, stop)
            };
            let mut vol = self.volume(part.len, &mut read)?;
            chunks = vol.chunk_map().clone();
            meta_uuid = vol.superblock().metadata_id();
            csum_type = match vol.superblock().checksum_type() {
                Some(t) => t,
                None => return Ok(()),
            };
            live_used = self.collect_live_used_ranges(&mut vol, part.len, stop);

            // Extract older FS_TREE / subvolume roots from every backup_root slot.
            let mut seen_root_trees = HashSet::new();
            for br in &backup_candidates {
                check(stop)?;
                if br.fs_root != 0
                    && br.fs_root_gen < self.generation
                    && seen_subvol_roots.insert((objectid::FS_TREE, br.fs_root))
                {
                    hist_subvol_roots.push((
                        objectid::FS_TREE,
                        TreeRoot {
                            objectid: objectid::FS_TREE,
                            bytenr: br.fs_root,
                            level: br.fs_root_level,
                            generation: br.fs_root_gen,
                        },
                    ));
                }
                if br.tree_root != 0
                    && br.tree_root_gen < self.generation
                    && seen_root_trees.insert(br.tree_root)
                {
                    let rt = TreeRoot {
                        objectid: objectid::ROOT_TREE,
                        bytenr: br.tree_root,
                        level: br.tree_root_level,
                        generation: br.tree_root_gen,
                    };
                    let _ = vol.tree(rt).for_each_item(|key, data| {
                        if stop.load(Ordering::Relaxed) {
                            return false;
                        }
                        if key.kind == ItemType::ROOT_ITEM
                            && (key.objectid == objectid::FS_TREE || key.objectid >= 256)
                        {
                            if let Ok(ri) = RootItem::read_from(data) {
                                if ri.bytenr != 0
                                    && seen_subvol_roots.insert((key.objectid, ri.bytenr))
                                {
                                    hist_subvol_roots.push((
                                        key.objectid,
                                        TreeRoot {
                                            objectid: key.objectid,
                                            bytenr: ri.bytenr,
                                            level: ri.level,
                                            generation: ri.generation,
                                        },
                                    ));
                                }
                            }
                        }
                        true
                    });
                }
            }
        }

        // Accumulate historical file-tree items keyed by (tree_id, inode), keeping highest hist gen.
        struct HistExtent {
            file_offset: u64,
            item: FileExtentItem,
            inline_bytes: Option<Vec<u8>>,
        }
        struct HistFile {
            gen: u64,
            inode: InodeItem,
            meta_abs: Option<u64>,
            extents: Vec<HistExtent>,
        }
        let mut hist_files: HashMap<(u64, u64), HistFile> = HashMap::new();
        let mut hist_names: HashMap<(u64, u64), Vec<(u64, String)>> = HashMap::new();
        let mut visited_leaf_logical: HashSet<u64> = HashSet::new();

        let ingest_item = |tree_id: u64,
                           leaf_gen: u64,
                           meta_abs: Option<u64>,
                           key: DiskKey,
                           data: &[u8],
                           hist_files: &mut HashMap<(u64, u64), HistFile>,
                           hist_names: &mut HashMap<(u64, u64), Vec<(u64, String)>>| {
            match key.kind {
                ItemType::INODE_ITEM => {
                    if let Ok(ii) = InodeItem::read_from(data) {
                        let k = (tree_id, key.objectid);
                        let can_insert = hist_files.len() < 100_000;
                        match hist_files.get_mut(&k) {
                            Some(cur) if cur.gen >= leaf_gen => {}
                            Some(cur) => {
                                cur.gen = leaf_gen;
                                cur.inode = ii;
                                cur.meta_abs = meta_abs;
                                cur.extents.clear();
                            }
                            None if can_insert => {
                                hist_files.insert(
                                    k,
                                    HistFile {
                                        gen: leaf_gen,
                                        inode: ii,
                                        meta_abs,
                                        extents: Vec::new(),
                                    },
                                );
                            }
                            None => {}
                        }
                    }
                }
                ItemType::INODE_REF => {
                    let parent_id = key.offset;
                    let _ = for_each_packed::<InodeRef, _>(data, |_, tail| {
                        if let Some(name) = component(&String::from_utf8_lossy(tail)) {
                            let list = hist_names.entry((tree_id, key.objectid)).or_default();
                            if list.len() < 8
                                && !list.iter().any(|(p, n)| *p == parent_id && n == &name)
                            {
                                list.push((parent_id, name));
                            }
                        }
                        true
                    });
                }
                ItemType::INODE_EXTREF => {
                    let _ = for_each_packed::<InodeExtref, _>(data, |head, tail| {
                        if let Some(name) = component(&String::from_utf8_lossy(tail)) {
                            let list = hist_names.entry((tree_id, key.objectid)).or_default();
                            if list.len() < 8
                                && !list
                                    .iter()
                                    .any(|(p, n)| *p == head.parent_objectid && n == &name)
                            {
                                list.push((head.parent_objectid, name));
                            }
                        }
                        true
                    });
                }
                ItemType::DIR_INDEX | ItemType::DIR_ITEM => {
                    let parent_id = key.objectid;
                    let _ = for_each_packed::<DirItem, _>(data, |head, tail| {
                        if head.location.kind == ItemType::INODE_ITEM
                            && (head.name_len as usize) <= tail.len()
                        {
                            let raw_name = &tail[..head.name_len as usize];
                            if let Some(name) = component(&String::from_utf8_lossy(raw_name)) {
                                let child_id = head.location.objectid;
                                let list = hist_names.entry((tree_id, child_id)).or_default();
                                if list.len() < 8
                                    && !list.iter().any(|(p, n)| *p == parent_id && n == &name)
                                {
                                    list.push((parent_id, name));
                                }
                            }
                        }
                        true
                    });
                }
                ItemType::EXTENT_DATA => {
                    if let Ok(ext) = FileExtentItem::read_from(data) {
                        let k = (tree_id, key.objectid);
                        if let Some(cur) = hist_files.get_mut(&k) {
                            if cur.gen == leaf_gen
                                && cur.extents.len() < 4096
                                && !cur.extents.iter().any(|e| e.file_offset == key.offset)
                            {
                                let inline_bytes = if ext.kind == ExtentKind::Inline
                                    && data.len() > FileExtentItem::INLINE_DATA_START
                                {
                                    Some(data[FileExtentItem::INLINE_DATA_START..].to_vec())
                                } else {
                                    None
                                };
                                cur.extents.push(HistExtent {
                                    file_offset: key.offset,
                                    item: ext,
                                    inline_bytes,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        };

        // Layer 1: walk historical subvolume roots collected from backup_roots.
        if !hist_subvol_roots.is_empty() {
            let mut read = |offset: u64, b: &mut [u8]| {
                let mut s = source.borrow_mut();
                s.tick(b.len() as u64)?;
                read_exact_at(s.r, part.abs(offset, b.len() as u64)?, b, stop)
            };
            if let Ok(mut vol) = self.volume(part.len, &mut read) {
                hist_subvol_roots.sort_by_key(|(_, tr)| std::cmp::Reverse(tr.generation));
                for (tree_id, tr) in hist_subvol_roots.into_iter().take(16) {
                    check(stop)?;
                    let gen = tr.generation;
                    // Pass 1: INODE_ITEM & names, Pass 2: EXTENT_DATA (so extents attach to known inodes).
                    let mut deferred_extents: Vec<(DiskKey, Vec<u8>)> = Vec::new();
                    let _ = vol.tree(tr).for_each_item(|key, data| {
                        if stop.load(Ordering::Relaxed) {
                            return false;
                        }
                        if key.kind == ItemType::EXTENT_DATA {
                            if deferred_extents.len() < 100_000 {
                                deferred_extents.push((*key, data.to_vec()));
                            }
                        } else {
                            ingest_item(
                                tree_id,
                                gen,
                                None,
                                *key,
                                data,
                                &mut hist_files,
                                &mut hist_names,
                            );
                        }
                        true
                    });
                    for (key, data) in deferred_extents {
                        ingest_item(
                            tree_id,
                            gen,
                            None,
                            key,
                            &data,
                            &mut hist_files,
                            &mut hist_names,
                        );
                    }
                }
            }
        }

        // Layer 2: scan unoverwritten historical leaf nodes inside METADATA/MIXED chunks
        // (bounded to 32 MiB to keep large images fast, strictly checksum + fsid + bytenr verified).
        let mut scanned_meta_bytes = 0u64;
        const MAX_HIST_SCAN_BYTES: u64 = 32 << 20;
        let mut s = source.borrow_mut();
        'chunks: for ch in chunks.chunks() {
            if !ch.flags.contains(BlockGroupFlags::METADATA) {
                continue;
            }
            let Some(&phys_base) = ch.copies.first() else {
                continue;
            };
            let mut off = 0u64;
            while off + node_size <= ch.length {
                check(stop)?;
                if scanned_meta_bytes >= MAX_HIST_SCAN_BYTES {
                    break 'chunks;
                }
                let logical = ch.logical + off;
                let phys = phys_base + off;
                off += node_size;
                if phys + node_size > part.len || !visited_leaf_logical.insert(logical) {
                    continue;
                }
                scanned_meta_bytes += node_size;
                let Ok(block) = s.read(phys, node_size as usize) else {
                    continue;
                };
                if !csum_type.holds(&block) {
                    continue;
                }
                let Ok(hdr) = BtrfsHeader::read_from(&block) else {
                    continue;
                };
                if hdr.fsid != meta_uuid
                    || hdr.bytenr != logical
                    || !hdr.is_leaf()
                    || hdr.generation >= self.generation
                    || (hdr.owner != objectid::FS_TREE && hdr.owner < 256)
                {
                    continue;
                }
                let nritems = hdr.nritems as usize;
                let items_end = BtrfsHeader::SIZE + nritems.saturating_mul(BtrfsItem::SIZE);
                if nritems == 0 || items_end > block.len() {
                    continue;
                }
                let meta_abs = part.abs(phys, node_size).ok();
                let mut leaf_extents = Vec::new();
                for i in 0..nritems {
                    let at = BtrfsHeader::SIZE + i * BtrfsItem::SIZE;
                    let Ok(item) = BtrfsItem::read_from(&block[at..at + BtrfsItem::SIZE]) else {
                        continue;
                    };
                    let d_start = BtrfsHeader::SIZE + item.offset as usize;
                    let d_end = d_start.saturating_add(item.size as usize);
                    if d_end > block.len() || d_start < items_end {
                        continue;
                    }
                    let slice = &block[d_start..d_end];
                    if item.key.kind == ItemType::EXTENT_DATA {
                        leaf_extents.push((item.key, slice));
                    } else {
                        ingest_item(
                            hdr.owner,
                            hdr.generation,
                            meta_abs,
                            item.key,
                            slice,
                            &mut hist_files,
                            &mut hist_names,
                        );
                    }
                }
                for (key, slice) in leaf_extents {
                    ingest_item(
                        hdr.owner,
                        hdr.generation,
                        meta_abs,
                        key,
                        slice,
                        &mut hist_files,
                        &mut hist_names,
                    );
                }
            }
        }

        // Helper to test whether a physical byte range overlaps current live EXTENT_TREE allocations.
        let count_conflicts = |phys_ranges: &[(u64, u64)]| -> (u64, u64, bool) {
            let Some(live) = live_used.as_deref() else {
                return (0, 0, false);
            };
            let mut total = 0u64;
            let mut conflicted = 0u64;
            let mut first_conflicted = false;
            let mut saw_first = false;
            for &(p_start, p_len) in phys_ranges {
                let mut pos = p_start;
                let end = p_start.saturating_add(p_len);
                while pos < end && total < 65536 {
                    let blk_end = (pos + sector).min(end);
                    let idx = live.partition_point(|&(_, e)| e <= pos);
                    let busy = idx < live.len() && live[idx].0 < blk_end;
                    if !saw_first {
                        first_conflicted = busy;
                        saw_first = true;
                    }
                    if busy {
                        conflicted += 1;
                    }
                    total += 1;
                    pos += sector;
                }
            }
            (total, conflicted, first_conflicted)
        };

        // Reconstruct original full path for a deleted (tree_id, inode).
        let resolve_path = |tree_id: u64, inode: u64| -> String {
            let mut parts = Vec::new();
            let mut cur = inode;
            let mut visited = HashSet::new();
            for _ in 0..64 {
                if !visited.insert(cur) {
                    break;
                }
                if let Some(dir_path) = live_dir_paths.get(&(tree_id, cur)) {
                    parts.reverse();
                    if dir_path.is_empty() {
                        return format!("/{}", parts.join("/"));
                    }
                    return format!("{dir_path}/{}", parts.join("/"));
                }
                let Some(names) = hist_names.get(&(tree_id, cur)) else {
                    break;
                };
                let Some(&(parent, ref name)) = names.first() else {
                    break;
                };
                parts.push(name.clone());
                if parent == cur || parent == 256 {
                    if let Some(root_p) = live_dir_paths.get(&(tree_id, 256)) {
                        parts.reverse();
                        if root_p.is_empty() {
                            return format!("/{}", parts.join("/"));
                        }
                        return format!("{root_p}/{}", parts.join("/"));
                    }
                    break;
                }
                cur = parent;
            }
            parts.reverse();
            if parts.is_empty() {
                format!("/[已删除]/inode_{inode}")
            } else {
                format!("/[已删除]/{}", parts.join("/"))
            }
        };

        // Emit deleted entries sorted by (tree_id, inode) for deterministic catalogues.
        let mut keys: Vec<(u64, u64)> = hist_files.keys().copied().collect();
        keys.sort_unstable();
        let mut recovered_paths = HashSet::new();
        let mut found_any = 0usize;

        for (tree_id, ino) in keys {
            check(stop)?;
            if ino < 257 || live_inodes.contains(&(tree_id, ino)) {
                continue;
            }
            let hf = &hist_files[&(tree_id, ino)];
            let mtype = hf.inode.mode_type();
            let is_dir = mtype == 0o040000;
            let is_file = mtype == 0o100000;
            let is_link = mtype == 0o120000;
            if !is_dir && !is_file && !is_link {
                continue;
            }
            let path = resolve_path(tree_id, ino);
            if live_paths.contains(&path) || !recovered_paths.insert(path.clone()) {
                continue;
            }
            let size = if is_dir { 0 } else { hf.inode.size };
            let mut e = Entry::new(path, is_dir, true, size, hf.meta_abs);
            e.modified = utc(hf.inode.mtime.secs);
            if hf.inode.otime.secs != 0 || hf.inode.otime.nanos != 0 {
                e.created = utc(hf.inode.otime.secs);
            }
            e.accessed = utc(hf.inode.atime.secs);
            e.attributes = posix_mode(hf.inode.mode as u16);
            e.annotate(format!("Btrfs 历史代 gen={} 已删除项", hf.gen));

            if is_dir {
                e.set_recovery(RecoveryHealth::metadata_only(
                    "已删除目录（源自历史元数据）",
                ));
            } else if size == 0 {
                let m = Map::new(1);
                e.set_data(m.finish(0)?);
                e.set_recovery(RecoveryHealth::resident("空文件（0 字节）"));
            } else {
                let mut exts: Vec<&HistExtent> = hf.extents.iter().collect();
                exts.sort_by_key(|x| x.file_offset);
                let has_compressed = exts
                    .iter()
                    .any(|x| !matches!(x.item.compression, Compression::None));
                if has_compressed {
                    e.annotate("历史压缩区段（zlib/lzo/zstd），暂仅展示元数据");
                    e.set_recovery(RecoveryHealth::metadata_only(
                        "Btrfs 历史已删除压缩区段暂不离线解压",
                    ));
                } else {
                    let mut map = Map::new(max_fragments);
                    let mut phys_ranges = Vec::new();
                    let mut valid = !exts.is_empty();
                    let mut any_disk = false;
                    for ext in exts {
                        if ext.file_offset >= size {
                            break;
                        }
                        if ext.file_offset < map.mapped || map.pad_to(ext.file_offset).is_err() {
                            valid = false;
                            break;
                        }
                        let rem = size - ext.file_offset;
                        match ext.item.kind {
                            ExtentKind::Inline => {
                                let Some(raw) = &ext.inline_bytes else {
                                    valid = false;
                                    break;
                                };
                                let want = ext.item.ram_bytes.min(rem) as usize;
                                if raw.len() < want || map.inline(raw[..want].to_vec()).is_err() {
                                    valid = false;
                                    break;
                                }
                            }
                            ExtentKind::Prealloc => {
                                let take = ext.item.num_bytes.min(rem);
                                if map.zero(take).is_err() {
                                    valid = false;
                                    break;
                                }
                            }
                            ExtentKind::Regular => {
                                let take = ext.item.num_bytes.min(rem);
                                if ext.item.disk_bytenr == 0 {
                                    if map.zero(take).is_err() {
                                        valid = false;
                                        break;
                                    }
                                } else {
                                    let logical = ext.item.disk_bytenr.saturating_add(ext.item.offset);
                                    let mut mapped = Vec::new();
                                    if !map_logical_to_physical(
                                        &chunks,
                                        logical,
                                        take,
                                        part.len,
                                        &mut mapped,
                                    ) || mapped.is_empty()
                                    {
                                        valid = false;
                                        break;
                                    }
                                    // A single logical slice may produce multiple DUP copies; take distinct slices along logical order.
                                    let mut cur_log = logical;
                                    let mut left = take;
                                    while left > 0 {
                                        let Some(ch) = chunks.chunk_at(cur_log) else {
                                            valid = false;
                                            break;
                                        };
                                        let within = cur_log - ch.logical;
                                        let piece = left.min(ch.length.saturating_sub(within));
                                        let Some(&copy0) = ch.copies.first() else {
                                            valid = false;
                                            break;
                                        };
                                        let p_off = copy0 + within;
                                        if piece == 0
                                            || p_off + piece > part.len
                                            || map.disk(part, p_off, piece).is_err()
                                        {
                                            valid = false;
                                            break;
                                        }
                                        phys_ranges.push((p_off, piece));
                                        any_disk = true;
                                        cur_log += piece;
                                        left -= piece;
                                    }
                                    if !valid {
                                        break;
                                    }
                                }
                            }
                            _ => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    if valid && map.mapped < size && map.pad_to(size).is_err() {
                        valid = false;
                    }
                    if valid {
                        if let Ok(finished) = map.finish(size) {
                            let health = if !any_disk {
                                RecoveryHealth::resident("Btrfs 历史元数据叶节点内联或全稀疏数据")
                            } else if live_used.is_some() {
                                let (total, conflicted, first) = count_conflicts(&phys_ranges);
                                RecoveryHealth::from_conflicts(total, conflicted, first, false, "扇区")
                            } else {
                                RecoveryHealth::unknown("未读取到当前 Extent 树，覆盖风险未知")
                            };
                            let attach = health.conflicted_units == 0 || allow_overwritten;
                            if health.conflicted_units > 0 && !health.reason.is_empty() {
                                e.annotate(&health.reason);
                            }
                            e.set_recovery(health);
                            if attach {
                                e.set_data(finished);
                            }
                        } else {
                            e.set_recovery(RecoveryHealth::metadata_only("历史数据映射异常"));
                        }
                    } else {
                        e.set_recovery(RecoveryHealth::metadata_only(
                            "历史元数据缺少完整未压缩数据区段",
                        ));
                    }
                }
            }
            s.push(e)?;
            found_any += 1;
        }
        if found_any > 0 {
            s.detail("历史根/叶节点找回已删除项", found_any);
        }
        Ok(())
    }

    pub(super) fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        let part = s.part;
        let stop = s.stop;
        let sector = u64::from(self.sector);
        let node_size = u64::from(self.node);
        let source = RefCell::new(s);
        let mut read = |offset: u64, b: &mut [u8]| {
            let mut s = source.borrow_mut();
            s.tick(b.len() as u64)?;
            read_exact_at(s.r, part.abs(offset, b.len() as u64)?, b, stop)
        };
        let mut vol = self.volume(part.len, &mut read)?;
        let sb = vol.superblock().clone();
        if sb.log_root != 0 {
            a.warn("Btrfs 存在未回放日志树，为保证一致性完整保留分区");
            return Ok(());
        }
        if sb.flags.contains(SuperFlags::ERROR) {
            a.warn("Btrfs 超级块存在错误标记，完整保留分区");
            return Ok(());
        }
        let chunks = vol.chunk_map().clone();
        let roots = match vol.tree_roots() {
            Ok(v) => v,
            Err(e) => {
                a.warn(format!("Btrfs 根树读取异常，完整保留分区 · {e}"));
                return Ok(());
            }
        };
        let Some(&extent_root) = roots.iter().find(|r| r.objectid == objectid::EXTENT_TREE) else {
            a.warn("Btrfs 缺少可解析的 Extent 树，完整保留分区");
            return Ok(());
        };

        let mut used: Vec<(u64, u64)> = Vec::new();
        let mut protected: Vec<(u64, u64)> = Vec::new();

        // Preserve bootloader/reserved area [0, 64 KiB) and all superblock mirrors.
        let head = 65536u64.min(part.len);
        used.push((0, head));
        protected.push((0, head));
        for &mirror_at in &MIRRORS {
            if mirror_at < part.len {
                let end = (mirror_at + SUPER_INFO_SIZE as u64).min(part.len);
                used.push((mirror_at, end));
                protected.push((mirror_at, end));
            }
        }

        // Protect root tree, chunk tree, and every root block listed in root tree.
        let mut unmapped = false;
        let mut mark_meta = |logical: u64| {
            let before = used.len();
            if !map_logical_to_physical(&chunks, logical, node_size, part.len, &mut used) {
                unmapped = true;
            } else {
                protected.extend_from_slice(&used[before..]);
            }
        };
        mark_meta(vol.root_tree().bytenr);
        mark_meta(vol.chunk_tree().bytenr);
        for tr in &roots {
            mark_meta(tr.bytenr);
        }
        if unmapped {
            a.warn("Btrfs 元数据根区段无法完全映射到物理地址，完整保留分区");
            return Ok(());
        }

        // Walk the entire extent tree to collect every allocated data and metadata extent.
        let mut visited_items = 0u64;
        let mut extent_count = 0u64;
        let mut overflow = false;
        let walk_res = vol.tree(extent_root).for_each_item(|key, data| {
            visited_items += 1;
            if visited_items.is_multiple_of(4096) {
                a.progress(visited_items, visited_items + 4096);
            }
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            match key.kind {
                ItemType::EXTENT_ITEM => {
                    let len = key.offset;
                    if len == 0 {
                        unmapped = true;
                        return false;
                    }
                    let is_tree = ExtentItem::read_from(data)
                        .is_ok_and(|ei| ei.flags.contains(ExtentFlags::TREE_BLOCK));
                    let before = used.len();
                    if !map_logical_to_physical(&chunks, key.objectid, len, part.len, &mut used) {
                        unmapped = true;
                        return false;
                    }
                    if is_tree && protected.len() < 500_000 {
                        protected.extend_from_slice(&used[before..]);
                    }
                    extent_count += 1;
                }
                ItemType::METADATA_ITEM => {
                    let before = used.len();
                    if !map_logical_to_physical(
                        &chunks,
                        key.objectid,
                        node_size,
                        part.len,
                        &mut used,
                    ) {
                        unmapped = true;
                        return false;
                    }
                    if protected.len() < 500_000 {
                        protected.extend_from_slice(&used[before..]);
                    }
                    extent_count += 1;
                }
                _ => {}
            }
            if used.len() > 1_500_000 {
                overflow = true;
                return false;
            }
            true
        });
        check(stop)?;
        if let Err(e) = walk_res {
            a.warn(format!("Btrfs Extent 树遍历异常，完整保留分区 · {e}"));
            return Ok(());
        }
        if unmapped || overflow || extent_count == 0 {
            a.warn("Btrfs Extent 树映射不完整或碎片过多，完整保留分区");
            return Ok(());
        }

        // Align all used ranges outward to sectorsize so every free gap is sector-aligned.
        for (start, end) in &mut used {
            *start = (*start / sector) * sector;
            *end = end.div_ceil(sector).saturating_mul(sector).min(part.len);
        }
        merge_ranges(&mut used);
        merge_ranges(&mut protected);

        for (start, end) in protected {
            a.protect(part.start + start, end - start)?;
        }
        let mut cursor = 0u64;
        for (start, end) in used {
            check(stop)?;
            if start > cursor {
                let free_len = ((start - cursor) / sector) * sector;
                if free_len > 0 {
                    a.free(cursor, free_len)?;
                }
            }
            cursor = cursor.max(end);
        }
        if cursor < part.len {
            let free_len = ((part.len - cursor) / sector) * sector;
            if free_len > 0 {
                a.free(cursor, free_len)?;
            }
        }
        a.progress(visited_items.max(1), visited_items.max(1));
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
        require(add(start, n)? <= self.size, "Btrfs 读取范围超过文件长度")?;
        check(stop)?;
        let mut read =
            |off: u64, b: &mut [u8]| read_exact_at(r, self.part.abs(off, b.len() as u64)?, b, stop);
        let result = (|| {
            let mut reader = self.volume.reader(self.part.len, &mut read)?;
            let node = reader.inode(self.tree, self.inode).map_err(error)?;
            require(
                node.item.generation == self.generation
                    && node.item.transid == self.transaction
                    && node.item.size == self.size
                    && (node.is_file() || node.is_symlink()),
                "Btrfs 文件已变化，请重新扫描",
            )?;
            decoded::stream(out, start, n, stop, notify, |pos, buf| {
                reader.read_into(&node, pos, buf).map_err(error)
            })
        })();
        check(stop)?;
        result
    }
}
