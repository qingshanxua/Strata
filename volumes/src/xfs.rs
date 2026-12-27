//! XFS v4/v5 native data forks, directories, extended attributes and AGF free-space btrees.
//! AG-relative block numbers are never treated as physical LBAs. No journal replay or realtime device.
use super::*;

pub(super) struct Xfs {
    v5: bool,
    sector: u64,
    block: u64,
    blocks: u64,
    agblocks: u64,
    agcount: u64,
    aglog: u8,
    inodesize: u64,
    inopblog: u8,
    dirblock: usize,
    ftype: bool,
    needs_repair: bool,
    logstart: u64,
    logblocks: u64,
    uuid: [u8; 16],
    root: u64,
}

struct Node {
    id: u64,
    off: u64,
    kind: u16,
    size: u64,
    nlink: u32,
    modified: String,
    created: String,
    accessed: String,
    mode: u16,
    format: u8,
    aformat: u8,
    realtime: bool,
    extents: u64,
    aextents: u64,
    fork: Vec<u8>,
    afork: Vec<u8>,
}

struct Slot {
    id: u64,
    name: String,
}

// The checksummed field in these on-disk structures is little-endian.
fn verify_crc(bytes: &[u8], pos: usize) -> io::Result<()> {
    let partial = crc(crc(!0, &bytes[..pos]), &[0; 4]);
    require(
        !crc(partial, &bytes[pos + 4..]) == le32(bytes, pos),
        "XFS 元数据 CRC32C 校验失败",
    )
}

pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    b: &[u8],
) -> io::Result<(Xfs, VolumeInfo)> {
    let version = be16(b, 100) & 15;
    if !matches!(version, 4 | 5) {
        return Err(unsupported("仅支持 XFS v4 / v5"));
    }
    let v5 = version == 5;
    let block = be32(b, 4) as u64;
    let blocks = be64(b, 8);
    let agblocks = be32(b, 84) as u64;
    let agcount = be32(b, 88) as u64;
    let sector = be16(b, 102) as u64;
    let inodesize = be16(b, 104) as u64;
    let inopb = be16(b, 106) as u64;
    let aglog = b[124];
    let inopblog = b[123];
    require(
        block.is_power_of_two()
            && (512..=65536).contains(&block)
            && sector.is_power_of_two()
            && (512..=block).contains(&sector)
            && inodesize.is_power_of_two()
            && (256..=2048).contains(&inodesize)
            && inopb * inodesize == block
            && blocks > 0
            && agblocks > 1
            && blocks.div_ceil(agblocks) == agcount
            && b[120] as u32 == block.ilog2()
            && b[121] as u32 == sector.ilog2()
            && b[122] as u32 == inodesize.ilog2()
            && inopblog as u32 == inopb.ilog2()
            && aglog as u32 == agblocks.next_power_of_two().ilog2()
            && b[192] <= 7
            && block << b[192] <= 65536,
        "XFS 超级块的扇区、块、分配组或 inode 几何参数无效",
    )?;
    let bytes = mul(blocks, block)?;
    s.part = s.part.within(bytes)?;
    if v5 {
        verify_crc(&s.read(0, sector as usize)?, 224)?;
    }
    require(b[126] == 0, "XFS 正在格式化")?;
    let incompat = if v5 { be32(b, 216) } else { 0 };
    if incompat & !0x3f != 0 {
        return Err(unsupported("XFS 使用了尚未支持的不兼容特性"));
    }
    let needs_repair = incompat & 16 != 0;
    if needs_repair {
        s.warn("XFS 标记需要修复，目录可能不完整");
    }
    if be64(b, 16) > 0 {
        s.warn("XFS 实时设备数据独立存储，对应文件仅显示元数据");
    }
    let logstart = be64(b, 48);
    let logblocks = be32(b, 96) as u64;
    if logstart == 0 {
        s.warn("XFS 使用外部日志，未读取日志设备");
    }
    let ftype = if v5 {
        incompat & 1 != 0
    } else {
        be32(b, 200) & 0x200 != 0
    };
    let meta = if incompat & 4 != 0 { 248 } else { 32 };
    let x = Xfs {
        v5,
        sector,
        block,
        blocks,
        agblocks,
        agcount,
        aglog,
        inodesize,
        inopblog,
        dirblock: (block << b[192]) as usize,
        ftype,
        needs_repair,
        logstart,
        logblocks,
        uuid: b[meta..meta + 16].try_into().unwrap(),
        root: be64(b, 56),
    };
    x.inode_off(x.root)?;
    let info = VolumeInfo {
        fs: "XFS".into(),
        label: utf8(&b[108..120]),
        bytes,
        block_size: block as u32,
        details: vec![
            ("版本".into(), format!("v{version}")),
            ("UUID".into(), uuid(&b[32..48])),
            ("分配组数".into(), agcount.to_string()),
            ("每组块数".into(), agblocks.to_string()),
            ("inode 字节".into(), inodesize.to_string()),
            ("目录块字节".into(), x.dirblock.to_string()),
            ("根 inode".into(), x.root.to_string()),
            (
                "超级块空闲块计数（可能延迟更新）".into(),
                be64(b, 144).to_string(),
            ),
            (
                "读写边界".into(),
                "只读（v4/v5 全目录格式、稀疏/未写入区段、符号链接、xattr、AGF 空闲树已用块识别与删除恢复）".into(),
            ),
        ],
    };
    Ok((x, info))
}

fn attr_namespace(flags: u8) -> &'static str {
    if flags & 0x02 != 0 {
        "trusted."
    } else if flags & 0x04 != 0 {
        "security."
    } else {
        "user."
    }
}

impl Xfs {
    fn block_off(&self, fsb: u64, count: u64) -> io::Result<u64> {
        let ag = fsb >> self.aglog;
        let index = fsb & ((1u64 << self.aglog) - 1);
        require(
            ag < self.agcount && count != 0 && add(index, count)? <= self.agblocks,
            "XFS 数据区段超出分配组",
        )?;
        mul(add(mul(ag, self.agblocks)?, index)?, self.block)
    }
    fn inode_off(&self, id: u64) -> io::Result<u64> {
        let block = self.block_off(id >> self.inopblog, 1)?;
        add(block, (id & ((1 << self.inopblog) - 1)) * self.inodesize)
    }
    fn node<R: Read + Seek>(&self, s: &mut Source<'_, R>, id: u64) -> io::Result<Node> {
        let off = self.inode_off(id)?;
        let b = s.read(off, self.inodesize as usize)?;
        require(
            &b[..2] == b"IN"
                && if self.v5 {
                    b[4] == 3
                } else {
                    matches!(b[4], 1 | 2)
                },
            "XFS inode 头无效",
        )?;
        let mut flags2 = 0;
        let core = if self.v5 {
            verify_crc(&b, 100)?;
            require(
                be64(&b, 152) == id && b[160..176] == self.uuid,
                "XFS inode 编号或 UUID 不符",
            )?;
            flags2 = be64(&b, 120);
            176
        } else {
            100
        };
        let end = if b[82] == 0 {
            b.len()
        } else {
            core + b[82] as usize * 8
        };
        require(end <= b.len(), "XFS inode 数据区越界")?;
        let size = be64(&b, 56);
        require(size <= i64::MAX as u64, "XFS 文件长度异常")?;
        let sec = |i| {
            if flags2 & 8 != 0 {
                (be64(&b, i) / 1_000_000_000) as i64 - 2_147_483_648
            } else {
                be32(&b, i) as i32 as i64
            }
        };
        let nlink = if b[4] == 1 {
            be16(&b, 6) as u32
        } else {
            be32(&b, 16)
        };
        let (extents, aextents) = if flags2 & 16 != 0 {
            (be64(&b, 24), be32(&b, 20) as u64)
        } else {
            (be32(&b, 76) as u64, be16(&b, 80) as u64)
        };
        let afork = if b[82] != 0 && end < b.len() {
            b[end..].to_vec()
        } else {
            Vec::new()
        };
        Ok(Node {
            id,
            off: s.part.abs(off, self.inodesize)?,
            kind: be16(&b, 2) >> 12,
            size,
            nlink,
            modified: utc(sec(40)),
            created: if self.v5 {
                utc(sec(144))
            } else {
                String::new()
            },
            accessed: utc(sec(32)),
            mode: be16(&b, 2),
            format: b[5],
            aformat: b[83],
            realtime: be16(&b, 90) & 1 != 0,
            extents,
            aextents,
            fork: b[core..end].to_vec(),
            afork,
        })
    }

    fn collect_extents<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        owner: u64,
        format: u8,
        extents: u64,
        fork: &[u8],
    ) -> io::Result<Vec<(u64, u64, u64, bool)>> {
        require(
            extents <= s.opt.max_fragments.min(1 << 20) as u64,
            "XFS 文件区段数量超过上限",
        )?;
        let mut tree = ExtentTree {
            fs: self,
            owner,
            limit: extents as usize,
            records: Vec::new(),
            seen: HashSet::new(),
        };
        match format {
            2 => tree.leaf(fork, extents as usize)?,
            3 => {
                require(fork.len() >= 20, "XFS 区段树根节点过短")?;
                let level = be16(fork, 0);
                require((1..=12).contains(&level), "XFS 区段树深度异常")?;
                tree.branch(s, &fork[4..], level, be16(fork, 2) as usize)?;
            }
            _ => return Err(unsupported("未支持的 XFS 数据格式")),
        }
        require(tree.records.len() == tree.limit, "XFS 区段树记录数不符")?;
        Ok(tree.records)
    }

    fn data<R: Read + Seek>(&self, s: &mut Source<'_, R>, node: &Node) -> io::Result<Arc<Map>> {
        if node.realtime {
            return Err(unsupported("实时文件需要独立的 XFS 实时设备"));
        }
        let mut map = Map::new(s.opt.max_fragments);
        if node.format == 1 {
            require(
                node.size <= node.fork.len() as u64,
                "XFS 本地数据超出 inode",
            )?;
            map.inline(node.fork[..node.size as usize].to_vec())?;
            return map.finish(node.size);
        }
        let records = self.collect_extents(s, node.id, node.format, node.extents, &node.fork)?;
        let mut last_end = 0;
        let remote_link = node.kind == 10 && self.v5;
        let mut link = Vec::new();
        for (logical, physical, count, unwritten) in records {
            require(logical >= last_end, "XFS 逻辑区段重叠或无序")?;
            last_end = add(logical, count)?;
            let offset = self.block_off(physical, count)?;
            let len = mul(count, self.block)?;
            s.part.abs(offset, len)?;
            // XFS v5 stores a metadata header in each remote symlink block.
            if remote_link {
                require(
                    node.size <= 1024 && !unwritten && len <= 131072,
                    "XFS 远端符号链接长度异常",
                )?;
                for i in 0..count {
                    let b = s.read(offset + i * self.block, self.block as usize)?;
                    verify_crc(&b, 12)?;
                    let n = be32(&b, 8) as usize;
                    require(
                        &b[..4] == b"XSLM"
                            && be32(&b, 4) as usize == link.len()
                            && b[16..32] == self.uuid
                            && be64(&b, 32) == node.id
                            && be64(&b, 40) == (offset + i * self.block) / 512
                            && n <= b.len() - 56
                            && n > 0
                            && link.len() + n <= node.size as usize,
                        "XFS 远端符号链接记录异常",
                    )?;
                    link.extend_from_slice(&b[56..56 + n]);
                }
                continue;
            }
            // Directory leaf/node indexes live outside the data fork's i_size.
            let pos = mul(logical, self.block)?;
            if pos >= node.size {
                continue;
            }
            map.pad_to(pos)?;
            if unwritten {
                map.zero(len)?;
            } else {
                map.disk(s.part, offset, len)?;
            }
        }
        if remote_link {
            require(link.len() as u64 == node.size, "XFS 远端符号链接数据不足")?;
            map.inline(link)?;
        }
        if map.mapped < node.size {
            map.pad_to(node.size)?;
        }
        map.finish(node.size)
    }

    fn read_attr_block<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        extents: &[(u64, u64, u64, bool)],
        logical_blk: u64,
    ) -> io::Result<(u64, Vec<u8>)> {
        for &(logical, physical, count, unwritten) in extents {
            if logical_blk >= logical && logical_blk < logical + count {
                require(!unwritten, "XFS 扩展属性块标记为未写入")?;
                let delta = logical_blk - logical;
                let off = add(self.block_off(physical, count)?, mul(delta, self.block)?)?;
                let bytes = s.read(off, self.block as usize)?;
                return Ok((off, bytes));
            }
        }
        Err(invalid("XFS 扩展属性缺少逻辑块映射"))
    }

    fn read_remote_attr<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        owner: u64,
        extents: &[(u64, u64, u64, bool)],
        mut blk: u64,
        len: usize,
    ) -> io::Result<Vec<u8>> {
        require(len <= 65536, "XFS 远端扩展属性超过 64 KiB 上限")?;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            check(s.stop)?;
            let (off, b) = self.read_attr_block(s, extents, blk)?;
            if self.v5 {
                require(b.len() >= 56 && &b[..4] == b"XARM", "XFS v5 远端属性块标识无效")?;
                verify_crc(&b, 12)?;
                let chunk_off = be32(&b, 4) as usize;
                let chunk_len = be32(&b, 8) as usize;
                require(
                    chunk_off == out.len()
                        && b[16..32] == self.uuid
                        && be64(&b, 32) == owner
                        && be64(&b, 40) == off / 512
                        && chunk_len > 0
                        && chunk_len <= b.len() - 56
                        && out.len() + chunk_len <= len,
                    "XFS v5 远端属性块元信息不符",
                )?;
                out.extend_from_slice(&b[56..56 + chunk_len]);
            } else {
                let take = (len - out.len()).min(b.len());
                out.extend_from_slice(&b[..take]);
            }
            blk += 1;
        }
        Ok(out)
    }

    fn parse_attr_leaf<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        owner: u64,
        extents: &[(u64, u64, u64, bool)],
        block_off: u64,
        b: &[u8],
        out: &mut Vec<(String, Vec<u8>)>,
    ) -> io::Result<()> {
        let magic = be16(b, 8);
        let (hdr_len, count) = if self.v5 {
            require(magic == 0x3bee && b.len() >= 80, "XFS v5 属性叶块标识无效")?;
            verify_crc(b, 12)?;
            require(
                be64(b, 16) == block_off / 512
                    && b[32..48] == self.uuid
                    && be64(b, 48) == owner,
                "XFS v5 属性叶块归属不符",
            )?;
            (80usize, be16(b, 56) as usize)
        } else {
            require(magic == 0xfbee && b.len() >= 32, "XFS v4 属性叶块标识无效")?;
            (32usize, be16(b, 12) as usize)
        };
        require(
            hdr_len + count * 8 <= b.len(),
            "XFS 属性叶块条目数越界",
        )?;
        for i in 0..count {
            if out.len() >= 256 {
                break;
            }
            let e = hdr_len + i * 8;
            let nameidx = be16(b, e + 4) as usize;
            let flags = b[e + 6];
            if flags & 0x08 != 0 {
                continue; // XFS_ATTR_INCOMPLETE
            }
            let local = flags & 0x01 != 0;
            let ns = attr_namespace(flags);
            if local {
                require(nameidx + 3 <= b.len(), "XFS 本地属性项越界")?;
                let val_len = be16(b, nameidx) as usize;
                let name_len = b[nameidx + 2] as usize;
                require(
                    name_len > 0 && nameidx + 3 + name_len + val_len <= b.len(),
                    "XFS 本地属性名称或值越界",
                )?;
                let name = String::from_utf8_lossy(&b[nameidx + 3..nameidx + 3 + name_len]);
                let val = b[nameidx + 3 + name_len..nameidx + 3 + name_len + val_len].to_vec();
                out.push((format!("{ns}{name}"), val));
            } else {
                require(nameidx + 9 <= b.len(), "XFS 远端属性项越界")?;
                let val_blk = be32(b, nameidx) as u64;
                let val_len = be32(b, nameidx + 4) as usize;
                let name_len = b[nameidx + 8] as usize;
                require(
                    name_len > 0 && nameidx + 9 + name_len <= b.len(),
                    "XFS 远端属性名称越界",
                )?;
                let name = String::from_utf8_lossy(&b[nameidx + 9..nameidx + 9 + name_len]);
                let val = self.read_remote_attr(s, owner, extents, val_blk, val_len)?;
                out.push((format!("{ns}{name}"), val));
            }
        }
        Ok(())
    }

    fn xattrs<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        node: &Node,
    ) -> io::Result<Vec<(String, Vec<u8>)>> {
        if node.afork.is_empty() && node.aextents == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        match node.aformat {
            1 => {
                if node.afork.len() < 4 {
                    return Ok(Vec::new());
                }
                let tot = be16(&node.afork, 0) as usize;
                let count = node.afork[2] as usize;
                require(tot >= 4 && tot <= node.afork.len(), "XFS 短格式扩展属性长度异常")?;
                let mut pos = 4;
                for _ in 0..count {
                    require(pos + 3 <= tot, "XFS 短格式扩展属性截断")?;
                    let nlen = node.afork[pos] as usize;
                    let vlen = node.afork[pos + 1] as usize;
                    let flags = node.afork[pos + 2];
                    pos += 3;
                    require(nlen > 0 && pos + nlen + vlen <= tot, "XFS 短格式扩展属性越界")?;
                    if flags & 0x08 == 0 {
                        let ns = attr_namespace(flags);
                        let name = String::from_utf8_lossy(&node.afork[pos..pos + nlen]);
                        let val = node.afork[pos + nlen..pos + nlen + vlen].to_vec();
                        out.push((format!("{ns}{name}"), val));
                    }
                    pos += nlen + vlen;
                }
            }
            2 | 3 if node.aextents > 0 => {
                let extents =
                    self.collect_extents(s, node.id, node.aformat, node.aextents, &node.afork)?;
                let (first_off, first_blk) = self.read_attr_block(s, &extents, 0)?;
                let magic = be16(&first_blk, 8);
                let leaf_magic = if self.v5 { 0x3bee } else { 0xfbee };
                let node_magic = if self.v5 { 0x3ebe } else { 0xfebe };
                if magic == leaf_magic {
                    self.parse_attr_leaf(s, node.id, &extents, first_off, &first_blk, &mut out)?;
                } else if magic == node_magic {
                    // Traverse leftmost leaf chain via DA btree internal nodes.
                    let mut cur_blk = 0u64;
                    let mut cur_bytes = first_blk;
                    let mut cur_off = first_off;
                    let mut depth = 0u8;
                    loop {
                        let m = be16(&cur_bytes, 8);
                        if m == leaf_magic {
                            break;
                        }
                        require(m == node_magic && depth < 8, "XFS 属性索引树结构异常")?;
                        let hdr = if self.v5 {
                            verify_crc(&cur_bytes, 12)?;
                            require(
                                be64(&cur_bytes, 16) == cur_off / 512
                                    && cur_bytes[32..48] == self.uuid
                                    && be64(&cur_bytes, 48) == node.id,
                                "XFS v5 属性内部节点校验不符",
                            )?;
                            64usize
                        } else {
                            16usize
                        };
                        let count = be16(&cur_bytes, if self.v5 { 56 } else { 12 }) as usize;
                        require(count > 0 && hdr + 8 <= cur_bytes.len(), "XFS 属性内部节点为空")?;
                        cur_blk = be32(&cur_bytes, hdr + 4) as u64;
                        (cur_off, cur_bytes) = self.read_attr_block(s, &extents, cur_blk)?;
                        depth += 1;
                    }
                    let mut seen = HashSet::new();
                    loop {
                        check(s.stop)?;
                        require(seen.insert(cur_blk) && seen.len() <= 4096, "XFS 属性叶链循环或超限")?;
                        self.parse_attr_leaf(s, node.id, &extents, cur_off, &cur_bytes, &mut out)?;
                        let next = be32(&cur_bytes, 0) as u64;
                        if next == 0 || out.len() >= 256 {
                            break;
                        }
                        cur_blk = next;
                        (cur_off, cur_bytes) = self.read_attr_block(s, &extents, cur_blk)?;
                    }
                }
            }
            _ => {}
        }
        Ok(out)
    }

    fn short_dir(&self, b: &[u8], out: &mut Vec<Slot>, limit: usize) -> io::Result<()> {
        require(b.len() >= 6, "XFS 内联目录头过短")?;
        let width = if b[1] == 0 { 4 } else { 8 };
        let mut pos = 2 + width;
        for _ in 0..b[0] {
            require(pos + 3 <= b.len(), "XFS 内联目录记录被截断")?;
            let n = b[pos] as usize;
            pos += 3;
            let at = pos + n + usize::from(self.ftype);
            require(n != 0 && at + width <= b.len(), "XFS 内联目录名称被截断")?;
            let id = if width == 4 {
                be32(b, at) as u64
            } else {
                be64(b, at)
            };
            slot(out, id, &b[pos..pos + n], limit)?;
            pos = at + width;
        }
        require(pos == b.len(), "XFS 内联目录记录数量不符")
    }

    fn dir_block(
        &self,
        b: &[u8],
        owner: u64,
        out: &mut Vec<Slot>,
        limit: usize,
        mut stale: Option<&mut Vec<(u32, String)>>,
    ) -> io::Result<()> {
        let is_block = match &b[..4] {
            b"XDB3" if self.v5 => true,
            b"XDD3" if self.v5 => false,
            b"XD2B" if !self.v5 => true,
            b"XD2D" if !self.v5 => false,
            _ => return Err(invalid("XFS 目录数据块标识无效")),
        };
        let mut pos = if self.v5 {
            verify_crc(b, 4)?;
            require(
                b[24..40] == self.uuid && be64(b, 40) == owner,
                "XFS 目录块 UUID 或所属 inode 不符",
            )?;
            64
        } else {
            16
        };
        let mut end = b.len();
        if is_block {
            let leaf_count = be32(b, end - 8) as usize;
            require(
                leaf_count <= (end - pos - 8) / 8,
                "XFS 单块目录索引长度异常",
            )?;
            end -= 8 + leaf_count * 8;
        }
        while pos < end {
            require(pos + 8 <= end, "XFS 目录块末尾记录过短")?;
            let next = if be16(b, pos) == 0xffff {
                let len = be16(b, pos + 2) as usize;
                require(len >= 8 && len.is_multiple_of(8), "XFS 目录空闲区长度无效")?;
                // Harvest unoverwritten deleted directory entries inside the free slot:
                // XFS overwrites bytes 0..4 with (0xFFFF, len) while often leaving
                // low32(inode) at +4..+8, namelen at +8, and raw name bytes at +9..
                if let Some(stale_out) = stale.as_deref_mut() {
                    if len >= 16 && pos + len <= end {
                        let try_parse_stale = |at: usize, is_first: bool, limit_end: usize| -> Option<(u32, String, usize)> {
                            if at + 11 > limit_end {
                                return None;
                            }
                            let ino_lo = be32(b, at + 4);
                            let nlen = b[at + 8] as usize;
                            if ino_lo == 0 || nlen == 0 || nlen > 255 {
                                return None;
                            }
                            let step = (11 + nlen + usize::from(self.ftype)).next_multiple_of(8);
                            if at + step > limit_end {
                                return None;
                            }
                            if !is_first {
                                let ino_hi = be32(b, at);
                                if ino_hi > 0x00ff_ffff {
                                    return None;
                                }
                            }
                            let raw_name = &b[at + 9..at + 9 + nlen];
                            if raw_name.iter().any(|&c| c < 0x20 || c == 0x7f || c == b'/') {
                                return None;
                            }
                            let name_str = std::str::from_utf8(raw_name).ok()?;
                            let clean = component(name_str)?;
                            Some((ino_lo, clean, step))
                        };
                        let mut cur = pos;
                        let free_end = pos + len;
                        if let Some((ino_lo, name, step)) = try_parse_stale(cur, true, free_end) {
                            if stale_out.len() < 4096 {
                                stale_out.push((ino_lo, name));
                            }
                            cur += step;
                        } else {
                            cur += 8;
                        }
                        while cur + 16 <= free_end {
                            if let Some((ino_lo, name, step)) = try_parse_stale(cur, false, free_end)
                            {
                                if stale_out.len() < 4096 {
                                    stale_out.push((ino_lo, name));
                                }
                                cur += step;
                            } else {
                                cur += 8;
                            }
                        }
                    }
                }
                pos + len
            } else {
                require(pos + 9 <= end, "XFS 目录记录被截断")?;
                let n = b[pos + 8] as usize;
                let next = pos + (11 + n + usize::from(self.ftype)).next_multiple_of(8);
                require(n > 0 && next <= end, "XFS 目录名称超出块边界")?;
                slot(out, be64(b, pos), &b[pos + 9..pos + 9 + n], limit)?;
                next
            };
            require(
                next <= end && be16(b, next - 2) as usize == pos,
                "XFS 目录记录偏移标签不符",
            )?;
            pos = next;
        }
        Ok(())
    }

    fn children<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        dir: &Node,
        mut stale: Option<&mut Vec<(u32, String)>>,
    ) -> io::Result<Vec<Slot>> {
        require(
            dir.kind == 4 && dir.size <= 32 << 30,
            "XFS 目录 inode 类型或大小异常",
        )?;
        let limit = s
            .opt
            .max_entries
            .saturating_sub(s.catalog.entries.len())
            .min(s.opt.max_catalog_bytes / 320)
            .min(1 << 20);
        let mut out = Vec::new();
        if dir.format == 1 {
            require(dir.size <= dir.fork.len() as u64, "XFS 内联目录过长")?;
            self.short_dir(&dir.fork[..dir.size as usize], &mut out, limit + 1)?;
        } else {
            let map = self.data(s, dir)?;
            let unit = self.dirblock as u64;
            require(
                dir.size > 0 && dir.size.is_multiple_of(unit),
                "XFS 目录块长度未对齐",
            )?;
            let mut cursor = 0;
            let mut blocks_read = 0u64;
            for run in map.fragments() {
                if run.offset.is_none() {
                    continue;
                }
                let mut pos = (run.file_offset / unit * unit).max(cursor);
                let end = (run.file_offset + run.len).min(dir.size);
                while pos < end {
                    check(s.stop)?;
                    let block = s.map_bytes(&map, pos, self.dirblock)?;
                    self.dir_block(&block, dir.id, &mut out, limit + 1, stale.as_deref_mut())?;
                    blocks_read += 1;
                    pos += unit;
                    if out.len() > limit {
                        break;
                    }
                }
                cursor = pos;
                if out.len() > limit {
                    break;
                }
            }
            require(blocks_read > 0, "XFS 目录实际数据为空")?;
        }
        if out.len() > limit {
            out.truncate(limit);
            s.truncate("XFS 目录达到条目或内存上限");
        }
        Ok(out)
    }

    pub fn scan<R: Read + Seek>(&self, s: &mut Source<'_, R>) -> io::Result<()> {
        let mut queue = VecDeque::from([(self.root, None::<usize>, 0usize)]);
        let mut seen = HashSet::from([self.root]);
        let mut live_inodes = HashSet::from([self.root]);
        let mut live_dir_paths: HashMap<u64, String> = HashMap::from([(self.root, String::new())]);
        let mut stale_names: HashMap<u32, (String, String)> = HashMap::new();
        let want_deleted = s.opt.include_deleted;
        while let Some((ino, index, depth)) = queue.pop_front() {
            let path = index.map_or_else(String::new, |i| s.catalog.entries[i].path.clone());
            let mut dir_stale = Vec::new();
            let slots = match self.node(s, ino).and_then(|dir| {
                self.children(
                    s,
                    &dir,
                    if want_deleted {
                        Some(&mut dir_stale)
                    } else {
                        None
                    },
                )
            }) {
                Ok(v) => v,
                Err(e) if index.is_none() => return Err(e),
                Err(e) => {
                    s.skip(&path, e)?;
                    continue;
                }
            };
            for (ino_lo, name) in dir_stale {
                stale_names.entry(ino_lo).or_insert((path.clone(), name));
            }
            for item in slots {
                check(s.stop)?;
                if !s.depth(depth + 1) {
                    break;
                }
                let child = format!("{path}/{}", item.name);
                live_inodes.insert(item.id);
                let node = match self.node(s, item.id) {
                    Ok(v) => v,
                    Err(e) => {
                        s.skip(&child, e)?;
                        continue;
                    }
                };
                let dir = node.kind == 4;
                let mut e = Entry::new(
                    child.clone(),
                    dir,
                    false,
                    if dir { 0 } else { node.size },
                    Some(node.off),
                );
                e.modified = node.modified.clone();
                e.created = node.created.clone();
                e.accessed = node.accessed.clone();
                e.attributes = posix_mode(node.mode);
                match node.kind {
                    4 => {
                        if seen.insert(node.id) {
                            live_dir_paths.insert(node.id, child.clone());
                            queue.push_back((node.id, Some(s.catalog.entries.len()), depth + 1));
                        } else {
                            s.truncate("XFS 目录引用重复或形成环路");
                        }
                    }
                    8 | 10 => {
                        if node.kind == 10 {
                            e.annotate("符号链接，仅导出链接文本");
                        } else if node.nlink > 1 {
                            e.annotate(format!("硬链接 ({})", node.nlink));
                        }
                        match self.data(s, &node) {
                            Ok(m) => {
                                if node.kind == 8
                                    && m.fragments().iter().any(|f| f.offset.is_none())
                                {
                                    e.annotate("含稀疏或未写入区段");
                                }
                                e.set_data(m);
                            }
                            Err(err) => {
                                e.annotate(err.to_string());
                                s.skip(&e.path, err)?;
                            }
                        }
                    }
                    _ => e.annotate("特殊文件，仅显示元数据"),
                }

                let mut xattr_entries = Vec::new();
                if s.opt.include_streams && (!node.afork.is_empty() || node.aextents > 0) {
                    match self.xattrs(s, &node) {
                        Ok(attrs) if !attrs.is_empty() => {
                            e.annotate(format!("扩展属性 {} 项", attrs.len()));
                            for (name, val) in attrs {
                                let Some(safe) = component(&name) else {
                                    continue;
                                };
                                let mut xe = Entry::new(
                                    format!("{child}:xattr.{safe}"),
                                    false,
                                    false,
                                    val.len() as u64,
                                    Some(node.off),
                                );
                                xe.modified = e.modified.clone();
                                xe.created = e.created.clone();
                                xe.accessed = e.accessed.clone();
                                xe.annotate("XFS 扩展属性 (xattr)");
                                let mut map = Map::new(1);
                                map.inline(val)?;
                                xe.set_data(map.finish(xe.size)?);
                                xattr_entries.push(xe);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            s.skip(&format!("{child} 扩展属性"), err)?;
                        }
                    }
                }
                s.push(e)?;
                for xe in xattr_entries {
                    s.push(xe)?;
                }
            }
        }
        if want_deleted {
            let live_paths: HashSet<String> = s
                .catalog
                .entries
                .iter()
                .filter(|e| !e.deleted)
                .map(|e| e.path.clone())
                .collect();
            if let Err(err) =
                self.scan_deleted(s, &live_inodes, &live_paths, &live_dir_paths, &stale_names)
            {
                if err.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(err);
                }
                s.warn(format!("XFS 删除记录扫描部分跳过 · {err}"));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_inobt<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        ag: u64,
        ag_base: u64,
        ag_len_blocks: u64,
        blkno: u64,
        expected_level: u16,
        seen: &mut HashSet<u64>,
        chunks: &mut Vec<(u32, u64)>, // (startino_in_ag, free_mask)
    ) -> io::Result<()> {
        check(s.stop)?;
        if blkno == 0 || blkno >= ag_len_blocks || seen.len() >= 16384 || !seen.insert(blkno) {
            return Ok(());
        }
        let off = add(ag_base, mul(blkno, self.block)?)?;
        let b = s.read(off, self.block as usize)?;
        let hdr_len = if self.v5 {
            if !matches!(&b[..4], b"IAB3" | b"FIB3") || b.len() < 56 {
                return Ok(());
            }
            if verify_crc(&b, 52).is_err() || b[32..48] != self.uuid || be32(&b, 48) as u64 != ag {
                return Ok(());
            }
            56usize
        } else {
            if !matches!(&b[..4], b"IABT" | b"FIBT") || b.len() < 16 {
                return Ok(());
            }
            16usize
        };
        let level = be16(&b, 4);
        let numrecs = be16(&b, 6) as usize;
        if level != expected_level {
            return Ok(());
        }
        if level == 0 {
            let maxrecs = (b.len() - hdr_len) / 16;
            for i in 0..numrecs.min(maxrecs) {
                let rec = hdr_len + i * 16;
                let startino = be32(&b, rec);
                let free_mask = be64(&b, rec + 8);
                if chunks.len() < 32768 {
                    chunks.push((startino, free_mask));
                }
            }
        } else {
            let maxrecs = (b.len() - hdr_len) / 8;
            let ptr_base = hdr_len + maxrecs * 4;
            for i in 0..numrecs.min(maxrecs) {
                let child = be32(&b, ptr_base + i * 4) as u64;
                self.walk_inobt(
                    s,
                    ag,
                    ag_base,
                    ag_len_blocks,
                    child,
                    level - 1,
                    seen,
                    chunks,
                )?;
            }
        }
        Ok(())
    }

    fn load_ag_free_tables<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
    ) -> io::Result<Vec<Option<Vec<(u64, u64)>>>> {
        let mut out = Vec::with_capacity(self.agcount as usize);
        for ag in 0..self.agcount {
            check(s.stop)?;
            let ag_start_blk = mul(ag, self.agblocks)?;
            let ag_len_blocks = (self.blocks - ag_start_blk).min(self.agblocks);
            let ag_base = mul(ag_start_blk, self.block)?;
            let res: io::Result<Vec<(u64, u64)>> = (|| {
                let agf = s.read(add(ag_base, self.sector)?, self.sector as usize)?;
                require(
                    agf.len() >= 256
                        && &agf[..4] == b"XAGF"
                        && be32(&agf, 8) as u64 == ag
                        && be32(&agf, 12) as u64 == ag_len_blocks,
                    "AGF 无效",
                )?;
                if self.v5 {
                    verify_crc(&agf, 216)?;
                    require(agf[64..80] == self.uuid, "AGF UUID 不符")?;
                }
                let bno_root = be32(&agf, 16) as u64;
                let bno_level = be32(&agf, 28);
                require((1..=12).contains(&bno_level), "AGF 高度无效")?;
                let mut seen = HashSet::new();
                let mut prot = Vec::new();
                let mut free_runs = Vec::new();
                self.walk_bno_tree(
                    s,
                    ag,
                    ag_base,
                    ag_len_blocks,
                    bno_root,
                    (bno_level - 1) as u16,
                    &mut seen,
                    &mut prot,
                    &mut free_runs,
                )?;
                Ok(free_runs)
            })();
            match res {
                Ok(v) => out.push(Some(v)),
                Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                Err(_) => out.push(None),
            }
        }
        Ok(out)
    }

    fn score_xfs_extents(
        &self,
        records: &[(u64, u64, u64, bool)],
        file_size: u64,
        ag_free: &[Option<Vec<(u64, u64)>>],
    ) -> RecoveryHealth {
        let mut total_blocks = 0u64;
        let mut conflicted = 0u64;
        let mut first_conflicted = false;
        let mut saw_first = false;
        let mut unknown_ag = false;
        for &(logical, physical, count, unwritten) in records {
            if unwritten || mul(logical, self.block).is_ok_and(|p| p >= file_size) {
                continue;
            }
            let ag = (physical >> self.aglog) as usize;
            let start = physical & ((1u64 << self.aglog) - 1);
            let Some(Some(free_runs)) = ag_free.get(ag) else {
                unknown_ag = true;
                continue;
            };
            let need = ((file_size.saturating_sub(logical * self.block)).div_ceil(self.block))
                .min(count);
            for d in 0..need {
                let blk = start + d;
                let idx = free_runs.partition_point(|&(fs, fc)| fs + fc <= blk);
                let is_free = idx < free_runs.len() && free_runs[idx].0 <= blk;
                let busy = !is_free;
                if !saw_first {
                    first_conflicted = busy;
                    saw_first = true;
                }
                if busy {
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
        if total_blocks == 0 && unknown_ag {
            return RecoveryHealth::unknown("XFS 分配组空闲树校验未通过，无法评估覆盖风险");
        }
        RecoveryHealth::from_conflicts(total_blocks, conflicted, first_conflicted, false, "块")
    }

    fn scan_deleted<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        live_inodes: &HashSet<u64>,
        live_paths: &HashSet<String>,
        live_dir_paths: &HashMap<u64, String>,
        stale_names: &HashMap<u32, (String, String)>,
    ) -> io::Result<()> {
        struct DeletedCand {
            kind: u16,
            mode: u16,
            size: u64,
            modified: String,
            created: String,
            accessed: String,
            meta_abs: Option<u64>,
            inline: Option<Vec<u8>>,
            extents: Vec<(u64, u64, u64, bool)>,
            source_note: &'static str,
        }

        let ag_free = self.load_ag_free_tables(s)?;
        let mut cands: HashMap<u64, DeletedCand> = HashMap::new();
        let mut log_dir_names: HashMap<u64, (u64, String)> = HashMap::new();

        // Layer A: Inspect allocated inode chunks from every AG's XAGI (IABT/IAB3) for
        // deleted/unlinked inodes that still retain extents or inline payload on disk.
        let ag_ino_shift = self.aglog + self.inopblog;
        for ag in 0..self.agcount {
            check(s.stop)?;
            let ag_start_blk = mul(ag, self.agblocks)?;
            let ag_len_blocks = (self.blocks - ag_start_blk).min(self.agblocks);
            let ag_base = mul(ag_start_blk, self.block)?;
            let Ok(agi) = s.read(add(ag_base, self.sector * 2)?, self.sector as usize) else {
                continue;
            };
            if agi.len() < 128 || &agi[..4] != b"XAGI" || be32(&agi, 8) as u64 != ag {
                continue;
            }
            if self.v5 && (verify_crc(&agi, 320.min(agi.len().saturating_sub(4))).is_err() && agi.len() >= 336) {
                // XAGI v5 CRC is at offset 320; accept if UUID matches at offset 304.
                if agi[304..320] != self.uuid {
                    continue;
                }
            }
            let ino_root = be32(&agi, 20) as u64;
            let ino_level = be32(&agi, 24);
            let mut chunks = Vec::new();
            if (1..=12).contains(&ino_level) {
                let mut seen = HashSet::new();
                let _ = self.walk_inobt(
                    s,
                    ag,
                    ag_base,
                    ag_len_blocks,
                    ino_root,
                    (ino_level - 1) as u16,
                    &mut seen,
                    &mut chunks,
                );
            }
            for (startino, _free_mask) in chunks.into_iter().take(4096) {
                check(s.stop)?;
                for bit in 0..64u64 {
                    let ag_ino = u64::from(startino) + bit;
                    let id = (ag << ag_ino_shift) | ag_ino;
                    if live_inodes.contains(&id) {
                        continue;
                    }
                    let Ok(node) = self.node(s, id) else {
                        continue;
                    };
                    let is_deleted_like = node.mode == 0 || node.nlink == 0;
                    if !is_deleted_like && node.kind != 8 && node.kind != 10 {
                        continue;
                    }
                    // Case A1: inode still carries explicit nextents > 0 and size > 0 (e.g. unlinked/v4/partial wipe).
                    if node.size > 0 && node.format == 1 && node.size <= node.fork.len() as u64 {
                        cands.insert(
                            id,
                            DeletedCand {
                                kind: if node.kind == 10 { 10 } else { 8 },
                                mode: node.mode,
                                size: node.size,
                                modified: node.modified,
                                created: node.created,
                                accessed: node.accessed,
                                meta_abs: Some(node.off),
                                inline: Some(node.fork[..node.size as usize].to_vec()),
                                extents: Vec::new(),
                                source_note: "XFS 已释放 inode 内联数据",
                            },
                        );
                    } else if node.size > 0 && node.extents > 0 && matches!(node.format, 2 | 3) {
                        if let Ok(recs) =
                            self.collect_extents(s, node.id, node.format, node.extents, &node.fork)
                        {
                            if !recs.is_empty() {
                                cands.insert(
                                    id,
                                    DeletedCand {
                                        kind: if node.kind == 10 { 10 } else { 8 },
                                        mode: node.mode,
                                        size: node.size,
                                        modified: node.modified,
                                        created: node.created,
                                        accessed: node.accessed,
                                        meta_abs: Some(node.off),
                                        inline: None,
                                        extents: recs,
                                        source_note: "XFS 已释放 inode 保留区段",
                                    },
                                );
                            }
                        }
                    } else if is_deleted_like && node.fork.len() >= 16 {
                        // Case A2: check for unzeroed residual 16-byte big-endian bmbt records inside data fork.
                        let mut residual = Vec::new();
                        let mut expected_log = 0u64;
                        for rec in node.fork.chunks_exact(16) {
                            let hi = be64(rec, 0);
                            let lo = be64(rec, 8);
                            if hi == 0 && lo == 0 {
                                break;
                            }
                            let logical = (hi >> 9) & ((1 << 54) - 1);
                            let phys = ((hi & 511) << 43) | (lo >> 21);
                            let cnt = lo & 0x1fffff;
                            let unw = hi >> 63 != 0;
                            if cnt == 0
                                || logical < expected_log
                                || self.block_off(phys, cnt).is_err()
                            {
                                residual.clear();
                                break;
                            }
                            residual.push((logical, phys, cnt, unw));
                            expected_log = logical + cnt;
                        }
                        if !residual.is_empty() {
                            let est_size = if node.size > 0 {
                                node.size
                            } else {
                                expected_log * self.block
                            };
                            cands.insert(
                                id,
                                DeletedCand {
                                    kind: 8,
                                    mode: node.mode,
                                    size: est_size,
                                    modified: node.modified,
                                    created: node.created,
                                    accessed: node.accessed,
                                    meta_abs: Some(node.off),
                                    inline: None,
                                    extents: residual,
                                    source_note: "XFS 已释放 inode 残余区段",
                                },
                            );
                        }
                    }
                }
            }
        }

        // Layer B: Scan the internal XFS journal (when present) for committed pre-deletion
        // `XFS_LI_INODE` (0x123b) log items carrying the intact file size and big-endian extents
        // for inodes that Linux `xfs_ifree` subsequently zeroed on disk.
        if self.logstart != 0 && self.logblocks > 0 {
            if let Ok(log_off) = self.block_off(self.logstart, self.logblocks) {
                let log_total = mul(self.logblocks, self.block).unwrap_or(0).min(64 << 20);
                let chunk_sz = (1usize << 20).min(log_total as usize);
                let overlap = 4096usize;
                let mut pos = 0u64;
                while pos < log_total {
                    check(s.stop)?;
                    let read_len = ((log_total - pos) as usize).min(chunk_sz);
                    let Ok(buf) = s.read(log_off + pos, read_len) else {
                        break;
                    };
                    let mut i = 0usize;
                    let core_len = if self.v5 { 176usize } else { 96usize };
                    while i + 56 + 12 + core_len <= buf.len() {
                        // Look for little-endian XFS_LI_INODE (0x123b) with CORE(1) and DEXT(4) or DDATA(2).
                        if buf[i] == 0x3b && buf[i + 1] == 0x12 {
                            let ilf_size = le16(&buf, i + 2);
                            let ilf_fields = le32(&buf, i + 4);
                            let ilf_dsize = le16(&buf, i + 10) as usize;
                            let ilf_ino = le64(&buf, i + 16);
                            let has_core = ilf_fields & 1 != 0;
                            let has_dext = ilf_fields & 4 != 0;
                            let has_ddata = ilf_fields & 2 != 0;
                            if (2..=4).contains(&ilf_size)
                                && has_core
                                && (has_dext || has_ddata)
                                && ilf_ino != 0
                                && self.inode_off(ilf_ino).is_ok()
                            {
                                let core_at = i + 56 + 12;
                                let core = &buf[core_at..core_at + core_len];
                                let magic = le16(core, 0);
                                let mode = le16(core, 2);
                                let ver = core[4];
                                let fmt = core[5];
                                let size = le64(core, 56);
                                let nextents = le32(core, 76) as u64;
                                let mkind = mode >> 12;
                                let ver_ok = if self.v5 {
                                    ver == 3
                                        && le64(core, 152) == ilf_ino
                                        && core[160..176] == self.uuid
                                } else {
                                    matches!(ver, 1 | 2)
                                };
                                let ext_at = core_at + core_len + 12;
                                if magic == 0x494e
                                    && ver_ok
                                    && mkind == 4
                                    && has_ddata
                                    && fmt == 1
                                    && ilf_dsize >= 6
                                    && ext_at + ilf_dsize <= buf.len()
                                {
                                    let sf_len = if size >= 6 && size <= ilf_dsize as u64 {
                                        size as usize
                                    } else {
                                        ilf_dsize
                                    };
                                    let mut slots = Vec::new();
                                    if self
                                        .short_dir(&buf[ext_at..ext_at + sf_len], &mut slots, 256)
                                        .is_ok()
                                    {
                                        for sl in slots {
                                            if !live_inodes.contains(&sl.id)
                                                && log_dir_names.len() < 100_000
                                            {
                                                log_dir_names
                                                    .entry(sl.id)
                                                    .or_insert((ilf_ino, sl.name));
                                            }
                                        }
                                    }
                                } else if magic == 0x494e
                                    && ver_ok
                                    && !live_inodes.contains(&ilf_ino)
                                    && matches!(mkind, 8 | 10)
                                    && size > 0
                                    && size <= 64u64 << 30
                                {
                                    if has_dext
                                        && fmt == 2
                                        && ilf_dsize >= 16
                                        && ilf_dsize.is_multiple_of(16)
                                        && nextents > 0
                                        && (nextents as usize) * 16 == ilf_dsize
                                        && ext_at + ilf_dsize <= buf.len()
                                    {
                                        let mut tree = ExtentTree {
                                            fs: self,
                                            owner: ilf_ino,
                                            limit: nextents as usize,
                                            records: Vec::new(),
                                            seen: HashSet::new(),
                                        };
                                        if tree
                                            .leaf(&buf[ext_at..ext_at + ilf_dsize], nextents as usize)
                                            .is_ok()
                                            && tree.records.iter().all(|&(_, p, c, _)| {
                                                c > 0 && self.block_off(p, c).is_ok()
                                            })
                                        {
                                            let flags2 = if self.v5 { le64(core, 120) } else { 0 };
                                            let sec = |o| {
                                                if flags2 & 8 != 0 {
                                                    (le64(core, o) / 1_000_000_000) as i64
                                                        - 2_147_483_648
                                                } else {
                                                    le32(core, o) as i32 as i64
                                                }
                                            };
                                            let replace = cands.get(&ilf_ino).is_none_or(|old| {
                                                tree.records.len() >= old.extents.len()
                                                    && size >= old.size
                                            });
                                            if replace {
                                                let meta_abs =
                                                    s.part.abs(log_off + pos + i as u64, 56).ok();
                                                cands.insert(
                                                    ilf_ino,
                                                    DeletedCand {
                                                        kind: mkind,
                                                        mode,
                                                        size,
                                                        modified: utc(sec(40)),
                                                        created: if self.v5 {
                                                            utc(sec(144))
                                                        } else {
                                                            String::new()
                                                        },
                                                        accessed: utc(sec(32)),
                                                        meta_abs,
                                                        inline: None,
                                                        extents: tree.records,
                                                        source_note:
                                                            "XFS 内部日志历史 inode 事务记录",
                                                    },
                                                );
                                            }
                                        }
                                    } else if has_ddata
                                        && fmt == 1
                                        && ilf_dsize > 0
                                        && size <= ilf_dsize as u64
                                        && ext_at + ilf_dsize <= buf.len()
                                    {
                                        let meta_abs =
                                            s.part.abs(log_off + pos + i as u64, 56).ok();
                                        cands.entry(ilf_ino).or_insert(DeletedCand {
                                            kind: mkind,
                                            mode,
                                            size,
                                            modified: String::new(),
                                            created: String::new(),
                                            accessed: String::new(),
                                            meta_abs,
                                            inline: Some(
                                                buf[ext_at..ext_at + size as usize].to_vec(),
                                            ),
                                            extents: Vec::new(),
                                            source_note: "XFS 内部日志历史内联数据",
                                        });
                                    }
                                }
                            }
                        }
                        i += 4;
                    }
                    if pos + read_len as u64 >= log_total {
                        break;
                    }
                    pos += (read_len - overlap.min(read_len - 1)) as u64;
                }
            }
        }

        // Emit recovered deleted candidates sorted by inode id, associating original filenames
        // from directory free-space stale entries when available.
        let mut ids: Vec<u64> = cands.keys().copied().collect();
        ids.sort_unstable();
        let mut used_stale = HashSet::new();
        let mut found_any = 0usize;

        let resolve_log_path = |id: u64| -> Option<String> {
            let mut parts = Vec::new();
            let mut cur = id;
            let mut seen_chain = HashSet::new();
            for _ in 0..64 {
                if !seen_chain.insert(cur) {
                    break;
                }
                let &(parent, ref name) = log_dir_names.get(&cur)?;
                parts.push(name.clone());
                if let Some(dir_path) = live_dir_paths.get(&parent) {
                    parts.reverse();
                    return Some(if dir_path.is_empty() {
                        format!("/{}", parts.join("/"))
                    } else {
                        format!("{dir_path}/{}", parts.join("/"))
                    });
                }
                if parent == cur {
                    break;
                }
                cur = parent;
            }
            if parts.is_empty() {
                None
            } else {
                parts.reverse();
                Some(format!("/[已删除]/{}", parts.join("/")))
            }
        };

        for id in ids {
            check(s.stop)?;
            let cand = &cands[&id];
            let lo32 = (id & 0xffff_ffff) as u32;
            let path = if let Some((parent, name)) = stale_names.get(&lo32) {
                used_stale.insert(lo32);
                let p = if parent.is_empty() {
                    format!("/{name}")
                } else {
                    format!("{parent}/{name}")
                };
                if live_paths.contains(&p) {
                    format!("{parent}/[已删除_{id}]_{name}")
                } else {
                    p
                }
            } else if let Some(p) = resolve_log_path(id) {
                if live_paths.contains(&p) {
                    format!("/[已删除_{id}]{p}")
                } else {
                    p
                }
            } else {
                format!("/[已删除]/inode_{id}")
            };

            let mut e = Entry::new(path, false, true, cand.size, cand.meta_abs);
            e.modified = cand.modified.clone();
            e.created = cand.created.clone();
            e.accessed = cand.accessed.clone();
            e.attributes = posix_mode(cand.mode);
            e.annotate(cand.source_note);
            if cand.kind == 10 {
                e.annotate("符号链接，仅导出链接文本");
            }

            if let Some(inline_data) = &cand.inline {
                let mut m = Map::new(1);
                m.inline(inline_data.clone())?;
                e.set_data(m.finish(cand.size)?);
                e.set_recovery(RecoveryHealth::resident(cand.source_note));
            } else {
                let mut map = Map::new(s.opt.max_fragments);
                let mut valid = !cand.extents.is_empty();
                let mut last_end = 0u64;
                for &(logical, physical, count, unwritten) in &cand.extents {
                    if logical < last_end {
                        valid = false;
                        break;
                    }
                    last_end = logical.saturating_add(count);
                    let Ok(offset) = self.block_off(physical, count) else {
                        valid = false;
                        break;
                    };
                    let Ok(len) = mul(count, self.block) else {
                        valid = false;
                        break;
                    };
                    let Ok(pos) = mul(logical, self.block) else {
                        valid = false;
                        break;
                    };
                    if pos >= cand.size {
                        continue;
                    }
                    if map.pad_to(pos).is_err() {
                        valid = false;
                        break;
                    }
                    let ok = if unwritten {
                        map.zero(len).is_ok()
                    } else {
                        map.disk(s.part, offset, len).is_ok()
                    };
                    if !ok {
                        valid = false;
                        break;
                    }
                }
                if valid && map.mapped < cand.size && map.pad_to(cand.size).is_err() {
                    valid = false;
                }
                if valid {
                    if let Ok(finished) = map.finish(cand.size) {
                        let health = self.score_xfs_extents(&cand.extents, cand.size, &ag_free);
                        let attach = health.conflicted_units == 0 || s.opt.allow_overwritten;
                        if health.conflicted_units > 0 && !health.reason.is_empty() {
                            e.annotate(&health.reason);
                        }
                        e.set_recovery(health);
                        if attach {
                            e.set_data(finished);
                        }
                    } else {
                        e.set_recovery(RecoveryHealth::metadata_only("XFS 已删区段映射异常"));
                    }
                } else {
                    e.set_recovery(RecoveryHealth::metadata_only("XFS 已删文件区段不完整"));
                }
            }
            s.push(e)?;
            found_any += 1;
        }

        // Also surface any directory-block stale entries whose inode extents were completely wiped.
        let mut stale_only: Vec<(&u32, &(String, String))> = stale_names
            .iter()
            .filter(|(k, _)| !used_stale.contains(*k) && !live_inodes.contains(&(u64::from(**k))))
            .collect();
        stale_only.sort_by_key(|(k, _)| **k);
        for (&ino_lo, (parent, name)) in stale_only {
            check(s.stop)?;
            let path = if parent.is_empty() {
                format!("/{name}")
            } else {
                format!("{parent}/{name}")
            };
            if live_paths.contains(&path) {
                continue;
            }
            let mut e = Entry::new(path, false, true, 0, None);
            e.annotate(format!(
                "XFS 目录块空闲区残留记录 (inode #{ino_lo}，磁盘区段已清空)"
            ));
            e.set_recovery(RecoveryHealth::metadata_only(
                "仅目录块残留文件名，inode 区段已被内核清空",
            ));
            s.push(e)?;
            found_any += 1;
        }

        if found_any > 0 {
            s.detail("找回已删除 XFS 项", found_any);
        }
        Ok(())
    }

    fn walk_bno_tree<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        ag: u64,
        ag_base: u64,
        ag_len_blocks: u64,
        blkno: u64,
        expected_level: u16,
        seen: &mut HashSet<u64>,
        protected_blocks: &mut Vec<u64>,
        free_runs: &mut Vec<(u64, u64)>,
    ) -> io::Result<()> {
        check(s.stop)?;
        require(
            blkno > 0
                && blkno < ag_len_blocks
                && seen.len() < 131_072
                && seen.insert(blkno),
            "XFS 空闲空间 B+ 树节点越界或存在环路",
        )?;
        protected_blocks.push(blkno);
        let off = add(ag_base, mul(blkno, self.block)?)?;
        let b = s.read(off, self.block as usize)?;
        let hdr_len = if self.v5 {
            require(&b[..4] == b"AB3B" && b.len() >= 56, "XFS v5 空闲树节点标识无效")?;
            verify_crc(&b, 52)?;
            require(
                be64(&b, 16) == off / 512
                    && b[32..48] == self.uuid
                    && be32(&b, 48) as u64 == ag,
                "XFS v5 空闲树节点归属或地址不符",
            )?;
            56usize
        } else {
            require(&b[..4] == b"ABTB" && b.len() >= 16, "XFS v4 空闲树节点标识无效")?;
            16usize
        };
        let level = be16(&b, 4);
        let numrecs = be16(&b, 6) as usize;
        require(level == expected_level, "XFS 空闲树节点层级不符")?;
        let maxrecs = (b.len() - hdr_len) / 8;
        require(numrecs <= maxrecs, "XFS 空闲树记录数越界")?;
        if level == 0 {
            for i in 0..numrecs {
                let rec = hdr_len + i * 8;
                let start = be32(&b, rec) as u64;
                let count = be32(&b, rec + 4) as u64;
                require(
                    start > 0
                        && count > 0
                        && add(start, count)? <= ag_len_blocks
                        && free_runs.last().is_none_or(|&(ps, pc)| start >= ps + pc),
                    "XFS 空闲区段越界、重叠或失序",
                )?;
                free_runs.push((start, count));
            }
        } else {
            require(numrecs > 0, "XFS 空闲树内部节点为空")?;
            let ptr_base = hdr_len + maxrecs * 4;
            for i in 0..numrecs {
                let child = be32(&b, ptr_base + i * 4) as u64;
                self.walk_bno_tree(
                    s,
                    ag,
                    ag_base,
                    ag_len_blocks,
                    child,
                    level - 1,
                    seen,
                    protected_blocks,
                    free_runs,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        if self.needs_repair {
            a.warn("XFS 超级块标记需要修复，完整保留分区");
            return Ok(());
        }
        // Protect internal journal blocks if present.
        if self.logstart != 0 && self.logblocks > 0 {
            let log_off = self.block_off(self.logstart, self.logblocks)?;
            let log_len = mul(self.logblocks, self.block)?;
            a.protect(s.part.abs(log_off, log_len)?, log_len)?;
        }

        let mut ag_failures = 0usize;
        for ag in 0..self.agcount {
            check(s.stop)?;
            a.progress(ag, self.agcount);
            let ag_start_blk = mul(ag, self.agblocks)?;
            let ag_len_blocks = (self.blocks - ag_start_blk).min(self.agblocks);
            let ag_base = mul(ag_start_blk, self.block)?;
            let ag_bytes = mul(ag_len_blocks, self.block)?;
            // Protect AG headers (first 4 sectors, rounded up to at least 1 block).
            let hdr_protect = (self.sector * 4).max(self.block).min(ag_bytes);
            a.protect(s.part.abs(ag_base, hdr_protect)?, hdr_protect)?;

            let agf_res: io::Result<(Vec<u64>, Vec<(u64, u64)>)> = (|| {
                let agf = s.read(add(ag_base, self.sector)?, self.sector as usize)?;
                require(
                    agf.len() >= 256
                        && &agf[..4] == b"XAGF"
                        && be32(&agf, 4) == 1
                        && be32(&agf, 8) as u64 == ag
                        && be32(&agf, 12) as u64 == ag_len_blocks,
                    "XFS AGF 头参数异常",
                )?;
                if self.v5 {
                    verify_crc(&agf, 216)?;
                    require(agf[64..80] == self.uuid, "XFS AGF UUID 不符")?;
                }
                let bno_root = be32(&agf, 16) as u64;
                let bno_level = be32(&agf, 28);
                let freeblks = be32(&agf, 52) as u64;
                require((1..=12).contains(&bno_level), "XFS AGF 空闲树高度异常")?;

                let mut protected = Vec::new();
                // Protect AGFL free-list blocks conservatively.
                let flfirst = be32(&agf, 40) as usize;
                let flcount = be32(&agf, 48) as usize;
                if flcount > 0 {
                    let agfl = s.read(add(ag_base, self.sector * 3)?, self.sector as usize)?;
                    let (fl_start, fl_cap) = if self.v5 && &agfl[..4] == b"XAFL" {
                        verify_crc(&agfl, 32)?;
                        require(
                            be32(&agfl, 4) as u64 == ag && agfl[8..24] == self.uuid,
                            "XFS AGFL 归属不符",
                        )?;
                        (36usize, (agfl.len() - 36) / 4)
                    } else {
                        (0usize, agfl.len() / 4)
                    };
                    if fl_cap > 0 && flcount <= fl_cap {
                        for k in 0..flcount {
                            let idx = (flfirst + k) % fl_cap;
                            let blk = be32(&agfl, fl_start + idx * 4) as u64;
                            if blk < ag_len_blocks {
                                protected.push(blk);
                            }
                        }
                    }
                }

                let mut seen = HashSet::new();
                let mut free_runs = Vec::new();
                self.walk_bno_tree(
                    s,
                    ag,
                    ag_base,
                    ag_len_blocks,
                    bno_root,
                    (bno_level - 1) as u16,
                    &mut seen,
                    &mut protected,
                    &mut free_runs,
                )?;
                let sum: u64 = free_runs.iter().map(|&(_, c)| c).sum();
                require(sum == freeblks, "XFS AGF 空闲块计数与 B+ 树总和不符")?;
                Ok((protected, free_runs))
            })();

            match agf_res {
                Ok((protected, free_runs)) => {
                    for blk in protected {
                        let off = add(ag_base, mul(blk, self.block)?)?;
                        a.protect(s.part.abs(off, self.block)?, self.block)?;
                    }
                    for (start, count) in free_runs {
                        let off = add(ag_base, mul(start, self.block)?)?;
                        let len = mul(count, self.block)?;
                        a.free(off, len)?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                Err(_) => {
                    ag_failures += 1;
                }
            }
        }
        if ag_failures > 0 {
            a.warn(format!(
                "XFS 有 {ag_failures} 个分配组的空闲树校验未通过，对应分配组已完整保留"
            ));
        }
        a.progress(self.agcount, self.agcount);
        Ok(())
    }
}

fn slot(out: &mut Vec<Slot>, id: u64, name: &[u8], limit: usize) -> io::Result<()> {
    require(id != 0 && !name.contains(&0), "XFS 目录项 inode 或名称无效")?;
    if let Some(name) = component(&String::from_utf8_lossy(name)) {
        if out.len() < limit {
            out.push(Slot { id, name });
        }
    }
    Ok(())
}

struct ExtentTree<'a> {
    fs: &'a Xfs,
    owner: u64,
    limit: usize,
    records: Vec<(u64, u64, u64, bool)>,
    seen: HashSet<u64>,
}
impl ExtentTree<'_> {
    fn leaf(&mut self, data: &[u8], n: usize) -> io::Result<()> {
        require(
            n <= data.len() / 16 && self.records.len() + n <= self.limit,
            "XFS 数据区段记录数量无效",
        )?;
        for b in data[..n * 16].as_chunks::<16>().0 {
            let hi = be64(b, 0);
            let lo = be64(b, 8);
            self.records.push((
                (hi >> 9) & ((1 << 54) - 1),
                ((hi & 511) << 43) | (lo >> 21),
                lo & 0x1fffff,
                hi >> 63 != 0,
            ));
        }
        Ok(())
    }
    fn branch<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        data: &[u8],
        level: u16,
        n: usize,
    ) -> io::Result<()> {
        let max = data.len() / 16;
        require(n > 0 && n <= max, "XFS 区段树指针数量无效")?;
        for i in 0..n {
            let fsb = be64(data, (max + i) * 8);
            require(
                self.seen.len() < self.limit.saturating_add(12) && self.seen.insert(fsb),
                "XFS 区段树指针重复或过多",
            )?;
            let off = self.fs.block_off(fsb, 1)?;
            let b = s.read(off, self.fs.block as usize)?;
            require(be16(&b, 4) == level - 1, "XFS 区段树节点层次异常")?;
            let start = if self.fs.v5 {
                verify_crc(&b, 64)?;
                require(
                    &b[..4] == b"BMA3"
                        && be64(&b, 24) == off / 512
                        && b[40..56] == self.fs.uuid
                        && be64(&b, 56) == self.owner,
                    "XFS 区段树所属文件或位置不符",
                )?;
                72
            } else {
                require(&b[..4] == b"BMAP", "XFS 区段树标识不符")?;
                24
            };
            let count = be16(&b, 6) as usize;
            if level == 1 {
                self.leaf(&b[start..], count)?;
            } else {
                self.branch(s, &b[start..], level - 1, count)?;
            }
        }
        Ok(())
    }
}
