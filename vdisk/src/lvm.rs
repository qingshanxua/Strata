//! Read-only Linux LVM2 PV discovery and logical mapping. Matching uses PV IDs,
//! never the device hints recorded in user-controlled text metadata.
use crate::{util::*, Disk, Format};
use std::{collections::BTreeMap, io, sync::Arc};
mod layer;
use layer::Layer;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LvmVolume {
    pub name: String,
    pub len: u64,
    pub available: bool,
    pub detail: String,
}
struct Segment {
    start: u64,
    len: u64,
    stripe: u64,
    sources: Vec<(usize, u64)>,
}
struct Plan {
    view: LvmVolume,
    segments: Arc<[Segment]>,
    layer: Option<Layer>,
    visible: bool,
}

/// Supply images of PV partitions, or Disk::slice views of their boundaries.
pub fn lvm_volumes(pvs: &mut [Disk]) -> io::Result<Vec<LvmVolume>> {
    Ok(catalog(pvs)?.into_iter().map(|p| p.view).collect())
}
pub fn open_lvm(mut pvs: Vec<Disk>, name: &str) -> io::Result<Disk> {
    let mut plan = catalog(&mut pvs)?
        .into_iter()
        .find(|p| p.view.name == name)
        .ok_or_else(|| arg("未找到指定 LVM 逻辑卷"))?;
    if !plan.view.available {
        return Err(unsupported(plan.view.detail));
    }
    let about = format!("LVM2 · {} · {}", name, plan.view.detail);
    Disk::new(Format::Lvm, plan.view.len, 512, about, move |at, out| {
        if let Some(layer) = plan.layer.as_mut() {
            return layer.read(&mut pvs, at, out);
        }
        read_segments(&plan.segments, &mut pvs, at, out)
    })
}
fn read_segments(
    segments: &[Segment],
    pvs: &mut [Disk],
    mut at: u64,
    mut out: &mut [u8],
) -> io::Result<()> {
    while !out.is_empty() {
        let i = segments.partition_point(|s| s.start + s.len <= at);
        let s = segments.get(i).ok_or_else(|| bad("LVM 段不存在"))?;
        ensure(at >= s.start, "LVM 逻辑卷含空洞")?;
        let d = at - s.start;
        let n = (out.len() as u64)
            .min(s.len - d)
            .min(s.stripe - d % s.stripe) as usize;
        if s.sources.is_empty() {
            out[..n].fill(0)
        } else {
            let count = s.sources.len() as u64;
            let (pv, start) = s.sources[((d / s.stripe) % count) as usize];
            let here = start + d / s.stripe / count * s.stripe + d % s.stripe;
            pvs[pv].exact(here, &mut out[..n])?;
        }
        at += n as u64;
        out = &mut out[n..];
    }
    Ok(())
}

fn crc(data: &[u8]) -> u32 {
    let mut c = 0xf597a6cfu32;
    for &v in data {
        c ^= u32::from(v);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(c & 1))
        }
    }
    c
}
fn mda(disk: &mut Disk, at: u64, limit: u64) -> io::Result<Option<Group>> {
    let mut header = [0u8; 512];
    disk.exact(at, &mut header)?;
    ensure(
        &header[4..20] == b" LVM2 x[5A%r0N*>"
            && le32(&header, 20) == 1
            && crc(&header[4..]) == le32(&header, 0)
            && le64(&header, 24) == at,
        "LVM 元数据区校验失败",
    )?;
    let size = le64(&header, 32);
    ensure(
        size > 512 && (limit == 0 || size <= limit),
        "LVM 元数据区大小异常",
    )?;
    range(at, size, disk.size)?;
    // The first location is the current committed record. Ignore precommit
    // records, ignored locations and stale historical text in the circular area.
    let start = le64(&header, 40);
    let n = le64(&header, 48);
    if start == 0 || n == 0 || le32(&header, 60) & 1 != 0 {
        return Ok(None);
    }
    ensure(
        start >= 512 && start < size && n <= size - 512 && n <= 4 * MIB,
        "LVM 元数据记录过大或越界",
    )?;
    let front = (size - start).min(n) as usize;
    let mut buf = vec![0; n as usize];
    disk.exact(at + start, &mut buf[..front])?;
    if front < buf.len() {
        disk.exact(at + 512, &mut buf[front..])?
    }
    ensure(crc(&buf) == le32(&header, 56), "LVM 元数据正文校验失败")?;
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let mut parser = Parser {
        input: &buf[..end],
        pos: 0,
        nodes: 0,
    };
    let root = parser.map(0)?;
    for (name, item) in root {
        if let Val::Map(m) = item {
            if m.contains_key("physical_volumes") {
                return Ok(Some(Group {
                    seq: m.num("seqno")?,
                    name,
                    body: m,
                }));
            }
        }
    }
    Err(bad("LVM 元数据缺少卷组"))
}
struct Group {
    seq: u64,
    name: String,
    body: Map,
}
fn physical(disk: &mut Disk) -> io::Result<(String, Vec<Group>)> {
    let mut label = [0u8; 512];
    for sector in 0..4u64 {
        if (sector + 1) * 512 > disk.size {
            break;
        }
        disk.exact(512 * sector, &mut label)?;
        if &label[..8] != b"LABELONE" || &label[24..32] != b"LVM2 001" {
            continue;
        }
        ensure(
            le64(&label, 8) == sector && crc(&label[20..]) == le32(&label, 16),
            "LVM 物理卷标签校验失败",
        )?;
        let base = le32(&label, 20) as usize;
        ensure((32..=440).contains(&base), "LVM 物理卷描述偏移无效")?;
        let id = &label[base..base + 32];
        ensure(
            id.iter().all(u8::is_ascii_alphanumeric),
            "LVM 物理卷标识格式异常",
        )?;
        let id = String::from_utf8_lossy(id).into_owned();
        let mut locations = label[base + 40..].chunks_exact(16);
        ensure(locations.any(|r| le64(r, 0) == 0), "LVM 缺少数据区结束符")?;
        let mut groups = Vec::new();
        let mut fault = None;
        for loc in locations {
            let off = le64(loc, 0);
            if off == 0 {
                break;
            }
            match mda(disk, off, le64(loc, 8)) {
                Ok(Some(group)) => groups.push(group),
                Ok(None) => (),
                Err(e) => fault = Some(e),
            }
        }
        if groups.is_empty() {
            if let Some(e) = fault {
                return Err(e);
            }
        }
        return Ok((id, groups));
    }
    Err(bad("前四个扇区未找到 LVM2 标签，请选择物理卷分区"))
}

fn catalog(pvs: &mut [Disk]) -> io::Result<Vec<Plan>> {
    if pvs.is_empty() || pvs.len() > 64 {
        return Err(arg("LVM 需要选择 1 到 64 个物理卷"));
    }
    let mut ids = BTreeMap::new();
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for (i, disk) in pvs.iter_mut().enumerate() {
        let (pv, records) = physical(disk)?;
        ensure(
            ids.insert(pv.clone(), (i, disk.size)).is_none(),
            "多个 LVM 物理卷标识重复",
        )?;
        for g in records {
            let key = g.body.text("id")?.to_owned();
            if let Some(old) = groups.get(&key) {
                if old.seq > g.seq {
                    continue;
                }
                if old.seq == g.seq {
                    ensure(
                        old.body == g.body && old.name == g.name,
                        "同一版本的 LVM 卷组副本不一致",
                    )?;
                    continue;
                }
            }
            groups.insert(key, g);
        }
    }
    ensure(!groups.is_empty(), "LVM 物理卷缺少有效元数据副本")?;
    let mut result = BTreeMap::new();
    for (_, g) in groups {
        let extent = times(g.body.num("extent_size")?, 512)?;
        ensure(extent > 0, "LVM 区段大小为零")?;
        let sources = g.body.sub("physical_volumes")?;
        let Some(Val::Map(lvs)) = g.body.get("logical_volumes") else {
            continue;
        };
        for (name, lv) in lvs {
            let Val::Map(m) = lv else { continue };
            let full = format!("{}/{}", g.name, name);
            let (mut len, mut segments, mut error) = (0, Vec::new(), None);
            let mut kinds = Vec::new();
            for (key, val) in m {
                let Val::Map(seg) = val else { continue };
                if !key.starts_with("segment") {
                    continue;
                }
                let start = times(seg.num("start_extent")?, extent)?;
                let size = times(seg.num("extent_count")?, extent)?;
                ensure(size != 0, "LVM 空段")?;
                len = len.max(plus(start, size)?);
                match parse_segment(seg, sources, &ids, extent, start, size) {
                    Ok(s) => {
                        let kind = match s.sources.len() {
                            0 => "零填充",
                            1 => "线性",
                            _ => "条带",
                        };
                        if !kinds.contains(&kind) {
                            kinds.push(kind)
                        }
                        segments.push(s)
                    }
                    Err(e) => error = Some(e.to_string()),
                }
            }
            segments.sort_by_key(|s| s.start);
            let mut cursor = 0;
            for s in &segments {
                if cursor != s.start {
                    error.get_or_insert_with(|| "逻辑段缺失或重叠".to_string());
                }
                cursor = s.start + s.len
            }
            if len == 0 || cursor != len || segments.len() as u64 != m.num("segment_count")? {
                error.get_or_insert_with(|| "卷段数量或有效容量不匹配".to_string());
            }
            let info = LvmVolume {
                name: full.clone(),
                len,
                available: error.is_none(),
                detail: error.unwrap_or_else(|| {
                    format!(
                        "{} · {} 段 · 版本 {}",
                        kinds.join(" / "),
                        segments.len(),
                        g.seq
                    )
                }),
            };
            let visible = match m.get("status") {
                Some(Val::List(flags)) => flags.iter().any(|s| s == "VISIBLE"),
                _ => true,
            };
            let plan = Plan {
                view: info,
                segments: segments.into(),
                layer: None,
                visible,
            };
            ensure(result.insert(full, plan).is_none(), "多个卷组含同名逻辑卷")?;
        }
        layer::resolve(&mut result, pvs, &g.name, lvs, extent)?;
    }
    Ok(result.into_values().filter(|plan| plan.visible).collect())
}
fn parse_segment(
    seg: &Map,
    sources: &Map,
    ids: &BTreeMap<String, (usize, u64)>,
    extent: u64,
    start: u64,
    len: u64,
) -> io::Result<Segment> {
    let typ = seg.text("type")?;
    if typ == "zero" {
        return Ok(Segment {
            start,
            len,
            stripe: len,
            sources: Vec::new(),
        });
    }
    if typ != "striped" {
        return Err(unsupported(format!("暂未支持 LVM 卷段类型 {typ}")));
    }
    let count = seg.num("stripe_count")?;
    ensure((1..=64).contains(&count), "LVM 条带数量无效")?;
    let stripe = if count == 1 {
        len
    } else {
        times(seg.num("stripe_size")?, 512)?
    };
    ensure(
        stripe > 0 && len % times(stripe, count)? == 0,
        "LVM 条带边界不齐",
    )?;
    let Some(Val::List(items)) = seg.get("stripes") else {
        return Err(bad("LVM 缺少条带列表"));
    };
    ensure(items.len() as u64 == count * 2, "LVM 条带数量不符")?;
    let mut result = Vec::new();
    for pair in items.chunks_exact(2) {
        let src = sources.sub(&pair[0])?;
        let id = src.text("id")?.replace('-', "");
        let &(index, capacity) = ids
            .get(&id)
            .ok_or_else(|| bad(format!("缺少物理卷 {}", pair[0])))?;
        let first = times(src.num("pe_start")?, 512)?;
        let off = times(number(&pair[1])?, extent)?;
        range(off, len / count, times(src.num("pe_count")?, extent)?)?;
        let base = plus(first, off)?;
        range(base, len / count, capacity)?;
        result.push((index, base));
    }
    Ok(Segment {
        start,
        len,
        stripe,
        sources: result,
    })
}

#[derive(PartialEq)]
enum Val {
    Text(String),
    List(Vec<String>),
    Map(Map),
}
type Map = BTreeMap<String, Val>;
trait Fields {
    fn text(&self, k: &str) -> io::Result<&str>;
    fn num(&self, k: &str) -> io::Result<u64> {
        number(self.text(k)?)
    }
    fn sub(&self, k: &str) -> io::Result<&Map>;
}
impl Fields for Map {
    fn text(&self, k: &str) -> io::Result<&str> {
        if let Some(Val::Text(s)) = self.get(k) {
            Ok(s)
        } else {
            Err(bad(format!("LVM 缺少字段 {k}")))
        }
    }
    fn sub(&self, k: &str) -> io::Result<&Map> {
        if let Some(Val::Map(m)) = self.get(k) {
            Ok(m)
        } else {
            Err(bad(format!("LVM 缺少分组 {k}")))
        }
    }
}
fn number(s: &str) -> io::Result<u64> {
    s.parse::<u64>().map_err(|_| bad("LVM 数值字段无效"))
}
struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    nodes: usize,
}
impl Parser<'_> {
    fn peek(&mut self) -> Option<u8> {
        while let Some(&c) = self.input.get(self.pos) {
            if c == b'#' {
                while self.pos < self.input.len() && self.input[self.pos] != b'\n' {
                    self.pos += 1
                }
            } else if c.is_ascii_whitespace() {
                self.pos += 1
            } else {
                return Some(c);
            }
        }
        None
    }
    fn word(&mut self) -> io::Result<String> {
        self.nodes += 1;
        ensure(self.nodes <= 200_000, "LVM 元数据项数超限")?;
        let mut bytes = Vec::new();
        if self.peek() == Some(b'"') {
            self.pos += 1;
            loop {
                let c = *self
                    .input
                    .get(self.pos)
                    .ok_or_else(|| bad("LVM 引号未闭合"))?;
                self.pos += 1;
                if c == b'"' {
                    break;
                }
                if c == b'\\' {
                    bytes.push(
                        *self
                            .input
                            .get(self.pos)
                            .ok_or_else(|| bad("LVM 转义截断"))?,
                    );
                    self.pos += 1;
                } else {
                    bytes.push(c)
                }
            }
        } else {
            let start = self.pos;
            while self.pos < self.input.len() {
                let c = self.input[self.pos];
                if c.is_ascii_whitespace() || b"#,\"={}[]".contains(&c) {
                    break;
                }
                self.pos += 1;
            }
            ensure(self.pos > start, "LVM 意外的分隔符")?;
            bytes.extend_from_slice(&self.input[start..self.pos]);
        }
        ensure(bytes.len() <= 65536, "LVM 字段过长")?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
    fn map(&mut self, depth: u8) -> io::Result<Map> {
        ensure(depth <= 16, "LVM 嵌套层数超限")?;
        let mut entries = Map::new();
        loop {
            match self.peek() {
                Some(b'}') if depth != 0 => {
                    self.pos += 1;
                    break;
                }
                None if depth == 0 => break,
                None => return Err(bad("LVM 分组截断")),
                _ => (),
            }
            let key = self.word()?;
            let value = match self.peek() {
                Some(b'{') => {
                    self.pos += 1;
                    Val::Map(self.map(depth + 1)?)
                }
                Some(b'=') => {
                    self.pos += 1;
                    if self.peek() == Some(b'[') {
                        self.pos += 1;
                        let mut list = Vec::new();
                        while self.peek() != Some(b']') {
                            list.push(self.word()?);
                            match self.peek() {
                                Some(b',') => self.pos += 1,
                                Some(b']') => (),
                                _ => return Err(bad("LVM 数组格式无效")),
                            }
                        }
                        self.pos += 1;
                        Val::List(list)
                    } else {
                        Val::Text(self.word()?)
                    }
                }
                _ => return Err(bad("LVM 元数据分隔符缺失")),
            };
            ensure(entries.insert(key, value).is_none(), "LVM 字段重复")?;
        }
        Ok(entries)
    }
}
