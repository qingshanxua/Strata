//! Linux ext-family metadata, logical extents and deleted inode candidates.
use super::*;

pub(super) struct Ext {
    block: u64,
    blocks: u64,
    first: u64,
    bpg: u64,
    cluster_ratio: u64,
    inodes: u32,
    ipg: u32,
    inode_size: u64,
    first_ino: u32,
    desc_size: u64,
    incompat: u32,
    csum: Option<u32>,
    meta_bg: u64,
    sparse: bool,
    backups: Option<[u64; 2]>,
    groups: HashMap<u64, Group>,
    icache: (u64, Vec<u8>),
    bitmap: (u64, Vec<u8>),
}
#[derive(Debug, Clone, Copy)]
struct Group {
    blocks: u64,
    inodes: u64,
    table: u64,
    flags: u16,
    free: u64,
    bitmap_crc: u32,
}
struct Node {
    id: u32,
    off: u64,
    raw: Vec<u8>,
    kind: u16,
    flags: u32,
    size: u64,
    deleted: bool,
}
struct Directory {
    path: String,
    map: Arc<Map>,
    depth: usize,
    deleted: bool,
    inline: bool,
    indexed: bool,
}
struct Slot {
    name: String,
    id: u32,
    deleted: bool,
}

fn power(mut g: u64, p: u64) -> bool {
    while g > 1 && g.is_multiple_of(p) {
        g /= p;
    }
    g == 1
}
pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    sb: &[u8],
) -> io::Result<(Ext, VolumeInfo)> {
    let compat = le32(sb, 92);
    let incompat = le32(sb, 96);
    let ro = le32(sb, 100);
    let wide = incompat & 0x80 != 0;
    let bits = le32(sb, 24);
    require(bits <= 6, "ext 文件系统块大小无效")?;
    let block = 1024u64 << bits;
    let first = le32(sb, 20) as u64;
    let bpg = le32(sb, 32) as u64;
    let ipg = le32(sb, 40);
    let inodes = le32(sb, 0);
    let cluster_ratio = if ro & 0x200 != 0 {
        let n = le32(sb, 28);
        require(n >= bits && n <= 20, "ext4 簇大小异常")?;
        1u64 << (n - bits)
    } else {
        1
    };
    let mut blocks = le32(sb, 4) as u64;
    let mut free = le32(sb, 12) as u64;
    if wide {
        blocks |= (le32(sb, 336) as u64) << 32;
        free |= (le32(sb, 344) as u64) << 32;
    }
    let inode_size = if le32(sb, 76) == 0 {
        128
    } else {
        le16(sb, 88) as u64
    };
    let desc_size = if wide { le16(sb, 254) as u64 } else { 32 };
    require(
        inodes >= 2
            && first <= 1
            && blocks > first
            && bpg > 0
            && bpg <= block * 8 * cluster_ratio
            && ipg > 0
            && ipg as u64 <= block * 8
            && (128..=block).contains(&inode_size)
            && inode_size.is_power_of_two()
            && desc_size >= if wide { 64 } else { 32 }
            && desc_size <= block
            && desc_size.is_power_of_two(),
        "ext 超级块几何参数异常",
    )?;
    require(
        (inodes as u64).div_ceil(ipg as u64) <= (blocks - first).div_ceil(bpg),
        "ext inode 数量超过块组范围",
    )?;
    let bytes = mul(blocks, block)?;
    s.part = s.part.within(bytes)?;
    if incompat & 0x9 != 0 {
        return Err(unsupported("不支持 ext 压缩格式或独立日志卷"));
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
    let mut details = vec![
        ("卷 UUID".into(), uuid(&sb[104..120])),
        ("数据块总数".into(), blocks.to_string()),
        ("空闲块（超级块）".into(), free.to_string()),
        ("inode 总数".into(), inodes.to_string()),
        ("inode 大小".into(), format!("{inode_size} B")),
        ("每组 inode".into(), ipg.to_string()),
        ("每组块数".into(), bpg.to_string()),
        (
            "日志".into(),
            if compat & 4 != 0 { "有" } else { "无" }.into(),
        ),
        ("上次挂载位置".into(), utf8(&sb[136..200])),
    ];
    let csum = if ro & 0x400 != 0 {
        require(sb[373] == 1, "未知的 ext 元数据校验类型")?;
        let ok = crc(!0, &sb[..1020]) == le32(sb, 1020);
        details.push((
            "超级块校验".into(),
            if ok { "通过" } else { "不匹配" }.into(),
        ));
        if !ok {
            s.warn("ext 超级块校验不匹配，建议核实镜像完整性");
        }
        Some(if incompat & 0x2000 != 0 {
            le32(sb, 624)
        } else {
            crc(!0, &sb[104..120])
        })
    } else {
        None
    };
    if incompat & 4 != 0 {
        s.warn("ext 日志尚待回放，仅读取当前持久化数据，目录可能不同步");
    }
    let v = Ext {
        block,
        blocks,
        first,
        bpg,
        cluster_ratio,
        inodes,
        ipg,
        inode_size,
        first_ino: le32(sb, 84).max(11),
        desc_size,
        incompat,
        csum,
        meta_bg: if incompat & 16 != 0 {
            le32(sb, 260) as u64
        } else {
            u64::MAX
        },
        sparse: ro & 1 != 0,
        backups: if compat & 0x200 != 0 {
            Some([le32(sb, 588) as u64, le32(sb, 592) as u64])
        } else {
            None
        },
        groups: HashMap::new(),
        icache: (0, Vec::new()),
        bitmap: (0, Vec::new()),
    };
    Ok((
        v,
        VolumeInfo {
            fs: fs.into(),
            label: utf8(&sb[120..136]),
            bytes,
            block_size: block as u32,
            details,
        },
    ))
}

impl Ext {
    fn block_off(&self, b: u64) -> io::Result<u64> {
        require(b > 0 && b < self.blocks, "ext 块号越界")?;
        Ok(b * self.block)
    }
    fn group<R: Read + Seek>(&mut self, s: &mut Source<'_, R>, g: u64) -> io::Result<Group> {
        if let Some(group) = self.groups.get(&g) {
            return Ok(*group);
        }
        require(
            g < (self.blocks - self.first).div_ceil(self.bpg),
            "ext 块组号越界",
        )?;
        let per = self.block / self.desc_size;
        let index = g / per;
        let descriptor = if index < self.meta_bg {
            self.first + 1 + index
        } else {
            let master = index * per;
            let sb = master == 0
                || match self.backups {
                    Some(backups) => backups.contains(&master),
                    None => {
                        !self.sparse || power(master, 3) || power(master, 5) || power(master, 7)
                    }
                };
            self.first + master * self.bpg + u64::from(sb)
        };
        let off = self.block_off(descriptor)? + g % per * self.desc_size;
        let raw = s.read(off, self.desc_size as usize)?;
        if let Some(seed) = self.csum {
            let mut c = crc(seed, &(g as u32).to_le_bytes());
            c = crc(c, &raw[..30]);
            c = crc(c, &[0, 0]);
            c = crc(c, &raw[32..]);
            require(c as u16 == le16(&raw, 30), "ext 块组描述符校验不匹配")?;
        }
        let wide = |p| {
            le32(&raw, p) as u64
                | if self.desc_size >= 64 {
                    (le32(&raw, p + 32) as u64) << 32
                } else {
                    0
                }
        };
        let group = Group {
            blocks: wide(0),
            inodes: wide(4),
            table: wide(8),
            flags: le16(&raw, 18),
            free: le16(&raw, 12) as u64
                | if self.desc_size >= 64 {
                    (le16(&raw, 44) as u64) << 16
                } else {
                    0
                },
            bitmap_crc: le16(&raw, 24) as u32
                | if self.desc_size >= 64 {
                    (le16(&raw, 56) as u32) << 16
                } else {
                    0
                },
        };
        if self.groups.len() >= 65536 {
            self.groups.clear();
        }
        self.groups.insert(g, group);
        Ok(group)
    }
    fn allocated<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        bitmap: u64,
        bit: u64,
    ) -> io::Result<bool> {
        require(bit < self.block * 8, "ext 位图下标越界")?;
        let off = self.block_off(bitmap)?;
        if self.bitmap.0 != off || self.bitmap.1.is_empty() {
            let data = s.read(off, self.block as usize)?;
            self.bitmap = (off, data);
        }
        Ok(self.bitmap.1[bit as usize / 8] & (1u8 << (bit % 8)) != 0)
    }
    /// Count total allocation units and conflicted (allocated or uninit) units
    /// against ext block bitmaps for overwrite risk scoring.
    fn blocks_conflict_stats<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        map: &Map,
    ) -> io::Result<(u64, u64, bool)> {
        let mut total = 0u64;
        let mut conflicted = 0u64;
        let mut first_conflicted = false;
        let mut seen_first = false;
        for (off, n) in map.ranges() {
            let first = (off - s.part.start) / self.block;
            let mut block = first;
            let end = first + n.div_ceil(self.block);
            while block < end {
                check(s.stop)?;
                require(block >= self.first, "ext 数据块位置异常")?;
                let g = (block - self.first) / self.bpg;
                let group = self.group(s, g)?;
                let bit = (block - self.first) % self.bpg / self.cluster_ratio;
                let is_conflict = group.flags & 2 != 0 || self.allocated(s, group.blocks, bit)?;
                if !seen_first {
                    first_conflicted = is_conflict;
                    seen_first = true;
                }
                total = add(total, 1)?;
                if is_conflict {
                    conflicted = add(conflicted, 1)?;
                }
                block = self.first + g * self.bpg + (bit + 1) * self.cluster_ratio;
            }
        }
        Ok((total, conflicted, first_conflicted))
    }
    fn node<R: Read + Seek>(&mut self, s: &mut Source<'_, R>, id: u32) -> io::Result<Node> {
        require(id > 0 && id <= self.inodes, "ext inode 编号越界")?;
        let g = (id - 1) / self.ipg;
        let local = (id - 1) % self.ipg;
        let group = self.group(s, g as u64)?;
        let table = self.block_off(group.table)?;
        let pos = add(table, local as u64 * self.inode_size)?;
        let end = s.part.abs(pos, self.inode_size)? + self.inode_size - s.part.start;
        if self.icache.0 > pos || end > self.icache.0 + self.icache.1.len() as u64 {
            let start = pos & !65535;
            let n = (s.part.len - start).min(65536);
            self.icache = (start, s.read(start, n as usize)?);
        }
        let i = (pos - self.icache.0) as usize;
        let raw = self.icache.1[i..i + self.inode_size as usize].to_vec();
        let kind = le16(&raw, 0) >> 12;
        let deleted = le16(&raw, 26) == 0 && le32(&raw, 20) != 0;
        let flags = le32(&raw, 32);
        let mut size = le32(&raw, 4) as u64;
        if kind == 8 || self.incompat & 0x4000 != 0 {
            size |= (le32(&raw, 108) as u64) << 32;
        }
        Ok(Node {
            id,
            off: pos,
            raw,
            kind,
            flags,
            size,
            deleted,
        })
    }
    fn check_inode(&self, n: &Node) -> io::Result<()> {
        if let Some(seed) = self.csum {
            let b = &n.raw;
            let high = b.len() >= 132 && le16(b, 128) >= 4;
            let mut c = crc(seed, &n.id.to_le_bytes());
            c = crc(c, &b[100..104]);
            c = crc(c, &b[..124]);
            c = crc(c, &[0, 0]);
            if high {
                c = crc(c, &b[126..130]);
                c = crc(c, &[0, 0]);
                c = crc(c, &b[132..]);
            } else {
                c = crc(c, &b[126..]);
            }
            require(
                c as u16 == le16(b, 124) && (!high || (c >> 16) as u16 == le16(b, 130)),
                "inode 校验不匹配",
            )?;
        }
        Ok(())
    }
    fn inline(n: &Node, m: &mut Map) -> io::Result<()> {
        let raw = &n.raw;
        let first = n.size.min(60) as usize;
        m.inline(raw[40..40 + first].to_vec())?;
        if n.size <= 60 {
            return Ok(());
        }
        require(
            raw.len() >= 132 && n.size <= raw.len() as u64,
            "ext 内联长度异常",
        )?;
        let magic = 128 + le16(raw, 128) as usize;
        require(
            magic + 4 <= raw.len() && le32(raw, magic) == 0xea020000,
            "内联扩展属性头缺失",
        )?;
        let start = magic + 4;
        let mut p = start;
        while p + 16 <= raw.len() && le32(raw, p) != 0 {
            let name = raw[p] as usize;
            require(p + 16 + name <= raw.len(), "内联扩展属性名称越界")?;
            if raw[p + 1] == 7 && &raw[p + 16..p + 16 + name] == b"data" {
                let off = start + le16(raw, p + 2) as usize;
                let len = le32(raw, p + 8) as usize;
                require(
                    le32(raw, p + 4) == 0 && off + len <= raw.len() && len >= n.size as usize - 60,
                    "内联扩展属性内容不完整",
                )?;
                return m.inline(raw[off..off + n.size as usize - 60].to_vec());
            }
            p += (16 + name).next_multiple_of(4);
        }
        Err(invalid("内联扩展属性 system.data 缺失"))
    }
    #[allow(clippy::too_many_arguments)]
    fn extents<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        raw: &[u8],
        depth: u16,
        m: &mut Map,
        seen: &mut HashSet<u64>,
        size: u64,
        lenient: bool,
        damaged: &mut bool,
    ) -> io::Result<()> {
        if !(raw.len() >= 12 && le16(raw, 0) == 0xf30a && depth <= 5 && le16(raw, 6) == depth) {
            if lenient {
                *damaged = true;
                return Ok(());
            }
            return Err(invalid("ext4 区段树头损坏"));
        }
        let count = le16(raw, 2) as usize;
        let max = le16(raw, 4) as usize;
        if !(count <= max && 12 + 12 * max <= raw.len()) {
            if lenient {
                *damaged = true;
                return Ok(());
            }
            return Err(invalid("ext4 区段树节点长度异常"));
        }
        for v in raw[12..12 + 12 * count].as_chunks::<12>().0 {
            let logical = le32(v, 0) as u64 * self.block;
            if logical >= size {
                continue;
            }
            if depth != 0 {
                let next = le32(v, 4) as u64 | ((le16(v, 8) as u64) << 32);
                if !(seen.len() <= 131072 && seen.insert(next)) {
                    if lenient {
                        *damaged = true;
                        continue;
                    }
                    return Err(invalid("ext4 区段树重复或过大"));
                }
                let off = match self.block_off(next) {
                    Ok(o) => o,
                    Err(_) if lenient => {
                        *damaged = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let block = match s.read(off, self.block as usize) {
                    Ok(b) => b,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                    Err(_) if lenient => {
                        *damaged = true;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                self.extents(s, &block, depth - 1, m, seen, size, lenient, damaged)?;
            } else {
                if logical < m.mapped {
                    if lenient {
                        *damaged = true;
                        continue;
                    }
                    return Err(invalid("数据段逻辑位置重叠"));
                }
                m.pad_to(logical)?;
                let n = le16(v, 4) as u64;
                if n == 0 {
                    if lenient {
                        *damaged = true;
                        continue;
                    }
                    return Err(invalid("ext4 区段长度为零"));
                }
                let phys = le32(v, 8) as u64 | ((le16(v, 6) as u64) << 32);
                let len = (if n > 32768 { n - 32768 } else { n }) * self.block;
                let off = match self.block_off(phys).and_then(|o| {
                    s.part.abs(o, len)?;
                    Ok(o)
                }) {
                    Ok(o) => o,
                    Err(_) if lenient => {
                        *damaged = true;
                        m.zero(len)?;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if n > 32768 {
                    m.zero(len)?;
                } else {
                    m.disk(s.part, off, len)?;
                }
            }
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn indirect<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        pointer: u64,
        depth: u32,
        m: &mut Map,
        size: u64,
        seen: &mut HashSet<u64>,
        lenient: bool,
        damaged: &mut bool,
    ) -> io::Result<()> {
        if m.mapped >= size {
            return Ok(());
        }
        let span = (self.block / 4).pow(depth) * self.block;
        if pointer == 0 {
            return m.zero(span);
        }
        let off = match self.block_off(pointer) {
            Ok(o) => o,
            Err(_) if lenient => {
                *damaged = true;
                return m.zero(span);
            }
            Err(e) => return Err(e),
        };
        if depth == 0 {
            return m.disk(s.part, off, self.block);
        }
        if !(seen.len() <= 131072 && seen.insert(pointer)) {
            if lenient {
                *damaged = true;
                return m.zero(span);
            }
            return Err(invalid("ext 间接块重复或过大"));
        }
        let raw = match s.read(off, self.block as usize) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
            Err(_) if lenient => {
                *damaged = true;
                return m.zero(span);
            }
            Err(e) => return Err(e),
        };
        for b in raw.as_chunks::<4>().0 {
            if m.mapped >= size {
                break;
            }
            self.indirect(
                s,
                le32(b, 0) as u64,
                depth - 1,
                m,
                size,
                seen,
                lenient,
                damaged,
            )?;
        }
        Ok(())
    }
    fn eval_map<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        n: &Node,
    ) -> io::Result<(Option<Arc<Map>>, RecoveryHealth)> {
        self.check_inode(n)?;
        require(matches!(n.kind, 4 | 8 | 10), "特殊设备或套接字，仅列出名称")?;
        require(n.flags & 0x800 == 0, "加密文件，仅列出元数据")?;
        require(n.size <= 1u64 << 56, "ext 文件长度异常")?;
        if n.deleted {
            if n.size == 0 {
                return Ok((
                    None,
                    RecoveryHealth::metadata_only("文件长度已清除，仅有删除记录"),
                ));
            }
            let g = self.group(s, ((n.id - 1) / self.ipg) as u64)?;
            if g.flags & 1 != 0 || self.allocated(s, g.inodes, ((n.id - 1) % self.ipg) as u64)? {
                return Ok((
                    None,
                    RecoveryHealth::metadata_only("inode 已重新分配或位图未初始化"),
                ));
            }
        }
        let mut m = Map::new(s.opt.max_fragments);
        let mut seen = HashSet::new();
        let inline =
            n.flags & 0x1000_0000 != 0 || (n.kind == 10 && n.size <= 60 && n.flags & 0x80000 == 0);
        let lenient = n.deleted && s.opt.allow_overwritten && n.kind != 4;
        let mut damaged = false;
        let fork = &n.raw[40..100];
        if inline {
            Self::inline(n, &mut m)?;
        } else if n.flags & 0x8_0000 != 0 {
            self.extents(
                s,
                fork,
                le16(fork, 6),
                &mut m,
                &mut seen,
                n.size,
                lenient,
                &mut damaged,
            )?;
            if n.size > m.mapped {
                m.pad_to(n.size)?;
            }
        } else {
            for (i, p) in fork.as_chunks::<4>().0.iter().enumerate() {
                if m.mapped >= n.size {
                    break;
                }
                self.indirect(
                    s,
                    le32(p, 0) as u64,
                    i.saturating_sub(11) as u32,
                    &mut m,
                    n.size,
                    &mut seen,
                    lenient,
                    &mut damaged,
                )?;
            }
        }
        let map = m.finish(n.size)?;
        if !n.deleted {
            return Ok((Some(map), RecoveryHealth::active()));
        }
        if inline {
            return Ok((
                Some(map),
                RecoveryHealth::resident("ext4 内联数据，完整保存于 inode 内"),
            ));
        }
        if map.ranges().next().is_none() {
            return Ok((
                None,
                RecoveryHealth::metadata_only("文件区段已清除，仅有删除记录"),
            ));
        }
        let (total, conflicted, first_conflicted) = self.blocks_conflict_stats(s, &map)?;
        let mut health = RecoveryHealth::from_conflicts(total, conflicted, first_conflicted, false, "块");
        if damaged {
            if health.level == RecoveryLevel::Good {
                health.level = RecoveryLevel::PartialOverwrite;
            }
            if !health.reason.is_empty() {
                health.reason.push_str("；");
            }
            health.reason.push_str("部分区段树或间接块损坏，缺失区段已补零");
        }
        let keep = conflicted == 0 || (s.opt.allow_overwritten && n.kind != 4);
        Ok((keep.then_some(map), health))
    }
    fn parse_dir(
        &self,
        raw: &[u8],
        include_deleted: bool,
        indexed_root: bool,
    ) -> (Vec<Slot>, bool) {
        let mut slots = Vec::new();
        let mut p = 0;
        let has_ft = self.incompat & 2 != 0;
        let parse =
            |p: usize, limit: usize, deleted: bool| -> Option<(usize, usize, Option<Slot>)> {
                if p + 8 > limit {
                    return None;
                }
                let id = le32(raw, p);
                let len = le16(raw, p + 4) as usize;
                let len = if self.block == 65536 && matches!(len, 0 | 65535) {
                    65536
                } else {
                    len
                };
                let n = if has_ft {
                    raw[p + 6] as usize
                } else {
                    le16(raw, p + 6) as usize
                };
                let used = (8 + n).next_multiple_of(4);
                if len < used || len % 4 != 0 || p + len > limit || n > 255 {
                    return None;
                }
                if deleted && has_ft && raw[p + 7] > 7 {
                    return None;
                }
                let data = &raw[p + 8..p + 8 + n];
                let valid_slack_name = !deleted || !data.iter().any(|b| *b < 0x20 || *b == 0x7f);
                let slot = if id >= self.first_ino
                    && id <= self.inodes
                    && !data.contains(&0)
                    && !data.contains(&b'/')
                    && valid_slack_name
                {
                    component(&utf8(data)).map(|name| Slot { name, id, deleted })
                } else {
                    None
                };
                Some((len, used, slot))
            };
        while p + 8 <= raw.len() {
            let Some((len, used, slot)) = parse(p, raw.len(), false) else {
                return (slots, true);
            };
            if let Some(slot) = slot {
                slots.push(slot);
            }
            if include_deleted && !indexed_root {
                let mut q = if le32(raw, p) != 0 { p + used } else { p + 8 };
                while q + 8 <= p + len {
                    if let Some((_, slack_used, Some(slot))) = parse(q, p + len, true) {
                        slots.push(slot);
                        q += slack_used;
                    } else {
                        q += 4;
                    }
                }
            }
            p += len;
        }
        (slots, false)
    }
    fn visit<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        n: &Node,
        path: String,
        depth: usize,
        pending: &mut VecDeque<Directory>,
    ) -> io::Result<()> {
        let dir = n.kind == 4;
        let mut e = Entry::new(
            path.clone(),
            dir,
            n.deleted,
            if dir { 0 } else { n.size },
            Some(s.part.abs(n.off, self.inode_size)?),
        );
        let extra_size = if n.raw.len() >= 130 {
            le16(&n.raw, 128) as usize
        } else {
            0
        };
        let time = |base, ext| {
            let extra = if n.raw.len() >= ext + 4 && extra_size + 128 >= ext + 4 {
                le32(&n.raw, ext) as i64 & 3
            } else {
                0
            };
            utc((le32(&n.raw, base) as i32 as i64) + (extra << 32))
        };
        e.modified = time(16, 136);
        e.accessed = time(8, 140);
        if n.raw.len() >= 148 && extra_size >= 20 && le32(&n.raw, 144) != 0 {
            e.created = time(144, 148);
        }
        e.attributes = posix_mode(le16(&n.raw, 0));
        if n.deleted {
            e.annotate("删除 inode，内容可能已覆盖");
        }
        if n.kind == 10 {
            e.annotate("符号链接，仅导出链接内容");
        }
        if n.flags & 0x1000_0000 != 0 {
            e.annotate("内联数据");
        }
        match self.eval_map(s, n) {
            Ok((maybe_map, health)) => {
                if n.deleted {
                    e.set_recovery(health.clone());
                }
                if let Some(map) = maybe_map {
                    if n.deleted && !health.reason.is_empty() && health.conflicted_units > 0 {
                        e.annotate(&health.reason);
                    }
                    if dir {
                        e.offset = map.absolute_at(0);
                        if s.depth(depth) {
                            pending.push_back(Directory {
                                path,
                                map,
                                depth,
                                deleted: n.deleted,
                                inline: n.flags & 0x1000_0000 != 0,
                                indexed: n.flags & 0x1000 != 0,
                            });
                        }
                    } else {
                        e.set_data(map);
                    }
                } else if !health.reason.is_empty() {
                    e.annotate(&health.reason);
                }
            }
            Err(err) => {
                let msg = err.to_string();
                e.annotate(&msg);
                if n.deleted {
                    e.set_recovery(RecoveryHealth::metadata_only(msg));
                }
                if (!n.deleted && matches!(n.kind, 4 | 8 | 10))
                    || s.stopped
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    s.skip(&e.path, err)?;
                }
            }
        }
        s.push(e)
    }
    fn drain_dirs<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        pending: &mut VecDeque<Directory>,
        dirs: &mut HashSet<u32>,
        deleted: &mut HashSet<u32>,
    ) -> io::Result<()> {
        while let Some(d) = pending.pop_front() {
            let mut pos = if d.inline { 4 } else { 0 };
            while pos < d.map.size {
                let limit = if d.inline && pos < 60 {
                    60 - pos
                } else {
                    self.block
                };
                let len = (d.map.size - pos).min(limit) as usize;
                let block = match s.map_bytes(&d.map, pos, len) {
                    Ok(v) => v,
                    Err(e) => {
                        s.skip("ext 目录", e)?;
                        break;
                    }
                };
                let (slots, bad) =
                    self.parse_dir(&block, s.opt.include_deleted, d.indexed && pos == 0);
                if bad && !d.deleted {
                    s.truncate(format!("{} 的部分目录记录损坏", d.path));
                }
                for slot in slots {
                    check(s.stop)?;
                    let node = match self.node(s, slot.id) {
                        Ok(n) => n,
                        Err(e) => {
                            if !d.deleted {
                                s.skip("ext 目录引用", e)?;
                            }
                            continue;
                        }
                    };
                    if (slot.deleted || d.deleted) && !node.deleted {
                        continue;
                    }
                    if node.deleted && (!s.opt.include_deleted || !deleted.insert(node.id)) {
                        continue;
                    }
                    if !node.deleted && le16(&node.raw, 26) == 0 {
                        continue;
                    }
                    if node.kind == 4 && !dirs.insert(node.id) {
                        continue;
                    }
                    self.visit(
                        s,
                        &node,
                        format!("{}/{}", d.path, slot.name),
                        d.depth + 1,
                        pending,
                    )?;
                }
                pos += len as u64;
            }
        }
        Ok(())
    }
    pub fn scan<R: Read + Seek>(&mut self, s: &mut Source<'_, R>) -> io::Result<()> {
        let root = self.node(s, 2)?;
        require(root.kind == 4 && !root.deleted, "ext 根目录 inode 无效")?;
        let root_map = self
            .eval_map(s, &root)?
            .0
            .ok_or_else(|| invalid("ext 根目录映射无效"))?;
        let mut pending = VecDeque::from([Directory {
            path: String::new(),
            map: root_map,
            depth: 0,
            deleted: false,
            inline: root.flags & 0x1000_0000 != 0,
            indexed: root.flags & 0x1000 != 0,
        }]);
        let mut dirs = HashSet::from([2u32]);
        let mut deleted = HashSet::new();
        self.drain_dirs(s, &mut pending, &mut dirs, &mut deleted)?;
        if s.opt.include_deleted {
            let mut records = 0;
            let mut orphan_root = false;
            let mut orphans = 0;
            let mut orphan_files: Vec<Node> = Vec::new();
            let total = self.inodes as u64;
            s.progress.total_records = total;
            for g in 0..total.div_ceil(self.ipg as u64) {
                let group = match self.group(s, g) {
                    Ok(group) => group,
                    Err(e) => {
                        s.skip("ext 孤立 inode 扫描", e)?;
                        continue;
                    }
                };
                if group.flags & 1 != 0 {
                    continue;
                }
                let first = g * self.ipg as u64 + 1;
                for id in first..(first + self.ipg as u64).min(total + 1) {
                    if id < (self.first_ino as u64) || deleted.contains(&(id as u32)) {
                        continue;
                    }
                    check(s.stop)?;
                    if records >= s.opt.max_records {
                        s.truncate("孤立 inode 扫描已达到记录上限");
                        return Ok(());
                    }
                    records += 1;
                    s.progress.records = id;
                    let n = match self.node(s, id as u32) {
                        Ok(n) => n,
                        Err(e) => {
                            s.skip("ext inode", e)?;
                            break;
                        }
                    };
                    if !n.deleted || self.check_inode(&n).is_err() {
                        continue;
                    }
                    if n.kind == 4 && dirs.insert(n.id) {
                        // Deleted directory inode: recover its surviving directory blocks
                        // first so child files reclaim their original names.
                        if !orphan_root {
                            s.push(Entry::new("/孤立文件".into(), true, true, 0, None))?;
                            orphan_root = true;
                        }
                        deleted.insert(n.id);
                        self.visit(s, &n, format!("/孤立文件/LostDir_{}", n.id), 1, &mut pending)?;
                        self.drain_dirs(s, &mut pending, &mut dirs, &mut deleted)?;
                    } else if matches!(n.kind, 8 | 10) {
                        orphan_files.push(n);
                    }
                }
            }
            let mut sink = VecDeque::new();
            for n in orphan_files {
                if deleted.contains(&n.id) {
                    continue;
                }
                if !orphan_root {
                    s.push(Entry::new("/孤立文件".into(), true, true, 0, None))?;
                    orphan_root = true;
                }
                orphans += 1;
                self.visit(s, &n, format!("/孤立文件/inode-{}", n.id), 1, &mut sink)?;
            }
            s.detail("孤立删除记录", orphans);
        }
        Ok(())
    }
}

impl Ext {
    pub fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        let sb = s.read(1024, 1024)?;
        require(
            le16(&sb, 58) & 3 == 1 && self.incompat & 4 == 0,
            "ext 卷标记为未正常卸载或包含待回放日志",
        )?;
        let compat = le32(&sb, 92);
        let sb_free = le32(&sb, 12) as u64
            | if self.desc_size >= 64 {
                (le32(&sb, 344) as u64) << 32
            } else {
                0
            };
        let count = (self.blocks - self.first).div_ceil(self.bpg);
        require(count <= 300000, "ext 块组过多，请逐扇区复制")?;
        let descriptors = count.div_ceil(self.block / self.desc_size);
        let reserved = if compat & 0x10 != 0 {
            le16(&sb, 206) as u64
        } else {
            0
        };
        let mut unknown = 0;
        let mut expected_free = 0;
        let mut total_free = 0;
        let inode_table_blocks = (self.inode_size * self.ipg as u64).div_ceil(self.block);
        a.protect(s.part.start, 2048)?;
        for index in 0..count {
            check(s.stop)?;
            a.progress(index, count * 2);
            let group = self.group(s, index)?;
            let begin = self.first + index * self.bpg;
            let n = (self.blocks - begin).min(self.bpg);
            let has_super = index == 0
                || match self.backups {
                    Some(groups) => groups.contains(&index),
                    None => !self.sparse || power(index, 3) || power(index, 5) || power(index, 7),
                };
            let per = self.block / self.desc_size;
            let group_tables = if index / per < self.meta_bg {
                if has_super {
                    descriptors.min(self.meta_bg) + reserved
                } else {
                    0
                }
            } else {
                u64::from(index % per < 2 || index % per == per - 1)
            };
            let copies = group_tables + u64::from(has_super);
            require(copies <= n, "ext 备份描述符超出块组")?;
            a.protect(
                s.part.abs(begin * self.block, copies * self.block)?,
                copies * self.block,
            )?;
            for (b, len) in [
                (group.blocks, 1),
                (group.inodes, 1),
                (group.table, inode_table_blocks),
            ] {
                let bytes = len * self.block;
                a.protect(s.part.abs(self.block_off(b)?, bytes)?, bytes)?;
            }
            expected_free = add(expected_free, mul(group.free, self.cluster_ratio)?)?;
        }
        require(expected_free == sb_free, "ext 超级块与块组空闲计数不一致")?;
        a.seal_protected();
        for index in 0..count {
            check(s.stop)?;
            a.progress(index + count, count * 2);
            let group = self.group(s, index)?;
            let begin = self.first + index * self.bpg;
            let n = (self.blocks - begin).min(self.bpg);
            let whole = n / self.cluster_ratio;
            if group.flags & 2 != 0 {
                // Uninitialized groups can contain flex_bg metadata for
                // neighbours. Use every group's verified descriptor, and only
                // skip space if the count agrees independently.
                let bits =
                    a.protected_bits(begin * self.block, whole, self.block * self.cluster_ratio)?;
                let used = bits.iter().map(|b| b.count_ones() as u64).sum::<u64>();
                if self.csum.is_some() && whole - used == group.free {
                    total_free += a.bits(
                        &bits,
                        whole,
                        begin * self.block,
                        self.block * self.cluster_ratio,
                    )? * self.cluster_ratio;
                } else {
                    unknown += 1;
                }
                continue;
            }
            let raw = s.read(self.block_off(group.blocks)?, self.block as usize)?;
            let bits = self.bpg.div_ceil(self.cluster_ratio);
            if let Some(seed) = self.csum {
                let bytes = bits.div_ceil(8) as usize;
                let value = crc(seed, &raw[..bytes]);
                let mask = if self.desc_size >= 64 {
                    u32::MAX
                } else {
                    65535
                };
                require(value & mask == group.bitmap_crc, "ext 分配位图校验不匹配")?;
            }
            let free = a.bits(
                &raw,
                whole,
                begin * self.block,
                self.block * self.cluster_ratio,
            )?;
            require(free == group.free, "ext 分配位图与块组空闲计数不一致")?;
            total_free += free * self.cluster_ratio;
        }
        require(
            expected_free == sb_free && total_free <= sb_free,
            "ext 超级块与块组空闲计数不一致",
        )?;
        if unknown > 0 {
            a.warn(format!(
                "保留 {unknown} 个位图未初始化的块组，空闲量按可跳过字节统计"
            ));
        }
        a.progress(count * 2, count * 2);
        Ok(())
    }
}
