//! NTFS file record segments, update sequence arrays, mapping pairs,
//! alternate streams, extension records and named deletion candidates.
use super::*;
use std::collections::BTreeMap;

const ID_MASK: u64 = 0x0000_ffff_ffff_ffff;
const SYSTEM_END: u64 = 24;

pub(super) struct Ntfs {
    cluster: u64,
    record: u64,
    mft: Arc<Map>,
    bitmap: Option<Bitmap>,
}
#[derive(Clone, Debug)]
struct Name {
    parent: u64,
    short: bool,
    both: bool,
    value: String,
}
#[derive(Debug)]
enum Value {
    Resident(Vec<u8>),
    Runs(Vec<(Option<u64>, u64)>),
}
#[derive(Debug)]
struct Attr {
    name: String,
    flags: u16,
    first: u64,
    unit: u64,
    size: u64,
    init: u64,
    allocated: u64,
    value: Value,
}
#[derive(Default, Debug)]
struct Record {
    seq: u16,
    base: u64,
    deleted: bool,
    dir: bool,
    meta: Option<u64>,
    reparse: bool,
    names: Vec<Name>,
    streams: Vec<Attr>,
    modified: u64,
    created: u64,
    accessed: u64,
    attrs: u32,
    label: String,
    list: Option<Attr>,
    damaged: bool,
}
impl Record {
    fn short_name(&self, name: &Name) -> String {
        if name.short || name.both {
            return name.value.clone();
        }
        let mut found = None;
        for n in self.names.iter().filter(|n| n.parent == name.parent) {
            if !n.short {
                if n.value != name.value {
                    return String::new();
                }
            } else if found.replace(&n.value).is_some() {
                return String::new();
            }
        }
        found.cloned().unwrap_or_default()
    }
    fn describe(&self, e: &mut Entry) {
        e.modified = timestamp(self.modified);
        e.created = timestamp(self.created);
        e.accessed = timestamp(self.accessed);
        e.attributes = dos_attributes(self.attrs | if self.dir { 0x10 } else { 0 });
    }
    fn cost(&self) -> usize {
        std::mem::size_of::<Record>()
            + self
                .names
                .iter()
                .map(|n| n.value.len() + std::mem::size_of::<Name>())
                .sum::<usize>()
            + self
                .streams
                .iter()
                .chain(self.list.iter())
                .map(|a| {
                    std::mem::size_of::<Attr>()
                        + a.name.len()
                        + match &a.value {
                            Value::Resident(v) => v.len(),
                            Value::Runs(v) => v.capacity() * 24,
                        }
                })
                .sum::<usize>()
    }
    fn accepts(&self, reference: u64) -> bool {
        let seq = (reference >> 48) as u16;
        seq == 0 || seq == self.seq || (self.deleted && seq.wrapping_add(1) == self.seq)
    }
}
fn timestamp(t: u64) -> String {
    if t == 0 {
        String::new()
    } else {
        utc((t / 10_000_000) as i64 - 11_644_473_600)
    }
}

/// Check every sector's update sequence number before replacing its tail bytes.
/// A mismatch can indicate a torn record, which must not be silently combined.
fn fixup(b: &mut [u8]) -> io::Result<()> {
    require(b.len() >= 48 && &b[..4] == b"FILE", "MFT 记录签名无效")?;
    let off = le16(b, 4) as usize;
    let count = le16(b, 6) as usize;
    require(
        off >= 42 && count >= 2 && off + count * 2 <= b.len(),
        "MFT 更新序列数组越界",
    )?;
    let sector = b.len() / (count - 1);
    require(
        sector * (count - 1) == b.len()
            && sector >= 512
            && sector.is_power_of_two()
            && off + count * 2 <= sector - 2,
        "MFT 更新序列步长异常",
    )?;
    let expected = le16(b, off);
    for i in 1..count {
        let tail = i * sector - 2;
        require(le16(b, tail) == expected, "MFT 更新序列不匹配")?;
        b[tail] = b[off + 2 * i];
        b[tail + 1] = b[off + 2 * i + 1];
    }
    Ok(())
}

fn unsigned(b: &[u8]) -> u64 {
    b.iter().rev().fold(0u64, |v, b| (v << 8) | *b as u64)
}
fn signed(b: &[u8]) -> i64 {
    let shift = 64 - b.len() * 8;
    ((unsigned(b) << shift) as i64) >> shift
}

/// Decode NTFS mapping pairs into (optional LCN, number of clusters).
fn pairs(b: &[u8], cap: usize) -> io::Result<Vec<(Option<u64>, u64)>> {
    let mut runs = Vec::new();
    let mut pos = 0;
    let mut lcn = 0i64;
    while pos < b.len() {
        let header = b[pos];
        pos += 1;
        if header == 0 {
            return Ok(runs);
        }
        let n = (header & 15) as usize;
        let k = (header >> 4) as usize;
        require(
            (1..=8).contains(&n) && k <= 8 && pos + n + k <= b.len(),
            "NTFS 数据段编码异常",
        )?;
        let count = unsigned(&b[pos..pos + n]);
        pos += n;
        require(
            count > 0 && runs.len() < cap,
            "NTFS 数据段长度为零或碎片过多",
        )?;
        let start = if k == 0 {
            None
        } else {
            lcn = lcn
                .checked_add(signed(&b[pos..pos + k]))
                .ok_or_else(|| invalid("NTFS 簇偏移溢出"))?;
            require(lcn >= 0, "NTFS 物理簇号为负")?;
            Some(lcn as u64)
        };
        pos += k;
        runs.push((start, count));
    }
    Err(invalid("NTFS 数据段结束标记缺失"))
}

fn resident(b: &[u8]) -> io::Result<&[u8]> {
    require(b.len() >= 24 && b[8] == 0, "NTFS 常驻属性头不完整")?;
    let p = le16(b, 20) as usize;
    let n = le32(b, 16) as usize;
    require(p >= 24 && p + n <= b.len(), "NTFS 常驻属性越界")?;
    Ok(&b[p..p + n])
}
fn attribute(raw: &[u8], cluster: u64, cap: usize) -> io::Result<Attr> {
    let name = if raw[9] == 0 {
        String::new()
    } else {
        let p = le16(raw, 10) as usize;
        let n = raw[9] as usize * 2;
        require(p >= 24 && p + n <= raw.len(), "NTFS 数据流名称越界")?;
        utf16(&raw[p..p + n])
    };
    let flags = le16(raw, 12);
    if raw[8] == 0 {
        let data = resident(raw)?.to_vec();
        return Ok(Attr {
            name,
            flags,
            first: 0,
            unit: 0,
            size: data.len() as u64,
            init: data.len() as u64,
            allocated: data.len() as u64,
            value: Value::Resident(data),
        });
    }
    require(raw[8] == 1 && raw.len() >= 64, "NTFS 非常驻属性头不完整")?;
    let first = le64(raw, 16);
    let last = le64(raw, 24);
    let off = le16(raw, 32) as usize;
    require(off >= 64 && off < raw.len(), "NTFS 数据段偏移越界")?;
    let size = le64(raw, 48);
    let init = le64(raw, 56);
    let unit = if flags & 0xff != 0 {
        let bits = le16(raw, 34);
        require(
            flags & 0xff == 1 && (1..=16).contains(&bits),
            "NTFS 压缩算法或单元大小不支持",
        )?;
        mul(cluster, 1 << bits)?
    } else {
        0
    };
    let runs = pairs(&raw[off..], cap)?;
    let count = runs.iter().try_fold(0u64, |v, (_, n)| add(v, *n))?;
    require(
        (count == 0 && size == 0) || (count > 0 && add(first, count - 1)? == last),
        "NTFS 逻辑簇范围与数据段不符",
    )?;
    Ok(Attr {
        name,
        flags,
        first,
        unit,
        size,
        init,
        allocated: le64(raw, 40),
        value: Value::Runs(runs),
    })
}

fn parse(b: &mut [u8], cluster: u64, cap: usize, meta: Option<u64>) -> io::Result<Record> {
    fixup(b)?;
    let mut p = le16(b, 20) as usize;
    let flags = le16(b, 22);
    let end = le32(b, 24) as usize;
    require(
        p >= 42 && p + 4 <= end && end <= b.len(),
        "MFT 属性区域异常",
    )?;
    let mut rec = Record {
        seq: le16(b, 16),
        base: le64(b, 32),
        deleted: flags & 1 == 0,
        dir: flags & 2 != 0,
        meta,
        ..Default::default()
    };
    let mut ended = false;
    while p + 4 <= end {
        let kind = le32(b, p);
        if kind == u32::MAX {
            ended = true;
            break;
        }
        require(p + 16 <= end, "MFT 属性头被截断")?;
        let len = le32(b, p + 4) as usize;
        require(len >= 24 && p + len <= end, "MFT 属性长度异常")?;
        let a = &b[p..p + len];
        match kind {
            0x10 => {
                let data = resident(a)?;
                if data.len() >= 16 {
                    rec.created = le64(data, 0);
                    rec.modified = le64(data, 8);
                }
                if data.len() >= 32 {
                    rec.accessed = le64(data, 24);
                }
                if data.len() >= 36 {
                    rec.attrs = le32(data, 32);
                    rec.reparse = le32(data, 32) & 0x400 != 0;
                }
            }
            0x20 => match attribute(a, cluster, cap) {
                Ok(attr) => rec.list = Some(attr),
                Err(_) => rec.damaged = true,
            },
            0x30 => {
                let v = resident(a)?;
                require(
                    v.len() >= 66 && 66 + 2 * v[64] as usize <= v.len(),
                    "NTFS 文件名长度异常",
                )?;
                let name = utf16(&v[66..66 + 2 * v[64] as usize]);
                if let Some(value) = component(&name) {
                    rec.names.push(Name {
                        parent: le64(v, 0),
                        short: v[65] == 2,
                        both: v[65] == 3,
                        value,
                    });
                }
                if rec.modified == 0 {
                    rec.modified = le64(v, 16);
                }
                if rec.created == 0 {
                    rec.created = le64(v, 8);
                }
                if rec.accessed == 0 {
                    rec.accessed = le64(v, 32);
                }
                if rec.attrs == 0 {
                    rec.attrs = le32(v, 56);
                }
            }
            0x60 => rec.label = utf16(resident(a)?),
            0x80 => match attribute(a, cluster, cap) {
                Ok(attr) => rec.streams.push(attr),
                Err(_) => rec.damaged = true,
            },
            0xc0 => rec.reparse = true,
            _ => {}
        }
        p += len;
    }
    require(ended, "MFT 属性结束标记缺失")?;
    Ok(rec)
}

fn dedup_attrs<'a>(mut attrs: Vec<&'a Attr>) -> Vec<&'a Attr> {
    attrs.sort_by_key(|a| a.first);
    let mut out: Vec<&'a Attr> = Vec::with_capacity(attrs.len());
    for a in attrs {
        if let Some(last) = out.last_mut() {
            if last.first == a.first {
                let last_len = match &last.value {
                    Value::Resident(v) => v.len() as u64,
                    Value::Runs(r) => r.iter().map(|(_, n)| *n).sum(),
                };
                let cur_len = match &a.value {
                    Value::Resident(v) => v.len() as u64,
                    Value::Runs(r) => r.iter().map(|(_, n)| *n).sum(),
                };
                if cur_len > last_len {
                    *last = a;
                }
                continue;
            }
        }
        out.push(a);
    }
    out
}

fn assemble(
    part: Part,
    cluster: u64,
    cap: usize,
    attrs: Vec<&Attr>,
    partial: bool,
) -> io::Result<Arc<Map>> {
    let (map, _) = assemble_ex(part, cluster, cap, attrs, partial, false)?;
    Ok(map)
}

fn assemble_ex(
    part: Part,
    cluster: u64,
    cap: usize,
    attrs: Vec<&Attr>,
    partial: bool,
    allow_gaps: bool,
) -> io::Result<(Arc<Map>, bool)> {
    let attrs = dedup_attrs(attrs);
    let first = attrs.first().ok_or_else(|| invalid("未找到 NTFS 数据流"))?;
    let mut map = Map::new(cap);
    let (size, init, unit) = (first.size, first.init, first.unit);
    require(
        first.first == 0 && size <= i64::MAX as u64 && init <= size,
        "NTFS 起始数据段缺失或长度异常",
    )?;
    let mut has_gaps = false;
    for a in &attrs {
        if a.flags & 0x4000 != 0 {
            return Err(unsupported("EFS 加密数据，仅列出元数据"));
        }
        let expected_off = mul(a.first, cluster)?;
        if expected_off != map.mapped {
            if allow_gaps && unit == 0 && expected_off > map.mapped {
                map.pad_to(expected_off)?;
                has_gaps = true;
            } else {
                return Err(invalid("NTFS 扩展记录缺失或重叠"));
            }
        }
        match &a.value {
            Value::Resident(v) => {
                require(attrs.len() == 1, "NTFS 常驻数据有冲突记录")?;
                map.inline(v.clone())?;
            }
            Value::Runs(v) => {
                for (sector, count) in v {
                    let bytes = mul(*count, cluster)?;
                    if let Some(lcn) = sector {
                        map.disk(part, mul(*lcn, cluster)?, bytes)?;
                    } else {
                        require(a.flags & 0x80ff != 0 || unit > 0, "NTFS 数据段缺少物理地址")?;
                        map.zero(bytes)?;
                    }
                }
            }
        }
    }
    if partial {
        let valid = init.min(map.mapped);
        Ok((map.finish(valid)?, has_gaps))
    } else if allow_gaps && unit == 0 && map.mapped < init {
        map.pad_to(init)?;
        has_gaps = true;
        Ok((map.finish_with(size, init, 0)?, has_gaps))
    } else {
        Ok((map.finish_with(size, init, unit)?, has_gaps))
    }
}

fn list_record_refs<R: Read + Seek>(
    s: &mut Source<'_, R>,
    cluster: u64,
    list: &Attr,
) -> io::Result<Vec<u64>> {
    let map = assemble(s.part, cluster, s.opt.max_fragments, vec![list], false)?;
    require(map.size <= 16 << 20, "MFT 属性列表超过上限")?;
    let raw = s.map_bytes(&map, 0, map.size as usize)?;
    let mut refs = Vec::new();
    let mut p = 0;
    while p + 26 <= raw.len() {
        let kind = le32(&raw, p);
        if kind == 0 || kind == u32::MAX {
            break;
        }
        let n = le16(&raw, p + 4) as usize;
        require(n >= 26 && p + n <= raw.len(), "MFT 属性列表长度异常")?;
        if matches!(kind, 0x30 | 0x80) {
            let reference = le64(&raw, p + 16);
            refs.push(reference);
        }
        p += n;
    }
    refs.sort_unstable();
    refs.dedup();
    Ok(refs)
}

fn references<R: Read + Seek>(
    s: &mut Source<'_, R>,
    cluster: u64,
    list: &Attr,
) -> io::Result<Vec<(u64, u64)>> {
    let map = assemble(s.part, cluster, s.opt.max_fragments, vec![list], false)?;
    require(map.size <= 16 << 20, "MFT 属性列表超过上限")?;
    let raw = s.map_bytes(&map, 0, map.size as usize)?;
    let mut refs = Vec::new();
    let mut p = 0;
    while p + 26 <= raw.len() {
        let kind = le32(&raw, p);
        if kind == 0 || kind == u32::MAX {
            break;
        }
        let n = le16(&raw, p + 4) as usize;
        require(n >= 26 && p + n <= raw.len(), "MFT 属性列表长度异常")?;
        if kind == 0x80 && raw[p + 6] == 0 {
            let first = le64(&raw, p + 8);
            let reference = le64(&raw, p + 16);
            if first != 0 {
                refs.push((first, reference));
            }
        }
        p += n;
    }
    refs.sort();
    refs.dedup();
    Ok(refs)
}

pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    b: &[u8],
) -> io::Result<(Ntfs, VolumeInfo)> {
    let bps = le16(b, 11) as u64;
    require(
        (512..=4096).contains(&bps) && bps.is_power_of_two(),
        "NTFS 扇区大小异常",
    )?;
    let spc = match b[13] {
        1..=128 if b[13].is_power_of_two() => b[13] as u64,
        244..=255 => 1u64 << (256 - b[13] as u16),
        _ => return Err(invalid("NTFS 簇大小异常")),
    };
    let cluster = spc * bps;
    let bytes = mul(le64(b, 40), bps)?;
    s.part = s.part.within(bytes)?;
    let rec = b[64] as i8;
    let record = if (-16..=-9).contains(&rec) {
        1u64 << (-rec)
    } else if rec > 0 {
        rec as u64 * cluster
    } else {
        0
    };
    require(
        (512..=65536).contains(&record) && record.is_power_of_two(),
        "NTFS 记录大小异常",
    )?;
    let primary = le64(b, 48);
    let mirror = le64(b, 56);
    let cap = s.opt.max_fragments;
    let read_first = |s: &mut Source<'_, R>, lcn: u64| -> io::Result<Record> {
        let off = mul(lcn, cluster)?;
        let mut raw = s.read(off, record as usize)?;
        let item = parse(&mut raw, cluster, cap, Some(s.part.abs(off, record)?))?;
        require(
            item.base == 0
                && !item.deleted
                && item
                    .streams
                    .iter()
                    .any(|a| a.name.is_empty() && a.first == 0),
            "MFT 首条记录缺少数据段",
        )?;
        Ok(item)
    };
    let mut first = match read_first(s, primary) {
        Ok(v) => v,
        Err(e) => {
            if e.kind() == io::ErrorKind::Interrupted || s.stopped {
                return Err(e);
            }
            let v = read_first(s, mirror)
                .map_err(|e2| invalid(format!("主 MFT 与镜像记录均读取失败，{e}，{e2}")))?;
            s.warn("主 MFT 首记录受损，使用镜像记录读取数据段");
            v
        }
    };
    let make = |p: Part, f: &Record| {
        assemble(
            p,
            cluster,
            cap,
            f.streams.iter().filter(|a| a.name.is_empty()).collect(),
            true,
        )
    };
    let mut mft = make(s.part, &first)?;
    let expected = first
        .streams
        .iter()
        .find(|a| a.name.is_empty() && a.first == 0)
        .map_or(0, |a| a.init);
    if let Some(list) = &first.list {
        let refs = references(s, cluster, list)?;
        let mut seen = HashSet::new();
        for (_, reference) in refs {
            let no = reference & ID_MASK;
            if no == 0 || !seen.insert(no) {
                continue;
            }
            if seen.len() > 1024 {
                s.truncate("MFT 扩展记录过多");
                break;
            }
            let off = mul(no, record)?;
            if add(off, record)? > mft.size {
                s.truncate("MFT 扩展记录位于已知范围外");
                break;
            }
            let mut raw = s.map_bytes(&mft, off, record as usize)?;
            let mut ext = parse(&mut raw, cluster, cap, mft.absolute_at(off))?;
            require(
                ext.base & ID_MASK == 0
                    && ext.base != 0
                    && first.accepts(ext.base)
                    && ext.accepts(reference),
                "MFT 扩展记录序号不符",
            )?;
            first.streams.append(&mut ext.streams);
            mft = make(s.part, &first)?;
        }
    }
    if mft.size < expected {
        s.truncate("MFT 存在缺失数据段，仅扫描可映射的前缀");
    }
    require(mft.size >= record, "MFT 无有效记录")?;
    let mut label = String::new();
    if mft.size >= 4 * record {
        let off = record * 3;
        let result = s
            .map_bytes(&mft, off, record as usize)
            .and_then(|mut raw| parse(&mut raw, cluster, cap, mft.absolute_at(off)));
        match result {
            Ok(v) => label = v.label,
            Err(e) => s.skip("NTFS 卷标记录", e)?,
        }
    }
    let info = VolumeInfo {
        fs: "NTFS".into(),
        label,
        bytes,
        block_size: cluster as u32,
        details: vec![
            ("逻辑扇区".into(), format!("{bps} B")),
            ("每簇扇区".into(), spc.to_string()),
            ("MFT 起始簇".into(), primary.to_string()),
            ("MFT 镜像簇".into(), mirror.to_string()),
            ("MFT 记录大小".into(), format!("{record} B")),
            ("MFT 已初始化记录数".into(), (mft.size / record).to_string()),
            ("卷序列号".into(), format!("{:016X}", le64(b, 72))),
        ],
    };
    Ok((
        Ntfs {
            cluster,
            record,
            mft,
            bitmap: None,
        },
        info,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirNode {
    seq: u16,
    deleted: bool,
    parent: u64,
    name: String,
}

impl DirNode {
    fn accepts(&self, reference: u64) -> bool {
        let seq = (reference >> 48) as u16;
        seq == 0 || seq == self.seq || (self.deleted && seq.wrapping_add(1) == self.seq)
    }
}

#[derive(Default)]
struct DirIndex {
    by_id: HashMap<u64, Vec<DirNode>>,
}

impl DirIndex {
    fn insert(&mut self, id: u64, rec: &Record) {
        if !rec.dir {
            return;
        }
        let Some(best) = rec
            .names
            .iter()
            .find(|n| !n.short)
            .or_else(|| rec.names.first())
        else {
            return;
        };
        let node = DirNode {
            seq: rec.seq,
            deleted: rec.deleted,
            parent: best.parent,
            name: best.value.clone(),
        };
        let list = self.by_id.entry(id).or_default();
        if !list.contains(&node) {
            list.push(node);
        }
    }
    fn lookup(&self, reference: u64) -> Option<&DirNode> {
        let id = reference & ID_MASK;
        let seq = (reference >> 48) as u16;
        let list = self.by_id.get(&id)?;
        let exact: Vec<&DirNode> = list.iter().filter(|n| seq != 0 && n.seq == seq).collect();
        if exact.len() == 1 {
            return Some(exact[0]);
        }
        if exact.len() > 1 {
            let first = exact[0];
            if exact
                .iter()
                .all(|n| n.name == first.name && n.parent == first.parent)
            {
                return Some(first);
            }
            return None;
        }
        let matching: Vec<&DirNode> = list.iter().filter(|n| n.accepts(reference)).collect();
        if matching.len() == 1 {
            return Some(matching[0]);
        }
        if matching.len() > 1 {
            let first = matching[0];
            if matching
                .iter()
                .all(|n| n.name == first.name && n.parent == first.parent)
            {
                return Some(first);
            }
        }
        None
    }
    /// Resolve display path and optional missing root parent id for orphan grouping.
    fn resolve(&self, name: &Name, max_depth: usize) -> (String, Option<u64>) {
        let mut dirs: Vec<&str> = Vec::new();
        let mut current = name.parent;
        let mut missing_parent = None;
        let mut seen = HashSet::new();
        while current & ID_MASK != 5 {
            let id = current & ID_MASK;
            if dirs.len() >= max_depth.min(512) || !seen.insert(id) {
                missing_parent = Some(id);
                break;
            }
            let Some(node) = self.lookup(current) else {
                missing_parent = Some(id);
                break;
            };
            dirs.push(node.name.as_str());
            current = node.parent;
        }
        let mut path = if let Some(pid) = missing_parent {
            if pid != 0 && pid != 5 {
                format!("/孤立文件/LostDir_{pid}")
            } else {
                "/孤立文件".to_string()
            }
        } else {
            String::new()
        };
        for d in dirs.iter().rev() {
            path.push('/');
            path.push_str(d);
        }
        path.push('/');
        path.push_str(&name.value);
        (path, missing_parent)
    }
}

fn ensure_orphan_dirs<R: Read + Seek>(
    s: &mut Source<'_, R>,
    orphan_root: &mut bool,
    lost_dirs: &mut HashSet<u64>,
    missing_parent: Option<u64>,
) -> io::Result<()> {
    let Some(pid) = missing_parent else {
        return Ok(());
    };
    if !*orphan_root {
        s.push(Entry::new("/孤立文件".into(), true, false, 0, None))?;
        *orphan_root = true;
    }
    if pid != 0 && pid != 5 && lost_dirs.insert(pid) {
        let mut e = Entry::new(format!("/孤立文件/LostDir_{pid}"), true, true, 0, None);
        e.set_recovery(RecoveryHealth::metadata_only(format!(
            "缺失父目录 MFT #{pid} 的重建分组"
        )));
        e.annotate(format!("原父目录 MFT #{pid} 已丢失或覆写"));
        s.push(e)?;
    }
    Ok(())
}

fn evaluate_ntfs_bitmap<R: Read + Seek>(
    s: &mut Source<'_, R>,
    part: Part,
    cluster: u64,
    map: &Map,
    bitmap: Option<&mut Bitmap>,
    allow_without_bitmap: bool,
) -> io::Result<(RecoveryHealth, bool)> {
    let mut total_clusters = 0u64;
    for (_, n) in map.ranges() {
        total_clusters = add(total_clusters, n.div_ceil(cluster))?;
    }
    if total_clusters == 0 {
        return Ok((
            RecoveryHealth::resident("稀疏或零物理簇数据流，无需分配簇"),
            true,
        ));
    }
    let Some(bits) = bitmap else {
        return Ok((
            RecoveryHealth::unknown(if allow_without_bitmap {
                "分配位图缺失，簇大小已知，请预览核实内容"
            } else {
                "分配位图缺失，无法核查数据簇是否已被覆盖"
            }),
            allow_without_bitmap,
        ));
    };
    let mut conflicted = 0u64;
    let mut first_conflicted = false;
    let mut seen_first = false;
    for (off, n) in map.ranges() {
        let first = (off - part.start) / cluster;
        let cnt = n.div_ceil(cluster);
        match bits.conflicts(s, first, cnt) {
            Ok((used, head_used)) => {
                if !seen_first {
                    first_conflicted = head_used;
                    seen_first = true;
                }
                conflicted = conflicted.saturating_add(used);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
            Err(_) => {
                // Cluster outside bitmap range: treat as conflicted/high risk.
                if !seen_first {
                    first_conflicted = true;
                    seen_first = true;
                }
                conflicted = conflicted.saturating_add(cnt);
            }
        }
    }
    let health = RecoveryHealth::from_conflicts(total_clusters, conflicted, first_conflicted, false, "簇");
    let keep = conflicted == 0 || s.opt.allow_overwritten;
    Ok((health, keep))
}

impl Ntfs {
    fn data<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        items: Vec<&Attr>,
        deleted: bool,
    ) -> io::Result<(Option<Arc<Map>>, RecoveryHealth, bool)> {
        let resident = items.len() == 1 && matches!(&items[0].value, Value::Resident(_));
        let (map, has_gaps) = assemble_ex(
            s.part,
            self.cluster,
            s.opt.max_fragments,
            items,
            false,
            deleted && s.opt.allow_overwritten,
        )?;
        if !deleted {
            return Ok((Some(map), RecoveryHealth::active(), has_gaps));
        }
        if resident {
            return Ok((
                Some(map),
                RecoveryHealth::resident("MFT 常驻数据，完整保存于记录内"),
                false,
            ));
        }
        if map.size == 0 {
            return Ok((
                Some(map),
                RecoveryHealth::metadata_only("零长度文件，无数据簇"),
                false,
            ));
        }
        let (mut health, keep) = evaluate_ntfs_bitmap(
            s,
            s.part,
            self.cluster,
            &map,
            self.bitmap.as_mut(),
            false,
        )?;
        if has_gaps {
            health.level = RecoveryLevel::PartialOverwrite;
            if !health.reason.is_empty() {
                health.reason.push_str("；");
            }
            health.reason.push_str("部分 MFT 扩展记录缺失，缺失区段已补零");
        }
        Ok((keep.then_some(map), health, has_gaps))
    }
    fn records<R: Read + Seek>(&self, s: &mut Source<'_, R>) -> io::Result<BTreeMap<u64, Record>> {
        let mut rows = BTreeMap::new();
        let mut extensions = Vec::new();
        let total = self.mft.size / self.record;
        let max = total.min(s.opt.max_records);
        s.progress.total_records = total;
        let mut next = 0;
        let mut metadata = 0usize;
        let mut bad = 0u64;
        let mut entries = 0usize;
        let mut scanned_ext_ids = HashSet::new();
        'scan: while next < max {
            check(s.stop)?;
            s.progress.records = next;
            let count = (max - next).min((1 << 20) / self.record);
            let n = (count * self.record) as usize;
            let mut batch = match s.map_bytes(&self.mft, next * self.record, n) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    s.skip("MFT 读取失败，改为逐条读取", e)?;
                    None
                }
            };
            for j in 0..count {
                check(s.stop)?;
                let id = next + j;
                let off = id * self.record;
                let mut single;
                let block = if let Some(bytes) = batch.as_mut() {
                    let p = (j * self.record) as usize;
                    &mut bytes[p..p + self.record as usize]
                } else {
                    single = match s.map_bytes(&self.mft, off, self.record as usize) {
                        Ok(raw) => raw,
                        Err(e) => {
                            s.skip("MFT 记录", e)?;
                            continue;
                        }
                    };
                    &mut single[..]
                };
                if block[..4] == [0; 4] {
                    continue;
                }
                if !s.opt.include_deleted && &block[..4] == b"FILE" && le16(block, 22) & 1 == 0 {
                    continue;
                }
                let result = parse(
                    block,
                    self.cluster,
                    s.opt.max_fragments,
                    self.mft.absolute_at(off),
                );
                let rec = match result {
                    Ok(v) => v,
                    Err(_) => {
                        bad += 1;
                        continue;
                    }
                };
                if rec.deleted && !s.opt.include_deleted {
                    continue;
                }
                if rec.base == 0 && rec.names.is_empty() && rec.list.is_none() && id != 6 {
                    continue;
                }
                if rec.base == 0 && id >= SYSTEM_END {
                    entries += 1;
                }
                metadata = metadata.saturating_add(rec.cost() + 64);
                if metadata > s.opt.max_catalog_bytes || entries > s.opt.max_entries {
                    s.truncate("已达到 MFT 索引内存或条目上限");
                    break 'scan;
                }
                if rec.base != 0 {
                    scanned_ext_ids.insert(id);
                    extensions.push(rec);
                } else {
                    rows.insert(id, rec);
                }
                s.progress.records = id + 1;
            }
            next += count;
        }
        if next == max && max < total {
            s.truncate("已达到 MFT 记录上限");
        }
        if bad > 0 {
            s.truncate(format!("跳过 {bad} 条损坏或无法解析的 MFT 记录"));
        }
        for mut extension in extensions {
            let id = extension.base & ID_MASK;
            if let Some(base) = rows.get_mut(&id) {
                if base.accepts(extension.base) && base.deleted == extension.deleted {
                    base.streams.append(&mut extension.streams);
                    base.names.append(&mut extension.names);
                    base.damaged |= extension.damaged;
                }
            }
        }
        // Resolve Attribute List (0x20) references that lay beyond the sequential cap
        // or failed to attach earlier.
        let list_ids: Vec<u64> = rows
            .iter()
            .filter_map(|(&id, rec)| rec.list.is_some().then_some(id))
            .collect();
        for base_id in list_ids {
            check(s.stop)?;
            let refs = {
                let Some(base) = rows.get(&base_id) else {
                    continue;
                };
                let Some(list) = base.list.as_ref() else {
                    continue;
                };
                match list_record_refs(s, self.cluster, list) {
                    Ok(v) => v,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                    Err(_) => {
                        if let Some(b) = rows.get_mut(&base_id) {
                            b.damaged = true;
                        }
                        continue;
                    }
                }
            };
            let mut extra_fetched = 0usize;
            for reference in refs {
                let ext_id = reference & ID_MASK;
                if ext_id == base_id || scanned_ext_ids.contains(&ext_id) {
                    continue;
                }
                if extra_fetched >= 512 {
                    if let Some(b) = rows.get_mut(&base_id) {
                        b.damaged = true;
                    }
                    break;
                }
                extra_fetched += 1;
                let off = match mul(ext_id, self.record) {
                    Ok(v) if v + self.record <= self.mft.size => v,
                    _ => {
                        if let Some(b) = rows.get_mut(&base_id) {
                            b.damaged = true;
                        }
                        continue;
                    }
                };
                let mut raw = match s.map_bytes(&self.mft, off, self.record as usize) {
                    Ok(v) => v,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                    Err(_) => {
                        if let Some(b) = rows.get_mut(&base_id) {
                            b.damaged = true;
                        }
                        continue;
                    }
                };
                let Ok(mut ext) = parse(
                    &mut raw,
                    self.cluster,
                    s.opt.max_fragments,
                    self.mft.absolute_at(off),
                ) else {
                    if let Some(b) = rows.get_mut(&base_id) {
                        b.damaged = true;
                    }
                    continue;
                };
                if let Some(base) = rows.get_mut(&base_id) {
                    if ext.base != 0
                        && ext.base & ID_MASK == base_id
                        && base.accepts(ext.base)
                        && ext.accepts(reference)
                        && base.deleted == ext.deleted
                    {
                        base.streams.append(&mut ext.streams);
                        base.names.append(&mut ext.names);
                        base.damaged |= ext.damaged;
                        scanned_ext_ids.insert(ext_id);
                    } else {
                        base.damaged = true;
                    }
                }
            }
        }
        Ok(rows)
    }
    pub fn scan<R: Read + Seek>(&mut self, s: &mut Source<'_, R>) -> io::Result<()> {
        let records = self.records(s)?;
        if s.opt.include_deleted {
            if let Some(bitmap) = records.get(&6) {
                let items = bitmap
                    .streams
                    .iter()
                    .filter(|a| a.name.is_empty())
                    .collect();
                match self.data(s, items, false) {
                    Ok((Some(map), _, _)) => self.bitmap = Some(Bitmap::new(map)),
                    Ok((None, _, _)) => {}
                    Err(e) => s.skip("NTFS 分配位图", e)?,
                }
            }
            if self.bitmap.is_none() {
                s.warn("NTFS 分配位图缺失，删除候选仅可导出常驻数据");
            }
        }
        let mut dir_index = DirIndex::default();
        for (&id, rec) in &records {
            dir_index.insert(id, rec);
        }
        let mut orphan_dir = false;
        let mut lost_dirs = HashSet::new();
        for (&id, rec) in &records {
            check(s.stop)?;
            if id == 5 || (id < SYSTEM_END && !s.opt.include_system) || rec.names.is_empty() {
                continue;
            }
            let mut links = Vec::new();
            for name in &rec.names {
                if name.short
                    && rec
                        .names
                        .iter()
                        .any(|n| !n.short && n.parent == name.parent)
                {
                    continue;
                }
                if !s.opt.include_system && name.parent & ID_MASK == 11 {
                    continue;
                }
                let (path, missing_parent) = dir_index.resolve(name, s.opt.max_depth);
                ensure_orphan_dirs(s, &mut orphan_dir, &mut lost_dirs, missing_parent)?;
                if !links.iter().any(|(p, _, _)| *p == path) {
                    links.push((path, missing_parent.is_some(), rec.short_name(name)));
                }
            }
            if links.is_empty() {
                continue;
            }
            let mut groups: BTreeMap<&str, Vec<&Attr>> = BTreeMap::new();
            groups.entry("").or_default();
            for a in &rec.streams {
                if a.name.is_empty() || s.opt.include_streams {
                    groups.entry(&a.name).or_default().push(a);
                }
            }
            for (stream, attrs) in groups {
                let dir = rec.dir && stream.is_empty();
                let mut note = String::new();
                let size = attrs.iter().find(|a| a.first == 0).map_or(0, |a| a.size);
                let mut health = if rec.deleted {
                    RecoveryHealth::metadata_only("已删除目录或无可用数据流")
                } else {
                    RecoveryHealth::active()
                };
                let map = if dir {
                    if rec.deleted {
                        health = RecoveryHealth::metadata_only("已删除目录元数据");
                    }
                    None
                } else if rec.reparse && stream.is_empty() {
                    note = "重解析点，仅显示元数据".into();
                    if rec.deleted {
                        health = RecoveryHealth::metadata_only("重解析点，仅显示元数据");
                    }
                    None
                } else if attrs.is_empty() {
                    note = "缺少常规数据流".into();
                    if rec.deleted {
                        health = RecoveryHealth::metadata_only("缺少常规数据流");
                    }
                    None
                } else {
                    let resident = attrs.len() == 1 && matches!(&attrs[0].value, Value::Resident(_));
                    let compressed = attrs.iter().any(|a| a.unit != 0);
                    match self.data(s, attrs, rec.deleted) {
                        Ok((maybe_map, h, has_gaps)) => {
                            health = h;
                            if resident {
                                note = "MFT 常驻数据".into();
                            }
                            if compressed {
                                note = "NTFS LZNT1 压缩".into();
                            }
                            if has_gaps {
                                if !note.is_empty() {
                                    note.push_str(" · ");
                                }
                                note.push_str("缺失部分 MFT 扩展记录");
                            }
                            if rec.deleted && maybe_map.is_none() && !health.reason.is_empty() {
                                if !note.is_empty() {
                                    note.push_str(" · ");
                                }
                                note.push_str(&health.reason);
                            }
                            maybe_map
                        }
                        Err(e) => {
                            note = e.to_string();
                            if rec.deleted {
                                health = RecoveryHealth::metadata_only(note.clone());
                            }
                            if !rec.deleted || e.kind() == io::ErrorKind::Interrupted || s.stopped {
                                s.skip(&format!("MFT #{id}"), e)?;
                            }
                            None
                        }
                    }
                };
                for (base, orphan, short) in &links {
                    let path = if stream.is_empty() {
                        base.clone()
                    } else {
                        let Some(stream) = component(stream) else {
                            continue;
                        };
                        format!("{base}:{stream}")
                    };
                    let mut entry =
                        Entry::new(path, dir, rec.deleted, if dir { 0 } else { size }, rec.meta);
                    rec.describe(&mut entry);
                    entry.set_recovery(health.clone());
                    if stream.is_empty() {
                        entry.short_name = short.clone();
                    }
                    if rec.deleted {
                        if health.level == RecoveryLevel::Good && !health.reason.is_empty() {
                            entry.annotate(format!("删除记录 · {}", health.reason));
                        } else {
                            entry.annotate("删除记录，内容可能已覆盖");
                        }
                    }
                    if *orphan {
                        entry.annotate("目录归属不明");
                    }
                    if !stream.is_empty() {
                        entry.annotate("NTFS 命名数据流");
                    }
                    if rec.damaged {
                        entry.annotate("部分属性损坏");
                    }
                    entry.annotate(&note);
                    if let Some(data) = &map {
                        entry.set_data(data.clone());
                    }
                    s.push(entry)?;
                }
            }
        }
        s.detail("已检查 MFT 记录", s.progress.records);
        Ok(())
    }
}

impl Ntfs {
    /// Read NTFS's $Bitmap and verify that it retains all known storage for
    /// FILE records 0..23, including their extension records, MFT, MFTMirr,
    /// LogFile, $Boot, $Secure indexes and non-sparse runs of $BadClus.
    pub fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        let boot = s.read(0, 512)?;
        let bps = le16(&boot, 11) as u64;
        let clusters = s.part.len / self.cluster;
        require(
            clusters > 0 && self.mft.size >= 12 * self.record,
            "NTFS 卷缺少系统元数据",
        )?;
        a.protect_map(&self.mft)?;
        a.protect(s.part.start, bps)?;
        a.protect(
            s.part
                .abs(mul(le64(&boot, 56), self.cluster)?, self.record)?,
            self.record,
        )?;
        let mut pending = VecDeque::new();
        for id in 0..SYSTEM_END.min(self.mft.size / self.record) {
            pending.push_back((id, None));
        }
        let mut seen = HashSet::new();
        let mut bitmap_attrs = Vec::new();
        let mut volume_flags = None;
        while let Some((reference, base)) = pending.pop_front() {
            let id = reference & ID_MASK;
            if !seen.insert(id) {
                continue;
            }
            require(seen.len() <= 65536, "NTFS 系统元数据扩展过多")?;
            let off = mul(id, self.record)?;
            let mut raw = s.map_bytes(&self.mft, off, self.record as usize)?;
            if id >= 12 && base.is_none() && raw[..4] == [0; 4] {
                continue;
            }
            let mut rec = parse(
                &mut raw,
                self.cluster,
                s.opt.max_fragments,
                self.mft.absolute_at(off),
            )?;
            if let Some(base_id) = base {
                require(
                    rec.base != 0 && rec.base & ID_MASK == base_id && rec.accepts(reference),
                    "NTFS 系统扩展记录引用不一致",
                )?;
            }
            if id >= 12 && base.is_none() && rec.deleted {
                continue;
            }
            require(!rec.deleted && !rec.damaged, "NTFS 系统记录损坏")?;
            if id == 0 {
                let expected = rec
                    .streams
                    .iter()
                    .find(|v| v.name.is_empty() && v.first == 0)
                    .map_or(0, |v| v.init);
                require(expected == self.mft.size, "MFT 数据段不完整")?;
            }
            let mut pos = le16(&raw, 20) as usize;
            let end = le32(&raw, 24) as usize;
            while pos + 4 <= end && le32(&raw, pos) != u32::MAX {
                // parse() already verified attribute bounds and termination.
                let size = le32(&raw, pos + 4) as usize;
                let attr = &raw[pos..pos + size];
                if attr[8] != 0 {
                    let parsed = attribute(attr, self.cluster, s.opt.max_fragments)?;
                    if let Value::Runs(runs) = parsed.value {
                        for (lcn, n) in runs {
                            if let Some(lcn) = lcn {
                                let len = mul(n, self.cluster)?;
                                a.protect(s.part.abs(mul(lcn, self.cluster)?, len)?, len)?;
                            }
                        }
                    }
                }
                if id == 3 && le32(attr, 0) == 0x70 {
                    let v = resident(attr)?;
                    require(v.len() >= 12, "NTFS 卷状态缺失")?;
                    volume_flags = Some(le16(v, 10));
                }
                pos += size;
            }
            if let Some(list) = &rec.list {
                let map = assemble(s.part, self.cluster, s.opt.max_fragments, vec![list], false)?;
                require(map.size <= 16 << 20, "NTFS 系统属性列表过长")?;
                let raw = s.map_bytes(&map, 0, map.size as usize)?;
                let mut p = 0;
                while p + 26 <= raw.len() {
                    let kind = le32(&raw, p);
                    if kind == 0 || kind == u32::MAX {
                        break;
                    }
                    let n = le16(&raw, p + 4) as usize;
                    require(n >= 26 && p + n <= raw.len(), "NTFS 系统属性引用越界")?;
                    let reference = le64(&raw, p + 16);
                    if reference & ID_MASK != id && !seen.contains(&(reference & ID_MASK)) {
                        pending.push_back((reference, Some(id)));
                    }
                    p += n;
                }
            }
            if id == 6 || (rec.base != 0 && rec.base & ID_MASK == 6) {
                bitmap_attrs.append(&mut rec.streams);
            }
        }
        let flags = volume_flags.ok_or_else(|| invalid("NTFS 卷状态未知"))?;
        require(flags & 1 == 0, "NTFS 有尚未提交的更新，建议逐扇区复制")?;
        let attrs: Vec<_> = bitmap_attrs.iter().filter(|a| a.name.is_empty()).collect();
        for attr in &attrs {
            require(attr.flags & 0xc0ff == 0, "NTFS 分配位图属性异常")?;
            if let Value::Runs(runs) = &attr.value {
                require(
                    runs.iter().all(|(start, _)| start.is_some()),
                    "NTFS 分配位图存在空洞",
                )?;
            }
        }
        let bitmap = assemble(s.part, self.cluster, s.opt.max_fragments, attrs, false)?;
        require(
            bitmap.initialized_len() >= clusters.div_ceil(8),
            "NTFS 分配位图存在未初始化区域",
        )?;
        a.mapped_bits(s, &bitmap, clusters, 0, self.cluster)
    }
}

fn plausible_cluster(n: u64) -> bool {
    n.is_power_of_two() && (512..=2 * 1024 * 1024).contains(&n)
}
fn boot_geometry(raw: &[u8], partition: u64) -> Option<(u64, u64)> {
    if &raw[3..11] != b"NTFS    " || raw[510..512] != [0x55, 0xaa] {
        return None;
    }
    let bps = le16(raw, 11) as u64;
    if !matches!(bps, 512 | 1024 | 2048 | 4096) {
        return None;
    }
    let spc = match raw[13] {
        1..=128 if raw[13].is_power_of_two() => raw[13] as u64,
        244..=255 => 1u64 << (256 - raw[13] as u16),
        _ => return None,
    };
    let cluster = bps * spc;
    let bytes = le64(raw, 40).checked_mul(bps)?;
    if !plausible_cluster(cluster) || bytes < cluster * 2 || bytes > partition {
        return None;
    }
    let code = raw[64] as i8;
    let record = if (-16..=-9).contains(&code) {
        1u64 << (-code)
    } else if code > 0 {
        cluster * code as u64
    } else {
        return None;
    };
    if !record.is_power_of_two() || !(512..=65536).contains(&record) {
        return None;
    }
    Some((cluster, record))
}

fn inferred_cluster(record: &Record, off: u64) -> Option<u64> {
    if !record.names.iter().any(|n| n.value == "$MFT") {
        return None;
    }
    let data = record
        .streams
        .iter()
        .find(|a| a.first == 0 && a.name.is_empty())?;
    let Value::Runs(v) = &data.value else {
        return None;
    };
    let &(Some(lcn), _) = v.first()? else {
        return None;
    };
    if lcn == 0 || !off.is_multiple_of(lcn) {
        return None;
    }
    let cluster = off / lcn;
    if !plausible_cluster(cluster) {
        return None;
    }
    let count = v.iter().try_fold(0u64, |n, (_, len)| n.checked_add(*len))?;
    // A mirror can carry the same FILE #0 record. Reject geometries whose
    // allocation differs from the independently recorded byte count.
    // MFT storage can extend beyond the logical end of the record stream.
    if data.size > data.allocated
        || (record.list.is_none() && count.checked_mul(cluster)? != data.allocated)
    {
        return None;
    }
    Some(cluster)
}

struct Candidate {
    id: Option<u64>,
    record: Record,
    bytes: u64,
}

fn merge_remnant_extensions(
    bases: &mut [Candidate],
    extensions: Vec<Candidate>,
) -> usize {
    let mut index_by_id: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, item) in bases.iter().enumerate() {
        if let Some(id) = item.id {
            index_by_id.entry(id).or_default().push(idx);
        }
    }
    let mut merged = 0usize;
    for mut ext in extensions {
        let base_id = ext.record.base & ID_MASK;
        let Some(slots) = index_by_id.get(&base_id) else {
            continue;
        };
        let ext_meta = ext.record.meta.unwrap_or(0);
        let mut best: Option<(usize, u64)> = None;
        for &idx in slots {
            let b = &bases[idx].record;
            if b.accepts(ext.record.base) && b.deleted == ext.record.deleted {
                let dist = b.meta.unwrap_or(0).abs_diff(ext_meta);
                if best.is_none_or(|(_, d)| dist < d) {
                    best = Some((idx, dist));
                }
            }
        }
        if let Some((idx, _)) = best {
            let base = &mut bases[idx].record;
            base.streams.append(&mut ext.record.streams);
            base.names.append(&mut ext.record.names);
            base.damaged |= ext.record.damaged;
            merged += 1;
        }
    }
    merged
}

fn remnant_rows<R: Read + Seek>(
    s: &mut Source<'_, R>,
    candidates: Vec<Candidate>,
    cluster: Option<u64>,
    parsed_cluster: u64,
    mft: Option<&Ntfs>,
    mut bitmap: Option<Bitmap>,
) -> io::Result<()> {
    let mut dir_index = DirIndex::default();
    for item in &candidates {
        if let Some(id) = item.id {
            dir_index.insert(id, &item.record);
        }
    }
    let mut orphan_dir = false;
    let mut lost_dirs = HashSet::new();
    for item in candidates {
        check(s.stop)?;
        let mut v = item.record;
        if v.names.is_empty() {
            continue;
        }
        if !s.opt.include_system
            && (item.id.is_some_and(|i| i < SYSTEM_END)
                || v.names
                    .iter()
                    .any(|n| n.parent & ID_MASK == 11 || n.value == "$MFT"))
        {
            continue;
        }
        if v.names.iter().all(|n| n.value.contains('\u{fffd}')) {
            continue;
        }
        let absolute = v.meta.ok_or_else(|| invalid("缺少 FILE 位置"))?;
        let current = match (item.id, mft) {
            (Some(id), Some(table)) if item.bytes == table.record => {
                table.mft.absolute_at(id * item.bytes) == Some(absolute)
            }
            _ => false,
        };
        let mut streams: BTreeMap<String, Vec<Attr>> = BTreeMap::new();
        streams.entry(String::new()).or_default();
        for mut attr in v.streams.drain(..) {
            if !attr.name.is_empty() && !s.opt.include_streams {
                continue;
            }
            if attr.unit > 0 {
                attr.unit = attr.unit / parsed_cluster * cluster.unwrap_or(parsed_cluster);
            }
            streams.entry(attr.name.clone()).or_default().push(attr);
        }
        for (stream, attrs) in streams {
            let dir = v.dir && stream.is_empty();
            let size = if dir {
                0
            } else {
                attrs.iter().find(|a| a.first == 0).map_or(0, |a| a.size)
            };
            let mut note = if current {
                "当前 MFT 中的 FILE 记录".to_string()
            } else {
                "残留 FILE 候选".to_string()
            };
            note.push_str(&format!(" · 记录位置 0x{absolute:X}"));
            if !stream.is_empty() {
                note.push_str(" · 命名数据流");
            }
            let resident = attrs.len() == 1 && matches!(attrs[0].value, Value::Resident(_));
            let mut data = None;
            let mut health = if !v.deleted && current {
                RecoveryHealth::active()
            } else if dir {
                RecoveryHealth::metadata_only("残留目录元数据")
            } else {
                RecoveryHealth::metadata_only("无可用数据流")
            };
            if !dir {
                let result = (|| -> io::Result<(Option<Arc<Map>>, RecoveryHealth)> {
                    require(!v.reparse || !stream.is_empty(), "重解析点，仅有元数据")?;
                    if !resident {
                        require(cluster.is_some(), "簇大小未知，请指定原分区簇大小")?;
                    }
                    let cl = cluster.unwrap_or(parsed_cluster);
                    let (map, has_gaps) = assemble_ex(
                        s.part,
                        cl,
                        s.opt.max_fragments,
                        attrs.iter().collect(),
                        false,
                        s.opt.allow_overwritten,
                    )?;
                    if resident {
                        note.push_str(" · 常驻数据");
                        return Ok((
                            Some(map),
                            if !v.deleted && current {
                                RecoveryHealth::active()
                            } else {
                                RecoveryHealth::resident("MFT 常驻数据，完整保存于记录内")
                            },
                        ));
                    }
                    if map.size == 0 {
                        return Ok((
                            Some(map),
                            if !v.deleted && current {
                                RecoveryHealth::active()
                            } else {
                                RecoveryHealth::metadata_only("零长度文件，无数据簇")
                            },
                        ));
                    }
                    if v.deleted || !current {
                        let (mut h, keep) = evaluate_ntfs_bitmap(
                            s,
                            s.part,
                            cl,
                            &map,
                            bitmap.as_mut(),
                            true,
                        )?;
                        if has_gaps {
                            h.level = RecoveryLevel::PartialOverwrite;
                            if !h.reason.is_empty() {
                                h.reason.push_str("；");
                            }
                            h.reason.push_str("部分 MFT 扩展记录缺失，缺失区段已补零");
                        }
                        if !h.reason.is_empty() {
                            note.push_str(&format!(" · {}", h.reason));
                        }
                        return Ok((keep.then_some(map), h));
                    }
                    Ok((Some(map), RecoveryHealth::active()))
                })();
                match result {
                    Ok((m, h)) => {
                        data = m;
                        health = h;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                    Err(e) => {
                        let msg = e.to_string();
                        note.push_str(&format!(" · {msg}"));
                        health = if cluster.is_none() && !resident {
                            RecoveryHealth::unknown(msg)
                        } else {
                            RecoveryHealth::metadata_only(msg)
                        };
                    }
                }
            }
            let mut paths = HashSet::new();
            for name in &v.names {
                if name.short && v.names.iter().any(|n| !n.short && n.parent == name.parent) {
                    continue;
                }
                let (mut path, missing_parent) = dir_index.resolve(name, s.opt.max_depth);
                ensure_orphan_dirs(s, &mut orphan_dir, &mut lost_dirs, missing_parent)?;
                if !stream.is_empty() {
                    let Some(n) = component(&stream) else {
                        continue;
                    };
                    path.push(':');
                    path.push_str(&n);
                }
                if !paths.insert(path.clone()) {
                    continue;
                }
                let mut entry = Entry::new(path, dir, v.deleted, size, v.meta);
                v.describe(&mut entry);
                entry.set_recovery(health.clone());
                if stream.is_empty() {
                    entry.short_name = v.short_name(name);
                }
                entry.annotate(&note);
                if missing_parent.is_some() {
                    entry.annotate("目录归属不明");
                }
                if v.damaged {
                    entry.annotate("部分属性损坏");
                }
                if let Some(map) = &data {
                    entry.set_data(map.clone());
                }
                s.push(entry)?;
            }
        }
    }
    Ok(())
}

/// Scan a *partition* for physically contiguous NTFS FILE records at
/// 512-byte boundaries, even if its active MFT is no longer accessible.
///
/// Both sizes are bytes. Zero selects boot/backup/self-describing MFT
/// geometry (clusters), or the allocated length of each record (records).
/// Without a trustworthy cluster size only resident data can be extracted.
/// Results include live records, old records and possible duplicates. The
/// deletion flag belongs to the record and cannot establish current ownership.
/// Progress reports bytes examined and total bytes in the selected range.
#[allow(clippy::too_many_arguments)]
pub fn scan_ntfs_remnants<R: Read + Seek, F: FnMut(u64, u64)>(
    r: &mut R,
    start: u64,
    len: u64,
    cluster_size: u32,
    record_size: u32,
    opt: &ScanOptions,
    cancel: &AtomicBool,
    progress: F,
) -> io::Result<Catalog> {
    scan_ntfs_indexed(
        r,
        start,
        len,
        cluster_size,
        record_size,
        opt,
        cancel,
        progress,
        &mut RemnantIndex::default(),
        false,
        &AtomicBool::new(false),
        |_, _| Ok(()),
    )
}

/// All offsets are relative to the selected volume. No names, resident data
/// or file extents are serialized. Re-open the geometry and allocation map
/// on every resume and parse candidate windows again using current bytes.
#[derive(Default, Debug, Clone)]
pub struct RemnantIndex {
    pub checked: u64,
    pub windows: Vec<u64>,
}
const WINDOW: u64 = 4 << 20;
#[allow(clippy::too_many_arguments)]
pub fn scan_ntfs_indexed<R: Read + Seek, F: FnMut(u64, u64)>(
    r: &mut R,
    start: u64,
    len: u64,
    cluster_size: u32,
    record_size: u32,
    opt: &ScanOptions,
    cancel: &AtomicBool,
    mut progress: F,
    index: &mut RemnantIndex,
    review_only: bool,
    pause: &AtomicBool,
    mut verify_window: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<Catalog> {
    let previous = index.checked;
    require(
        previous <= len && (previous == len || previous.is_multiple_of(WINDOW)),
        "FILE 进度边界无效",
    )?;
    require(
        index.windows.len() <= 1_000_000
            && index
                .windows
                .iter()
                .all(|&x| x < previous && x.is_multiple_of(WINDOW))
            && index.windows.windows(2).all(|v| v[0] < v[1]),
        "FILE 候选窗口顺序或范围无效",
    )?;
    let replay = index.windows.len();
    let mut cursor = 0;
    require(
        cluster_size == 0 || plausible_cluster(cluster_size as u64),
        "簇大小应为 0 或 512 B 到 2 MiB 的二次幂",
    )?;
    require(
        record_size == 0 || (record_size.is_power_of_two() && (512..=65536).contains(&record_size)),
        "记录大小应为 0 或 512 B 到 64 KiB 的二次幂",
    )?;
    let mut silent = |_: Progress| {};
    let mut s = Source::new(r, start, len, opt, cancel, &mut silent)?;
    let part = s.part;
    let mut geometry = None;
    let mut method = "未知";
    let mut boot = None;
    for sector in [0, 512u64, 4096, 1024, 2048] {
        if sector > len {
            continue;
        }
        let off = if sector == 0 { 0 } else { len - sector };
        let b = s.read(off, 512)?;
        if sector != 0 && le16(&b, 11) as u64 != sector {
            continue;
        }
        if let Some((cluster, record)) = boot_geometry(&b, len) {
            geometry = Some((cluster, record));
            method = if sector == 0 {
                "主引导扇区"
            } else {
                "备用引导扇区"
            };
            boot = Some(b);
            break;
        }
    }
    let mut cluster = geometry.map(|g| g.0);
    if cluster_size != 0 {
        cluster = Some(cluster_size as u64);
        method = "手工指定";
    }
    let parsed_cluster = cluster.unwrap_or(4096);
    let mut ntfs = None;
    let mut bitmap = None;
    if let (Some(boot), Some((cl, record))) = (boot, geometry) {
        if Some(cl) == cluster {
            let result = open(&mut s, &boot);
            s.part = part;
            match result {
                Ok((table, info)) => {
                    s.catalog.info.label = info.label;
                    if table.mft.size >= record * 7 {
                        let mapped = (|| -> io::Result<Arc<Map>> {
                            let mut b = s.map_bytes(&table.mft, 6 * record, record as usize)?;
                            let v = parse(
                                &mut b,
                                cl,
                                opt.max_fragments,
                                table.mft.absolute_at(6 * record),
                            )?;
                            require(!v.deleted && v.base == 0, "活动分配位图不可用")?;
                            let attrs = v.streams.iter().filter(|a| a.name.is_empty()).collect();
                            assemble(part, cl, opt.max_fragments, attrs, false)
                        })();
                        match mapped {
                            Ok(map) => bitmap = Some(Bitmap::new(map)),
                            Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => {
                                return Err(e)
                            }
                            Err(_) => {}
                        }
                    }
                    ntfs = Some(table);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted || s.stopped => return Err(e),
                Err(_) => s.warn("活动 MFT 读取失败，独立搜索残留记录"),
            }
        } else {
            s.warn("手工簇大小与引导扇区不同，未采用当前卷的分配位图");
        }
    }
    let mut inferred = HashSet::new();
    let mut found = Vec::new();
    let mut ext_candidates = Vec::new();
    let mut bitmap_candidates: Vec<Candidate> = Vec::new();
    let mut pos = 0;
    let mut seen = 0u64;
    let mut rejected = 0u64;
    let mut cost = 0usize;
    let mut bytes = vec![0u8; (4 << 20) + 65536];
    let mut sizes = std::collections::BTreeSet::new();
    progress(previous, len);
    'scan: while pos < len {
        if pos < previous {
            if cursor < replay {
                pos = index.windows[cursor];
                cursor += 1;
            } else {
                pos = previous;
            }
        }
        if pos >= len {
            break;
        }
        if pos >= previous && (review_only || pause.load(std::sync::atomic::Ordering::Relaxed)) {
            break;
        }
        if pos < previous && pause.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "已停止重读候选区段，保留原进度",
            ));
        }
        check(cancel)?;
        let stride = (len - pos).min(4 << 20);
        let n = (len - pos).min(stride + 65536 - 512) as usize;
        read_exact_at(s.r, part.abs(pos, n as u64)?, &mut bytes[..n], cancel)?;
        let mut candidate = false;
        for p in (0..stride as usize).step_by(512) {
            if p % 65536 == 0 {
                check(cancel)?;
            }
            if p + 48 > n || &bytes[p..p + 4] != b"FILE" {
                continue;
            }
            candidate = true;
            let size = le32(&bytes, p + 28);
            if !(512..=65536).contains(&size)
                || !size.is_power_of_two()
                || p + size as usize > n
                || (record_size != 0 && record_size != size)
            {
                rejected += 1;
                continue;
            }
            if seen >= opt.max_records {
                s.truncate("达到 FILE 记录搜索上限");
                break 'scan;
            }
            seen += 1;
            let local = pos + p as u64;
            let mut raw = bytes[p..p + size as usize].to_vec();
            let id = if le16(&raw, 4) >= 48 {
                Some(le32(&raw, 44) as u64)
            } else {
                None
            };
            let rec = match parse(
                &mut raw,
                parsed_cluster,
                opt.max_fragments,
                Some(part.start + local),
            ) {
                Ok(v) => v,
                Err(_) => {
                    rejected += 1;
                    continue;
                }
            };
            if rec.deleted && !opt.include_deleted {
                continue;
            }
            if rec.base != 0 {
                cost = cost.saturating_add(rec.cost() + 64);
                if cost > opt.max_catalog_bytes {
                    s.truncate("达到残留 FILE 记录数量或内存上限，扫描未覆盖全部字节");
                    break 'scan;
                }
                sizes.insert(size.to_string());
                ext_candidates.push(Candidate {
                    id,
                    record: rec,
                    bytes: size as u64,
                });
                continue;
            }
            if cluster.is_none() && id.is_none_or(|i| i == 0) {
                if let Some(cl) = inferred_cluster(&rec, local) {
                    inferred.insert(cl);
                }
            }
            if bitmap.is_none()
                && !rec.deleted
                && id == Some(6)
                && rec.names.iter().any(|n| n.value == "$Bitmap")
                && bitmap_candidates.len() < 4
                && !opt.include_system
            {
                bitmap_candidates.push(Candidate {
                    id,
                    record: rec,
                    bytes: size as u64,
                });
                continue;
            }
            if rec.names.is_empty() {
                if rec.list.is_some() {
                    cost = cost.saturating_add(rec.cost() + 64);
                    if cost > opt.max_catalog_bytes || found.len() >= opt.max_entries {
                        s.truncate("达到残留 FILE 记录数量或内存上限，扫描未覆盖全部字节");
                        break 'scan;
                    }
                    sizes.insert(size.to_string());
                    found.push(Candidate {
                        id,
                        record: rec,
                        bytes: size as u64,
                    });
                }
                continue;
            }
            if !opt.include_system
                && (id.is_some_and(|i| i < SYSTEM_END)
                    || rec
                        .names
                        .iter()
                        .any(|n| n.parent & ID_MASK == 11 || n.value == "$MFT"))
            {
                continue;
            }
            if rec.names.iter().all(|n| n.value.contains('�')) {
                rejected += 1;
                continue;
            }
            cost = cost.saturating_add(rec.cost() + 64);
            if cost > opt.max_catalog_bytes || found.len() >= opt.max_entries {
                s.truncate("达到残留 FILE 记录数量或内存上限，扫描未覆盖全部字节");
                break 'scan;
            }
            sizes.insert(size.to_string());
            found.push(Candidate {
                id,
                record: rec,
                bytes: size as u64,
            });
        }
        if candidate {
            verify_window(pos, &bytes[..n])?
        }
        if pos >= previous {
            if candidate {
                require(
                    index.windows.len() < 1_000_000,
                    "候选区段数量过多，请缩小扫描范围",
                )?;
                index.windows.push(pos);
            }
            index.checked = pos + stride;
        } else {
            require(candidate, "已保存的候选窗口与现有介质不符")?;
        }
        pos += stride;
        progress(index.checked, len);
    }
    check(cancel)?;
    if cluster.is_none() && inferred.len() == 1 {
        cluster = inferred.into_iter().next();
        method = "$MFT 自描述位置推算";
    }
    let merged_ext = merge_remnant_extensions(&mut found, ext_candidates);
    if bitmap.is_none() {
        if let Some(cl) = cluster {
            let need = (len / cl).div_ceil(8);
            let mut bm_records: Vec<&Record> = bitmap_candidates
                .iter()
                .map(|c| &c.record)
                .chain(found.iter().filter_map(|c| {
                    (c.id == Some(6)
                        && !c.record.deleted
                        && c.record.names.iter().any(|n| n.value == "$Bitmap"))
                    .then_some(&c.record)
                }))
                .collect();
            if bm_records.len() == 1 {
                let rec = bm_records.pop().unwrap();
                let attrs: Vec<&Attr> = rec.streams.iter().filter(|a| a.name.is_empty()).collect();
                if let Ok(map) = assemble(part, cl, opt.max_fragments, attrs, false) {
                    if map.size >= need {
                        bitmap = Some(Bitmap::new(map));
                    }
                }
            }
        }
    }
    if cluster.is_none() {
        s.warn("未能确认 NTFS 簇大小，仅常驻数据可导出；可指定原始簇大小再扫描");
    }
    s.warn("FILE 候选可能包含活动文件、重复或已覆盖的记录，删除标记仅反映记录当时状态");
    s.catalog.info.fs = "NTFS · FILE 候选".into();
    s.catalog.info.block_size = cluster.unwrap_or(0) as u32;
    s.catalog.info.bytes = len;
    s.detail("簇大小依据", method);
    s.detail(
        "确认簇大小（字节）",
        cluster.map_or("未知".into(), |v| v.to_string()),
    );
    s.detail(
        "记录大小（字节）",
        sizes.into_iter().collect::<Vec<_>>().join(" / "),
    );
    s.detail("已完整检查字节", index.checked);
    s.detail("已解析候选记录", found.len());
    if merged_ext > 0 {
        s.detail("已合并扩展记录", merged_ext);
    }
    s.detail("未通过结构检查的签名", rejected);
    let result = remnant_rows(
        &mut s,
        found,
        cluster,
        parsed_cluster,
        ntfs.as_ref(),
        bitmap,
    );
    if let Err(e) = result {
        if e.kind() == io::ErrorKind::Interrupted || !s.stopped {
            return Err(e);
        }
        s.truncate(e.to_string());
    }
    check(cancel)?;
    Ok(s.catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapping_pairs() {
        let encoded = [0x11, 3, 10, 0x1, 2, 0x11, 5, 0xfd, 0];
        assert_eq!(
            pairs(&encoded, 5).unwrap(),
            vec![(Some(10), 3), (None, 2), (Some(7), 5)]
        );
        assert!(pairs(&[0x11, 1, 0xff, 0], 10).is_err());
        assert!(pairs(&encoded, 2).is_err());
        assert!(pairs(&encoded[..7], 10).is_err());
    }
    #[test]
    fn update_sequence() {
        let mut rec = [0u8; 1024];
        rec[..4].copy_from_slice(b"FILE");
        rec[4] = 48;
        rec[6] = 3;
        rec[48..54].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        rec[510..512].copy_from_slice(&[1, 2]);
        assert!(fixup(&mut rec).is_err());
        rec[510..512].copy_from_slice(&[1, 2]);
        rec[1022..].copy_from_slice(&[1, 2]);
        fixup(&mut rec).unwrap();
        assert_eq!(&rec[510..512], &[3, 4]);
        assert_eq!(&rec[1022..], &[5, 6]);
    }
}
