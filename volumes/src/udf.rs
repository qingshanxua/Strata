//! ECMA-167 / UDF physical partitions. Both regular and extended file entries
//! use the same bounded allocation-descriptor decoder. Bridge discs prefer
//! their UDF view when it can be opened.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Address {
    part: u16,
    lbn: u32,
}
#[derive(Clone, Copy)]
struct Partition {
    base: u64,
    len: u64,
}
pub(super) struct Udf {
    block: u64,
    partitions: Vec<Partition>,
    root: Address,
}
struct Node {
    kind: u8,
    flags: u16,
    size: u64,
    position: u64,
    mode: u16,
    modified: String,
    created: String,
    accessed: String,
    map: Arc<Map>,
}
struct Child {
    address: Option<Address>,
    name: String,
    flags: u8,
    metadata: Option<u64>,
}

fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x8000 != 0 { 0x1021 } else { 0 };
        }
    }
    crc
}
fn tag(b: &[u8], lbn: u32) -> io::Result<u16> {
    require(b.len() >= 16, "UDF 描述符小于标签长度")?;
    let sum = b[..16]
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |acc, (_, v)| acc.wrapping_add(*v));
    require(
        matches!(le16(b, 2), 2 | 3) && sum == b[4] && le32(b, 12) == lbn,
        "UDF 描述符位置、版本或标签校验和错误",
    )?;
    let n = le16(b, 10) as usize;
    require(
        n <= b.len() - 16 && crc16(&b[16..16 + n]) == le16(b, 8),
        "UDF 描述符 CRC 或长度异常",
    )?;
    Ok(le16(b, 0))
}
fn covers(b: &[u8], end: usize) -> io::Result<()> {
    require(16 + le16(b, 10) as usize >= end, "UDF 描述符校验范围不足")
}
fn address(b: &[u8], p: usize) -> io::Result<Address> {
    let len = le32(b, p);
    require(len != 0 && len >> 30 == 0, "UDF 长地址描述符未记录有效数据")?;
    Ok(Address {
        lbn: le32(b, p + 4),
        part: le16(b, p + 8),
    })
}

fn cs0(b: &[u8]) -> io::Result<String> {
    let Some((&kind, text)) = b.split_first() else {
        return Ok(String::new());
    };
    match kind {
        8 => Ok(text.iter().map(|b| char::from(*b)).collect()),
        16 if text.len().is_multiple_of(2) => {
            let units: Vec<_> = text.as_chunks::<2>().0.iter().map(|p| be16(p, 0)).collect();
            Ok(String::from_utf16_lossy(&units))
        }
        _ => Err(unsupported("UDF 名称压缩编码无效")),
    }
}
fn dstring(b: &[u8]) -> io::Result<String> {
    let n = *b.last().unwrap() as usize;
    require(n < b.len(), "UDF 卷标长度异常")?;
    Ok(component(&cs0(&b[..n])?).unwrap_or_default())
}
fn time(b: &[u8], p: usize) -> String {
    let mut stamp = date(
        le16(b, p + 2) as i64,
        b[p + 4] as u32,
        b[p + 5] as u32,
        b[p + 6] as u32,
        b[p + 7] as u32,
        b[p + 8] as u32,
    );
    if stamp.is_empty() {
        return stamp;
    }
    let tz = le16(b, p);
    let offset = ((tz << 4) as i16) >> 4;
    if tz >> 12 == 0 || (tz >> 12 == 1 && offset == 0) {
        stamp.push_str(" UTC");
    } else if tz >> 12 == 1 && (-1440..=1440).contains(&offset) {
        let abs = offset.unsigned_abs();
        stamp.push_str(&format!(
            " UTC{}{:02}:{:02}",
            if offset < 0 { "-" } else { "+" },
            abs / 60,
            abs % 60
        ));
    }
    stamp
}

pub(super) fn recognized<R: Read + Seek>(s: &mut Source<'_, R>) -> io::Result<bool> {
    for i in 16..48u64 {
        let off = i * 2048;
        if off + 7 > s.part.len {
            break;
        }
        let sig = s.read(off, 7)?;
        if matches!(&sig[1..6], b"NSR02" | b"NSR03") {
            return Ok(true);
        }
        if &sig[1..6] == b"TEA01" {
            break;
        }
    }
    Ok(false)
}

pub(super) fn open<R: Read + Seek>(s: &mut Source<'_, R>) -> io::Result<(Udf, VolumeInfo)> {
    let mut failure = None;
    for block in [2048u64, 512, 4096, 1024, 8192, 16384, 32768] {
        let blocks = s.part.len / block;
        if blocks <= 256 || blocks > u32::MAX as u64 + 1 {
            continue;
        }
        for at in [256, blocks - 1, blocks - 257] {
            let b = s.read(at * block, 512)?;
            if le16(&b, 0) != 2 || tag(&b, at as u32).ok() != Some(2) || covers(&b, 32).is_err() {
                continue;
            }
            for i in [16, 24] {
                let lba = le32(&b, i + 4);
                let length = le32(&b, i);
                match sequence(s, block, lba, length) {
                    Ok((v, mut info)) => {
                        if at != 256 || i != 16 {
                            info.details.push((
                                "备用元数据".into(),
                                format!("使用块 {at} 的锚点，描述符序列起于块 {lba}"),
                            ));
                        }
                        return Ok((v, info));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                    Err(e) => {
                        if failure.is_none() {
                            failure = Some(e);
                        }
                    }
                }
            }
        }
    }
    Err(failure.unwrap_or_else(|| invalid("UDF 未找到校验通过的卷描述符锚点")))
}

fn sequence<R: Read + Seek>(
    s: &mut Source<'_, R>,
    block: u64,
    lba: u32,
    length: u32,
) -> io::Result<(Udf, VolumeInfo)> {
    let n = length as u64 / block;
    require(
        (1..=4096).contains(&n)
            && length as u64 == n * block
            && (lba as u64 + n) * block <= s.part.len,
        "UDF 卷描述符序列范围无效",
    )?;
    let mut table = HashMap::new();
    let mut logical = None;
    for i in 0..n {
        let at = lba
            .checked_add(i as u32)
            .ok_or_else(|| invalid("UDF 卷描述符块号溢出"))?;
        let b = s.read(at as u64 * block, block as usize)?;
        match tag(&b, at)? {
            5 => {
                covers(&b, 196)?;
                require(
                    le16(&b, 20) & 1 != 0 && matches!(&b[25..31], b"+NSR02" | b"+NSR03"),
                    "UDF 分区内容标识无效",
                )?;
                let base = le32(&b, 188) as u64 * block;
                let len = le32(&b, 192) as u64 * block;
                require(len > 0 && add(base, len)? <= s.part.len, "UDF 物理分区越界")?;
                let id = le16(&b, 22);
                require(
                    table.insert(id, Partition { base, len }).is_none(),
                    "UDF 存在多套分区描述符",
                )?;
            }
            6 => {
                covers(&b, 440)?;
                require(logical.replace(b).is_none(), "UDF 存在多个逻辑卷")?;
            }
            8 => break,
            1 | 4 | 7 => {}
            _ => return Err(unsupported("UDF 卷描述符类型未支持")),
        }
    }
    let b = logical.ok_or_else(|| invalid("UDF 缺少逻辑卷描述符"))?;
    require(
        le32(&b, 212) as u64 == block && &b[217..236] == b"*OSTA UDF Compliant",
        "UDF 域标识或逻辑块大小不符",
    )?;
    let size = le32(&b, 264) as usize;
    let count = le32(&b, 268) as usize;
    require(
        size <= b.len() - 440 && count > 0 && count <= size / 2,
        "UDF 分区映射表长度异常",
    )?;
    covers(&b, 440 + size)?;
    let mut partitions = Vec::new();
    let mut p = 440;
    for _ in 0..count {
        require(p + 2 <= 440 + size, "UDF 分区映射表被截断")?;
        if b[p] != 1 {
            return Err(unsupported("UDF 虚拟、稀疏替换或元数据分区映射暂未支持"));
        }
        require(
            b[p + 1] == 6 && p + 6 <= 440 + size && le16(&b, p + 2) == 1,
            "UDF 物理分区映射无效",
        )?;
        let key = le16(&b, p + 4);
        partitions.push(
            *table
                .get(&key)
                .ok_or_else(|| invalid("UDF 找不到对应物理分区"))?,
        );
        p += 6;
    }
    require(p == 440 + size, "UDF 分区映射数量与长度不符")?;
    let fsd = address(&b, 248)?;
    let mut v = Udf {
        block,
        partitions,
        root: fsd,
    };
    let set = v.block(s, fsd)?;
    require(tag(&set, fsd.lbn)? == 256, "UDF 文件集描述符标识无效")?;
    covers(&set, 416)?;
    v.root = address(&set, 400)?;
    v.offset(v.root, block)?;
    let rev = le16(&b, 240);
    let info = VolumeInfo {
        fs: "UDF".into(),
        label: dstring(&b[84..212])?,
        block_size: block as u32,
        bytes: s.part.len,
        details: vec![
            (
                "UDF 版本".into(),
                format!("{:x}.{:02x}", rev >> 8, rev & 255),
            ),
            ("物理分区映射数".into(), count.to_string()),
            ("文件集起始块".into(), fsd.lbn.to_string()),
            ("根目录控制块".into(), v.root.lbn.to_string()),
        ],
    };
    Ok((v, info))
}

impl Udf {
    fn partition(&self, key: u16) -> io::Result<Partition> {
        self.partitions
            .get(key as usize)
            .copied()
            .ok_or_else(|| invalid("UDF 分区引用编号越界"))
    }
    fn offset(&self, ad: Address, len: u64) -> io::Result<u64> {
        let part = self.partition(ad.part)?;
        let off = ad.lbn as u64 * self.block;
        require(add(off, len)? <= part.len, "UDF 文件区段越过物理分区")?;
        add(part.base, off)
    }
    fn block<R: Read + Seek>(&self, s: &mut Source<'_, R>, ad: Address) -> io::Result<Vec<u8>> {
        s.read(self.offset(ad, self.block)?, self.block as usize)
    }
    fn mapping<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        addr: Address,
        kind: u16,
        size: u64,
        desc: &[u8],
    ) -> io::Result<Arc<Map>> {
        let mut map = Map::new(s.opt.max_fragments);
        if kind == 3 {
            require(size <= desc.len() as u64, "UDF 内联数据不足")?;
            map.inline(desc[..size as usize].to_vec())?;
            return map.finish(size);
        }
        let unit = match kind {
            0 => 8,
            1 => 16,
            2 => 20,
            _ => return Err(unsupported("UDF 数据区段格式无效")),
        };
        let mut raw = desc.to_vec();
        let mut seen = HashSet::new();
        let mut count = 0;
        loop {
            require(raw.len().is_multiple_of(unit), "UDF 数据区段记录不完整")?;
            let mut next = None;
            for (i, b) in raw.chunks_exact(unit).enumerate() {
                check(s.stop)?;
                count += 1;
                require(
                    count <= s.opt.max_fragments.min(1 << 20),
                    "UDF 数据区段数量超过限制",
                )?;
                let word = le32(b, 0);
                let flag = word >> 30;
                let extent = (word & 0x3fff_ffff) as u64;
                if extent == 0 {
                    continue;
                }
                let lbn = le32(b, if kind == 2 { 12 } else { 4 });
                let part = match kind {
                    0 => addr.part,
                    1 => le16(b, 8),
                    _ => le16(b, 16),
                };
                let at = Address { lbn, part };
                if flag == 3 {
                    require(
                        (i + 1) * unit == raw.len() && seen.len() < 4096 && seen.insert(at),
                        "UDF 后续区段描述符引用形成环路或位置异常",
                    )?;
                    next = Some(at);
                    break;
                }
                let info = if kind == 2 { le32(b, 8) as u64 } else { extent };
                let recorded = if flag != 0 {
                    0
                } else if kind == 2 {
                    le32(b, 4) as u64
                } else {
                    extent
                };
                require(
                    info <= extent && recorded <= extent,
                    "UDF 记录长度超过分配区",
                )?;
                if flag != 2 {
                    let physical = self.offset(at, extent)?;
                    map.disk(s.part, physical, recorded.min(info))?;
                }
                map.zero(info.saturating_sub(recorded))?;
            }
            let Some(at) = next else {
                break;
            };
            let block = self.block(s, at)?;
            require(tag(&block, at.lbn)? == 258, "UDF 后续分配描述符标识无效")?;
            let n = le32(&block, 20) as usize;
            require(n <= block.len() - 24, "UDF 后续区段描述符被截断")?;
            covers(&block, 24)?;
            raw = block[24..24 + n].to_vec();
        }
        map.finish(size)
    }

    fn node<R: Read + Seek>(&self, s: &mut Source<'_, R>, addr: Address) -> io::Result<Node> {
        let b = self.block(s, addr)?;
        let (start, clock) = match tag(&b, addr.lbn)? {
            261 => (176, 72),
            266 => (216, 80),
            _ => return Err(unsupported("UDF 非普通或扩展文件记录")),
        };
        require(le16(&b, 20) == 4, "UDF 未支持的控制块策略")?;
        let kind = b[27];
        let flags = le16(&b, 34);
        require(flags & 0x800 == 0, "UDF 转换格式文件未支持")?;
        let size = le64(&b, 56);
        let extra = le32(&b, start - 8) as usize;
        let len = le32(&b, start - 4) as usize;
        require(
            extra <= b.len() - start && len <= b.len() - start - extra,
            "UDF 文件内属性或区段长度越界",
        )?;
        covers(&b, start + extra + len)?;
        let desc = &b[start + extra..start + extra + len];
        let map = self.mapping(s, addr, flags & 7, size, desc)?;
        let p = le32(&b, 44) as u16;
        let mode = (match kind {
            4 => 0o040000,
            5 => 0o100000,
            12 => 0o120000,
            _ => 0,
        }) | (((p >> 10) & 7) << 6)
            | (((p >> 5) & 7) << 3)
            | (p & 7)
            | (if flags & 0x40 != 0 { 0o4000 } else { 0 })
            | (if flags & 0x80 != 0 { 0o2000 } else { 0 })
            | (if flags & 0x100 != 0 { 0o1000 } else { 0 });
        Ok(Node {
            kind,
            flags,
            size,
            position: s.part.abs(self.offset(addr, self.block)?, self.block)?,
            mode,
            created: if start == 216 {
                time(&b, 104)
            } else {
                String::new()
            },
            accessed: time(&b, clock),
            modified: time(&b, clock + 12),
            map,
        })
    }

    fn child<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        addr: Address,
        dir: &Node,
        pos: &mut u64,
    ) -> io::Result<Option<Child>> {
        require(dir.size - *pos >= 38, "UDF 目录末尾记录被截断")?;
        let head = s.map_bytes(&dir.map, *pos, 38)?;
        let imp = le16(&head, 36) as usize;
        let n = head[19] as usize;
        let length = (38 + imp + n).next_multiple_of(4);
        require(
            length <= self.block as usize && length as u64 <= dir.size - *pos,
            "UDF 目录项大小异常",
        )?;
        let b = s.map_bytes(&dir.map, *pos, length)?;
        let actual = dir.map.absolute_at(*pos);
        let lbn = if dir.flags & 7 == 3 {
            addr.lbn
        } else {
            let off = actual.ok_or_else(|| invalid("UDF 目录引用了未记录区段"))? - s.part.start;
            let lbn = le32(&head, 12);
            require(
                self.partitions.iter().any(|p| {
                    off >= p.base
                        && off - p.base < p.len
                        && (off - p.base) / self.block == lbn as u64
                }),
                "UDF 目录标识记录指向其他块",
            )?;
            lbn
        };
        require(tag(&b, lbn)? == 257, "UDF 文件名记录标识无效")?;
        covers(&b, 38 + imp + n)?;
        *pos += length as u64;
        let flags = b[18];
        if flags & 8 != 0 || (flags & 4 != 0 && !s.opt.include_deleted) {
            return Ok(None);
        }
        let name = component(&cs0(&b[38 + imp..38 + imp + n])?)
            .ok_or_else(|| invalid("UDF 目录项名称无效"))?;
        let target = if flags & 4 == 0 {
            Some(address(&b, 20)?)
        } else {
            None
        };
        Ok(Some(Child {
            name,
            address: target,
            flags,
            metadata: actual.or(Some(dir.position)),
        }))
    }

    pub fn scan<R: Read + Seek>(&self, s: &mut Source<'_, R>) -> io::Result<()> {
        let mut queue = VecDeque::from([(self.root, None::<usize>, 0usize)]);
        let mut seen = HashSet::from([self.root]);
        while let Some((addr, index, depth)) = queue.pop_front() {
            let base = index.map_or_else(String::new, |i| s.catalog.entries[i].path.clone());
            let dir = self.node(s, addr)?;
            require(dir.kind == 4, "UDF 目录控制块的类型错误")?;
            let mut pos = 0;
            while pos < dir.size {
                check(s.stop)?;
                let item = match self.child(s, addr, &dir, &mut pos) {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(e) => {
                        s.skip("UDF 目录项", e)?;
                        break;
                    }
                };
                if !s.depth(depth + 1) {
                    break;
                }
                let path = format!("{base}/{}", item.name);
                let Some(address) = item.address else {
                    let mut e = Entry::new(path, item.flags & 2 != 0, true, 0, item.metadata);
                    e.annotate("UDF 已删除的文件名，未使用可能已重分配的控制块");
                    s.push(e)?;
                    continue;
                };
                let node = match self.node(s, address) {
                    Ok(n) => n,
                    Err(e) => {
                        s.skip(&path, e)?;
                        continue;
                    }
                };
                let directory = node.kind == 4;
                if directory != (item.flags & 2 != 0) {
                    s.truncate("UDF 目录与控制块类型不符");
                    continue;
                }
                let mut e = Entry::new(
                    path,
                    directory,
                    false,
                    if directory { 0 } else { node.size },
                    Some(node.position),
                );
                e.modified = node.modified;
                e.accessed = node.accessed;
                e.created = node.created;
                e.attributes = posix_mode(node.mode);
                if item.flags & 1 != 0 {
                    e.annotate("隐藏文件");
                }
                match node.kind {
                    4 => {
                        if seen.insert(address) {
                            queue.push_back((address, Some(s.catalog.entries.len()), depth + 1));
                        } else {
                            s.truncate("UDF 目录有重复或循环引用");
                        }
                    }
                    5 => e.set_data(node.map),
                    12 => {
                        e.annotate("UDF 符号链接，仅导出路径组件的原始编码");
                        e.set_data(node.map);
                    }
                    _ => e.annotate("特殊文件，仅显示元数据"),
                }
                s.push(e)?;
            }
        }
        Ok(())
    }
}
