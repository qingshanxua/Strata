//! HFS Plus/HFSX catalog, overflow and attributes B-trees, plus Allocation File bitmap.
//! Supports lightweight Unicode NFC path normalization for macOS NFD names while keeping
//! host paths completely isolated.
use super::*;

type Overflow = HashMap<(u32, u8, u32), [u8; 64]>;
pub(super) struct Hfs {
    block: u64,
    total_blocks: u64,
    free_blocks: u64,
    wrapper_offset: u64,
    dirty: bool,
    catalog: Arc<Map>,
    overflow_file: Option<Arc<Map>>,
    alloc_fork: [u8; 80],
    attr_fork: [u8; 80],
    startup_fork: [u8; 80],
    extra: Overflow,
}

struct Record {
    id: u32,
    parent: u32,
    name: String,
    normalized: bool,
    directory: bool,
    absolute: Option<u64>,
    data: Vec<u8>,
}

fn date1904(v: u32) -> String {
    if v == 0 {
        String::new()
    } else {
        utc(i64::from(v) - 2_082_844_800)
    }
}

/// Lightweight NFC composition for common macOS HFS+ NFD sequences (Hangul Jamo
/// algorithmic composition + common Latin diacritics). Non-NFD strings pass
/// through unchanged with zero extra dependencies.
fn compose_latin(base: char, comb: char) -> Option<char> {
    Some(match (base, comb) {
        // Grave U+0300
        ('A', '\u{0300}') => 'À', ('E', '\u{0300}') => 'È', ('I', '\u{0300}') => 'Ì',
        ('O', '\u{0300}') => 'Ò', ('U', '\u{0300}') => 'Ù',
        ('a', '\u{0300}') => 'à', ('e', '\u{0300}') => 'è', ('i', '\u{0300}') => 'ì',
        ('o', '\u{0300}') => 'ò', ('u', '\u{0300}') => 'ù',
        // Acute U+0301
        ('A', '\u{0301}') => 'Á', ('C', '\u{0301}') => 'Ć', ('E', '\u{0301}') => 'É',
        ('I', '\u{0301}') => 'Í', ('N', '\u{0301}') => 'Ń', ('O', '\u{0301}') => 'Ó',
        ('S', '\u{0301}') => 'Ś', ('U', '\u{0301}') => 'Ú', ('Y', '\u{0301}') => 'Ý',
        ('Z', '\u{0301}') => 'Ź',
        ('a', '\u{0301}') => 'á', ('c', '\u{0301}') => 'ć', ('e', '\u{0301}') => 'é',
        ('i', '\u{0301}') => 'í', ('n', '\u{0301}') => 'ń', ('o', '\u{0301}') => 'ó',
        ('s', '\u{0301}') => 'ś', ('u', '\u{0301}') => 'ú', ('y', '\u{0301}') => 'ý',
        ('z', '\u{0301}') => 'ź',
        // Circumflex U+0302
        ('A', '\u{0302}') => 'Â', ('E', '\u{0302}') => 'Ê', ('I', '\u{0302}') => 'Î',
        ('O', '\u{0302}') => 'Ô', ('U', '\u{0302}') => 'Û',
        ('a', '\u{0302}') => 'â', ('e', '\u{0302}') => 'ê', ('i', '\u{0302}') => 'î',
        ('o', '\u{0302}') => 'ô', ('u', '\u{0302}') => 'û',
        // Tilde U+0303
        ('A', '\u{0303}') => 'Ã', ('N', '\u{0303}') => 'Ñ', ('O', '\u{0303}') => 'Õ',
        ('a', '\u{0303}') => 'ã', ('n', '\u{0303}') => 'ñ', ('o', '\u{0303}') => 'õ',
        // Diaeresis U+0308
        ('A', '\u{0308}') => 'Ä', ('E', '\u{0308}') => 'Ë', ('I', '\u{0308}') => 'Ï',
        ('O', '\u{0308}') => 'Ö', ('U', '\u{0308}') => 'Ü', ('Y', '\u{0308}') => 'Ÿ',
        ('a', '\u{0308}') => 'ä', ('e', '\u{0308}') => 'ë', ('i', '\u{0308}') => 'ï',
        ('o', '\u{0308}') => 'ö', ('u', '\u{0308}') => 'ü', ('y', '\u{0308}') => 'ÿ',
        // Ring above U+030A
        ('A', '\u{030A}') => 'Å', ('a', '\u{030A}') => 'å',
        ('U', '\u{030A}') => 'Ů', ('u', '\u{030A}') => 'ů',
        // Caron U+030C
        ('C', '\u{030C}') => 'Č', ('c', '\u{030C}') => 'č',
        ('S', '\u{030C}') => 'Š', ('s', '\u{030C}') => 'š',
        ('Z', '\u{030C}') => 'Ž', ('z', '\u{030C}') => 'ž',
        // Cedilla U+0327
        ('C', '\u{0327}') => 'Ç', ('c', '\u{0327}') => 'ç',
        // Japanese Kana Dakuten / Handakuten (U+3099 / U+309A)
        (c, '\u{3099}') if matches!(c, '\u{304B}'..='\u{3062}' | '\u{3064}'..='\u{3069}' | '\u{306F}'..='\u{307D}' | '\u{30AB}'..='\u{30C2}' | '\u{30C4}'..='\u{30C9}' | '\u{30CF}'..='\u{30DD}') => {
            char::from_u32(c as u32 + 1)?
        }
        (c, '\u{309A}') if matches!(c, '\u{306F}' | '\u{3072}' | '\u{3075}' | '\u{3078}' | '\u{307B}' | '\u{30CF}' | '\u{30D2}' | '\u{30D5}' | '\u{30D8}' | '\u{30DB}') => {
            char::from_u32(c as u32 + 2)?
        }
        _ => return None,
    })
}

fn normalize_nfc(input: &str) -> (String, bool) {
    let mut out = String::with_capacity(input.len());
    let mut changed = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        // Hangul L + V (+ optional T) composition per Unicode Standard 3.12.
        if ('\u{1100}'..='\u{1112}').contains(&c)
            && i + 1 < chars.len()
            && ('\u{1161}'..='\u{1175}').contains(&chars[i + 1])
        {
            let l = c as u32 - 0x1100;
            let v = chars[i + 1] as u32 - 0x1161;
            let mut t = 0u32;
            let mut step = 2;
            if i + 2 < chars.len() && ('\u{11A8}'..='\u{11C2}').contains(&chars[i + 2]) {
                t = chars[i + 2] as u32 - 0x11A7;
                step = 3;
            }
            if let Some(syl) = char::from_u32(0xAC00 + (l * 21 + v) * 28 + t) {
                out.push(syl);
                changed = true;
                i += step;
                continue;
            }
        }
        if i + 1 < chars.len() {
            if let Some(composed) = compose_latin(c, chars[i + 1]) {
                out.push(composed);
                changed = true;
                i += 2;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    (out, changed)
}

fn decmpfs_summary(data: &[u8]) -> Option<String> {
    if data.len() < 16 || &data[0..4] != b"fpmc" {
        return None;
    }
    let kind = le32(data, 4);
    let uncompressed = le64(data, 8);
    let label = match kind {
        3 => "zlib 内联",
        4 => "zlib 资源分支",
        7 => "LZVN 内联",
        8 => "LZVN 资源分支",
        11 => "LZFSE 内联",
        12 => "LZFSE 资源分支",
        _ => "未知压缩类型",
    };
    Some(format!(
        "HFS+ decmpfs ({label}, type={kind}, 解压长度={uncompressed} B)"
    ))
}

pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    header: &[u8],
) -> io::Result<(Hfs, VolumeInfo)> {
    let mut b = header.to_vec();
    let mut wrapper = None;
    if &b[..2] == b"BD" {
        require(&b[124..126] == b"H+", "经典 HFS 缺少 HFS+ 嵌套卷")?;
        let unit = be32(&b, 20) as u64;
        require(
            unit >= 512 && unit.is_multiple_of(512),
            "HFS 外层分配块大小无效",
        )?;
        let begin = be16(&b, 28) as u64 * 512 + be16(&b, 126) as u64 * unit;
        let len = be16(&b, 128) as u64 * unit;
        require(begin >= 1536 && len >= 2048, "HFS+ 嵌套区间无效")?;
        s.part = Part {
            start: s.part.abs(begin, len)?,
            len,
        };
        b = s.read(1024, 512)?;
        wrapper = Some(begin);
    }
    let typ = match (&b[..2], be16(&b, 2)) {
        (b"H+", 4) => "HFS+",
        (b"HX", 5) => "HFSX",
        _ => return Err(unsupported("未支持的 HFS+ 版本")),
    };
    let block = be32(&b, 40) as u64;
    let blocks = be32(&b, 44) as u64;
    let free = be32(&b, 48) as u64;
    require(
        block.is_power_of_two() && (512..=1 << 30).contains(&block) && blocks > 0 && free <= blocks,
        "HFS+ 分配块大小或计数异常",
    )?;
    let bytes = mul(blocks, block)?;
    s.part = s.part.within(bytes)?;
    let attrs = be32(&b, 4);
    let dirty = (attrs & 0x100) == 0 || (attrs & 0x800) != 0;
    if dirty {
        s.warn("HFS+ 未正常卸载或存在不一致标记，未回放日志");
    }
    let mut extra = Overflow::new();
    let overflow_file = if be64(&b, 192) > 0 {
        Some(
            fork(s, block, &extra, 3, 0, &b[192..272])
                .map_err(|e| invalid(format!("HFS+ 扩展区段索引自身的首八段不足或无效 · {e}")))?,
        )
    } else {
        None
    };
    let mut deferred = overflow_file.clone();
    // Only preload the overflow tree if the catalog itself needs its records.
    let first_blocks: u64 = b[288..352]
        .as_chunks::<8>()
        .0
        .iter()
        .map(|v| be32(v, 4) as u64)
        .sum();
    if first_blocks < be32(&b, 284) as u64 {
        if let Some(file) = deferred.take() {
            extra = overflow(s, &file)?;
        }
    }
    let catalog = fork(s, block, &extra, 4, 0, &b[272..352])?;
    let mut label = String::new();
    leaves(s, &catalog, true, |_, rec, _| {
        if let Some(row) = parse(rec, None)? {
            if row.id == 2 && row.parent == 1 && row.directory {
                label = component(&row.name).unwrap_or_default();
            }
        }
        Ok(())
    })?;
    let alloc_fork: [u8; 80] = b[112..192].try_into().unwrap();
    let attr_fork: [u8; 80] = b[352..432].try_into().unwrap();
    let startup_fork: [u8; 80] = b[432..512].try_into().unwrap();
    let mut details = vec![
        ("总分配块".into(), blocks.to_string()),
        ("空闲块".into(), free.to_string()),
        ("卷头文件数".into(), be32(&b, 32).to_string()),
        ("卷头目录数".into(), be32(&b, 36).to_string()),
        ("修改时间".into(), date1904(be32(&b, 20))),
        (
            "日志".into(),
            if attrs & 0x2000 != 0 {
                "启用，未回放"
            } else {
                "未启用"
            }
            .into(),
        ),
        (
            "读写边界".into(),
            "只读（目录/资源分支/硬链接/符号链接/UTF-8 NFC 规范化/内联 xattr、Allocation File 已用块识别与 Catalog B-tree 删除恢复）".into(),
        ),
    ];
    if let Some(offset) = wrapper {
        details.push(("HFS+ 嵌套卷相对起点".into(), offset.to_string()));
    }
    let info = VolumeInfo {
        fs: typ.into(),
        label,
        bytes,
        block_size: block as u32,
        details,
    };
    Ok((
        Hfs {
            block,
            total_blocks: blocks,
            free_blocks: free,
            wrapper_offset: wrapper.unwrap_or(0),
            dirty,
            catalog,
            overflow_file,
            alloc_fork,
            attr_fork,
            startup_fork,
            extra,
        },
        info,
    ))
}

fn fork<R: Read + Seek>(
    s: &Source<'_, R>,
    block: u64,
    extra: &Overflow,
    id: u32,
    kind: u8,
    data: &[u8],
) -> io::Result<Arc<Map>> {
    require(data.len() >= 80, "HFS+ 文件分支描述被截断")?;
    let size = be64(data, 0);
    let blocks = be32(data, 12) as u64;
    require(
        mul(blocks, block)? <= s.part.len && size <= blocks * block,
        "HFS+ 文件分支长度超过分配大小",
    )?;
    let mut m = Map::new(s.opt.max_fragments);
    let mut at = 0;
    let mut record = &data[16..80];
    let mut runs = 0;
    loop {
        check(s.stop)?;
        let mut gap = false;
        for x in record.as_chunks::<8>().0 {
            let physical = be32(x, 0) as u64;
            let count = be32(x, 4) as u64;
            if count == 0 {
                gap = true;
                continue;
            }
            require(!gap && at + count <= blocks, "HFS+ 区段数量或位置无效")?;
            runs += 1;
            require(
                runs <= s.opt.max_fragments.min(1 << 20),
                "HFS+ 文件区段数超过上限",
            )?;
            m.disk(s.part, mul(physical, block)?, mul(count, block)?)?;
            at += count;
        }
        if at == blocks {
            break;
        }
        require(!gap, "HFS+ 数据区段不足")?;
        record = extra
            .get(&(id, kind, at as u32))
            .ok_or_else(|| invalid("HFS+ 缺少扩展区段记录"))?;
    }
    let mut spans: Vec<_> = m.ranges().collect();
    spans.sort_unstable();
    require(
        spans.windows(2).all(|a| a[0].0 + a[0].1 <= a[1].0),
        "HFS+ 文件数据区段重叠",
    )?;
    m.finish(size)
}

/// Follow the leaf chain explicitly, so malformed index separators never
/// redirect a lookup. Offsets grow backwards from the end of each node.
fn leaves<R: Read + Seek, F: FnMut(&mut Source<'_, R>, &[u8], Option<u64>) -> io::Result<()>>(
    s: &mut Source<'_, R>,
    map: &Map,
    first: bool,
    mut visit: F,
) -> io::Result<()> {
    let h = s.map_bytes(map, 0, 64)?;
    require(h[8] == 1 && be16(&h, 10) >= 1, "HFS+ B 树头无效")?;
    let unit = be16(&h, 32) as usize;
    let total = be32(&h, 36);
    let count = be32(&h, 20) as u64;
    let mut next = be32(&h, 24);
    let last = be32(&h, 28);
    require(
        unit.is_power_of_two()
            && (512..=32768).contains(&unit)
            && total > 0
            && total as u64 * unit as u64 <= map.size
            && next < total
            && last < total,
        "HFS+ B 树节点几何参数无效",
    )?;
    let mut prev = 0;
    let mut seen = 0;
    let mut rows = 0;
    while next != 0 {
        require(
            next < total && seen < total,
            "HFS+ B 树叶节点越界或形成环路",
        )?;
        let at = next as u64 * unit as u64;
        let b = s.map_bytes(map, at, unit)?;
        require(
            b[8] == 0xff && b[9] == 1 && be32(&b, 4) == prev,
            "HFS+ B 树叶节点类型或反向链接异常",
        )?;
        let n = be16(&b, 10) as usize;
        require(n != 0 && n <= (unit - 16) / 2, "HFS+ B 树叶节点记录数异常")?;
        let end = unit - 2 * (n + 1);
        for i in 0..n {
            let a = be16(&b, unit - 2 * (i + 1)) as usize;
            let z = be16(&b, unit - 2 * (i + 2)) as usize;
            require(a >= 14 && a < z && z <= end, "HFS+ B 树记录边界异常")?;
            rows += 1;
            if rows > s.opt.max_records {
                s.stopped = true;
                return Err(invalid("HFS+ B 树记录达到扫描上限"));
            }
            visit(s, &b[a..z], map.absolute_at(at + a as u64))?;
            if first {
                return Ok(());
            }
        }
        prev = next;
        next = be32(&b, 0);
        seen += 1;
    }
    require(
        prev == last && rows == count,
        "HFS+ B 树叶链或记录总数不完整",
    )
}

fn overflow<R: Read + Seek>(s: &mut Source<'_, R>, map: &Map) -> io::Result<Overflow> {
    let mut extra = Overflow::new();
    leaves(s, map, false, |s, b, _| {
        require(b.len() >= 76 && be16(b, 0) == 10, "HFS+ 扩展区段键异常")?;
        require(matches!(b[2], 0 | 255), "HFS+ 扩展区段分支类型未知")?;
        let key = (be32(b, 4), b[2], be32(b, 8));
        require(
            extra.len() < s.opt.max_catalog_bytes / 192,
            "HFS+ 扩展区段索引达到内存上限",
        )?;
        require(
            extra.insert(key, b[12..76].try_into().unwrap()).is_none(),
            "HFS+ 扩展区段键重复",
        )
    })?;
    Ok(extra)
}

fn read_attributes<R: Read + Seek>(
    s: &mut Source<'_, R>,
    map: &Map,
) -> io::Result<HashMap<u32, Vec<(String, Vec<u8>)>>> {
    let mut out: HashMap<u32, Vec<(String, Vec<u8>)>> = HashMap::new();
    let mut total_bytes = 0usize;
    leaves(s, map, false, |_, b, _| {
        if b.len() < 16 {
            return Ok(());
        }
        let key_len = be16(b, 0) as usize + 2;
        if key_len < 14 || key_len > b.len() {
            return Ok(());
        }
        let file_id = be32(b, 4);
        let name_chars = be16(b, 12) as usize;
        if 14 + name_chars * 2 > key_len {
            return Ok(());
        }
        let units: Vec<u16> = b[14..14 + name_chars * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| be16(v, 0))
            .collect();
        let (attr_name, _) = normalize_nfc(&String::from_utf16_lossy(&units));
        let d = &b[key_len..];
        if d.len() < 16 {
            return Ok(());
        }
        // kHFSPlusAttrInlineData = 0x10
        if be32(d, 0) == 0x10 {
            let attr_size = be32(d, 12) as usize;
            if 16 + attr_size <= d.len() && attr_size <= 65536 {
                total_bytes = total_bytes.saturating_add(attr_size + attr_name.len() + 32);
                if total_bytes <= 16 << 20 {
                    out.entry(file_id)
                        .or_default()
                        .push((attr_name, d[16..16 + attr_size].to_vec()));
                }
            }
        }
        Ok(())
    })?;
    Ok(out)
}

fn parse(b: &[u8], absolute: Option<u64>) -> io::Result<Option<Record>> {
    require(b.len() >= 10, "HFS+ 目录记录过短")?;
    let key = be16(b, 0) as usize + 2;
    let chars = be16(b, 6) as usize;
    require(
        chars <= 255 && key == 8 + chars * 2 && key + 2 <= b.len(),
        "HFS+ 目录键大小无效",
    )?;
    let d = &b[key..];
    let (directory, size) = match be16(d, 0) {
        1 => (true, 88),
        2 => (false, 248),
        3 | 4 => return Ok(None),
        _ => return Err(invalid("未知 HFS+ 目录记录类型")),
    };
    require(d.len() >= size, "HFS+ 目录数据记录被截断")?;
    let units: Vec<_> = b[8..key]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|v| be16(v, 0))
        .collect();
    let raw_name = String::from_utf16_lossy(&units);
    require(!raw_name.is_empty(), "HFS+ 目录项名称为空")?;
    // Keep internal private directory sentinel names intact before NFC normalization.
    let (name, normalized) = if raw_name.starts_with("\0\0\0\0HFS+ Private") {
        (raw_name, false)
    } else {
        normalize_nfc(&raw_name)
    };
    Ok(Some(Record {
        id: be32(d, 8),
        parent: be32(b, 2),
        name,
        normalized,
        directory,
        absolute,
        data: d[..size].to_vec(),
    }))
}

fn path(
    row: &Record,
    rows: &[Record],
    by_id: &HashMap<u32, usize>,
    max_depth: usize,
) -> io::Result<String> {
    let mut parts = Vec::new();
    let mut p = row;
    loop {
        require(
            parts.len() < max_depth.min(512),
            "HFS+ 目录层次过深或存在环路",
        )?;
        parts.push(component(&p.name).ok_or_else(|| invalid("HFS+ 目录名称无效"))?);
        if p.parent == 2 {
            break;
        }
        p = &rows[*by_id
            .get(&p.parent)
            .ok_or_else(|| invalid("HFS+ 缺少父目录记录"))?];
        require(p.directory, "HFS+ 父项并非目录")?;
    }
    parts.reverse();
    Ok(format!("/{}", parts.join("/")))
}

impl Hfs {
    fn ensure_overflow<R: Read + Seek>(&mut self, s: &mut Source<'_, R>) -> io::Result<()> {
        if self.extra.is_empty() {
            if let Some(file) = self.overflow_file.as_ref() {
                self.extra = overflow(s, file)?;
            }
        }
        Ok(())
    }

    pub fn scan<R: Read + Seek>(&mut self, s: &mut Source<'_, R>) -> io::Result<()> {
        let want_deleted = s.opt.include_deleted;
        self.ensure_overflow(s)?;
        let mut xattrs_map: HashMap<u32, Vec<(String, Vec<u8>)>> = HashMap::new();
        if be64(&self.attr_fork, 0) > 0 {
            if let Ok(attr_map) = fork(s, self.block, &self.extra, 8, 0, &self.attr_fork) {
                match read_attributes(s, &attr_map) {
                    Ok(m) => xattrs_map = m,
                    Err(e) => s.skip("HFS+ 扩展属性树", e)?,
                }
            }
        }
        let mut rows = Vec::new();
        let mut by_id = HashMap::new();
        let mut cost = 0usize;
        leaves(s, &self.catalog, false, |s, rec, abs| {
            check(s.stop)?;
            let row = match parse(rec, abs) {
                Ok(Some(v)) => v,
                Ok(None) => return Ok(()),
                Err(e) => return s.skip("HFS+ 目录", e),
            };
            cost = cost.saturating_add(192 + row.name.len() + row.data.len());
            if cost > s.opt.max_catalog_bytes {
                s.stopped = true;
                return Err(invalid("HFS+ 目录索引达到内存上限"));
            }
            if by_id.contains_key(&row.id) {
                s.truncate("HFS+ 目录对象编号重复");
                return Ok(());
            }
            by_id.insert(row.id, rows.len());
            rows.push(row);
            Ok(())
        })?;
        let root = by_id
            .get(&2)
            .map(|&i| &rows[i])
            .ok_or_else(|| invalid("HFS+ 缺少根目录"))?;
        require(root.directory && root.parent == 1, "HFS+ 根目录记录无效")?;
        s.catalog.info.label = component(&root.name).unwrap_or_default();
        let private = rows
            .iter()
            .find(|e| e.directory && e.parent == 2 && e.name == "\0\0\0\0HFS+ Private Data");
        let private_dirs = rows.iter().find(|e| {
            e.directory && e.parent == 2 && e.name == "\0\0\0\0HFS+ Private Directory Data\r"
        });
        let mut link_targets = HashMap::new();
        if let Some(dir) = private {
            for r in rows.iter().filter(|r| r.parent == dir.id && !r.directory) {
                if let Some(num) = r
                    .name
                    .strip_prefix("iNode")
                    .and_then(|v| v.parse::<u32>().ok())
                {
                    link_targets.insert(num, r);
                }
            }
        }
        let mut dir_link_targets = HashMap::new();
        if let Some(dir) = private_dirs {
            for r in rows.iter().filter(|r| r.parent == dir.id && r.directory) {
                if let Some(num) = r
                    .name
                    .strip_prefix("dir_")
                    .and_then(|v| v.parse::<u32>().ok())
                {
                    dir_link_targets.insert(num, r);
                }
            }
        }
        for row in &rows {
            check(s.stop)?;
            if row.id == 2 {
                continue;
            }
            if !s.opt.include_system
                && (private.is_some_and(|d| row.id == d.id || row.parent == d.id)
                    || private_dirs.is_some_and(|d| row.id == d.id || row.parent == d.id))
            {
                continue;
            }
            let name = match path(row, &rows, &by_id, s.opt.max_depth) {
                Ok(v) => v,
                Err(e) => {
                    s.skip(&row.name, e)?;
                    continue;
                }
            };
            let mut actual = row;
            let mut note = String::new();
            let mut available = true;
            if !row.directory && &row.data[48..56] == b"hlnkhfs+" {
                let reference = be32(&row.data, 44);
                if let Some(&target) = link_targets.get(&reference) {
                    actual = target;
                    note = "HFS+ 硬链接".into();
                } else {
                    available = false;
                    note = "硬链接缺少对应的私有数据记录".into();
                }
            }
            if !row.directory && &row.data[48..52] == b"fdrp" {
                let reference = be32(&row.data, 44);
                available = false;
                if let Some(&target) = dir_link_targets.get(&reference) {
                    note = format!("目录硬链接 -> dir_{reference} (CNID {})", target.id);
                } else {
                    note = "目录硬链接，仅显示元数据".into();
                }
            }
            let d = &actual.data;
            let size = if row.directory { 0 } else { be64(d, 88) };
            let mut entry = Entry::new(name.clone(), row.directory, false, size, row.absolute);
            entry.modified = date1904(be32(d, 16));
            entry.created = date1904(be32(d, 12));
            entry.accessed = date1904(be32(d, 24));
            entry.attributes = posix_mode(be16(d, 42));
            entry.annotate(&note);
            if row.normalized {
                entry.annotate("UTF-8 NFC 路径规范化");
            }
            let file_xattrs = xattrs_map.get(&actual.id);
            if !row.directory && available {
                let mode = be16(d, 42) >> 12;
                if d[41] & 0x20 != 0 {
                    if let Some(summary) = file_xattrs
                        .and_then(|list| list.iter().find(|(k, _)| k == "com.apple.decmpfs"))
                        .and_then(|(_, v)| decmpfs_summary(v))
                    {
                        entry.annotate(summary);
                    } else {
                        entry.annotate("HFS+ 系统压缩文件，仅显示分支元数据");
                    }
                } else if !matches!(mode, 0 | 8 | 10) {
                    entry.annotate("特殊文件，仅显示元数据");
                } else {
                    if mode == 10 {
                        entry.annotate("符号链接，仅导出链接文本");
                    }
                    self.attach(s, &mut entry, actual.id, 0, &d[88..168])?;
                }
            }
            let mut xattr_entries = Vec::new();
            if s.opt.include_streams {
                if let Some(attrs) = file_xattrs {
                    if !attrs.is_empty() {
                        entry.annotate(format!("扩展属性 {} 项", attrs.len()));
                        for (aname, aval) in attrs {
                            let Some(safe) = component(aname) else {
                                continue;
                            };
                            let mut xe = Entry::new(
                                format!("{name}:xattr.{safe}"),
                                false,
                                false,
                                aval.len() as u64,
                                row.absolute,
                            );
                            xe.modified = entry.modified.clone();
                            xe.created = entry.created.clone();
                            xe.accessed = entry.accessed.clone();
                            xe.annotate("HFS+ 扩展属性 (xattr)");
                            let mut map = Map::new(1);
                            map.inline(aval.clone())?;
                            xe.set_data(map.finish(xe.size)?);
                            xattr_entries.push(xe);
                        }
                    }
                }
            }
            s.push(entry)?;
            for xe in xattr_entries {
                s.push(xe)?;
            }
            if !row.directory && available && s.opt.include_streams && be64(d, 168) > 0 {
                let mut e = Entry::new(
                    format!("{name}:rsrc"),
                    false,
                    false,
                    be64(d, 168),
                    row.absolute,
                );
                e.modified = date1904(be32(d, 16));
                e.created = date1904(be32(d, 12));
                e.accessed = date1904(be32(d, 24));
                e.attributes = posix_mode(be16(d, 42));
                e.annotate("HFS+ 资源分支原始字节");
                self.attach(s, &mut e, actual.id, 255, &d[168..248])?;
                s.push(e)?;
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
            if let Err(err) = self.scan_deleted_catalog(s, &rows, &by_id, &live_paths) {
                if err.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(err);
                }
                s.warn(format!("HFS+ 删除记录扫描部分跳过 · {err}"));
            }
        }
        Ok(())
    }

    fn try_parse_deleted_record(
        &self,
        slice: &[u8],
        absolute: Option<u64>,
    ) -> Option<(Record, usize)> {
        if slice.len() < 10 {
            return None;
        }
        let key_len = be16(slice, 0) as usize;
        if !(8..=516).contains(&key_len) || !key_len.is_multiple_of(2) {
            return None;
        }
        let parent = be32(slice, 2);
        let chars = be16(slice, 6) as usize;
        if parent < 2 || chars == 0 || chars > 255 || key_len != 6 + chars * 2 {
            return None;
        }
        let data_off = 2 + key_len;
        if data_off + 2 > slice.len() {
            return None;
        }
        let (directory, rec_size) = match be16(slice, data_off) {
            1 => (true, 88usize),
            2 => (false, 248usize),
            _ => return None,
        };
        let total_len = data_off + rec_size;
        if total_len > slice.len() {
            return None;
        }
        let d = &slice[data_off..total_len];
        let id = be32(d, 8);
        // User files and folders always have CNID >= 16 (CNIDs 1..15 are reserved metadata).
        if id < 16 {
            return None;
        }
        // Validate UTF-16BE filename (reject control characters / NULs to prevent false positives).
        let units: Vec<u16> = slice[8..data_off]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| be16(v, 0))
            .collect();
        if units.iter().any(|&u| u < 0x20 || u == 0x7f) {
            return None;
        }
        let raw_name = String::from_utf16(&units).ok()?;
        if raw_name.is_empty() || raw_name.contains('/') {
            return None;
        }
        let (name, normalized) = normalize_nfc(&raw_name);
        component(&name)?;
        // Validate fork geometry strictly for file records to suppress random slack noise.
        if !directory {
            let size = be64(d, 88);
            let fork_blocks = be32(d, 100) as u64;
            let max_bytes = fork_blocks.checked_mul(self.block)?;
            if fork_blocks > self.total_blocks || size > max_bytes {
                return None;
            }
            let mut sum_blocks = 0u64;
            let mut saw_zero = false;
            let mut extents = Vec::new();
            for chunk in d[104..168].as_chunks::<8>().0 {
                let start = be32(chunk, 0) as u64;
                let count = be32(chunk, 4) as u64;
                if count == 0 {
                    if start != 0 {
                        return None;
                    }
                    saw_zero = true;
                    continue;
                }
                if saw_zero || start.checked_add(count)? > self.total_blocks {
                    return None;
                }
                extents.push((start, start + count));
                sum_blocks = sum_blocks.checked_add(count)?;
            }
            if sum_blocks > fork_blocks || (fork_blocks > 0 && sum_blocks == 0) {
                return None;
            }
            extents.sort_unstable();
            if !extents.windows(2).all(|w| w[0].1 <= w[1].0) {
                return None;
            }
        } else {
            // Folder flags high byte should be 0 on standard HFS+/HFSX records.
            if d[2] != 0 {
                return None;
            }
        }
        Some((
            Record {
                id,
                parent,
                name,
                normalized,
                directory,
                absolute,
                data: d.to_vec(),
            },
            total_len,
        ))
    }

    fn scan_deleted_catalog<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        live_rows: &[Record],
        live_by_id: &HashMap<u32, usize>,
        live_paths: &HashSet<String>,
    ) -> io::Result<()> {
        let h = s.map_bytes(&self.catalog, 0, 64)?;
        if h[8] != 1 {
            return Ok(());
        }
        let unit = be16(&h, 32) as usize;
        let total = be32(&h, 36);
        if !unit.is_power_of_two()
            || !(512..=32768).contains(&unit)
            || total <= 1
            || (total as u64) * (unit as u64) > self.catalog.size
        {
            return Ok(());
        }

        // Collect the set of active leaf node indices so we know which nodes are freed/unlinked.
        let mut active_leaves = HashSet::new();
        let mut cur = be32(&h, 24);
        while cur != 0 && cur < total && active_leaves.insert(cur) {
            check(s.stop)?;
            let at = cur as u64 * unit as u64;
            let Ok(hdr) = s.map_bytes(&self.catalog, at, 14) else {
                break;
            };
            cur = be32(&hdr, 0);
        }

        let mut recovered: HashMap<u32, (Record, &'static str)> = HashMap::new();
        let scan_nodes = total.min(16384);

        for node_idx in 1..scan_nodes {
            check(s.stop)?;
            let at = node_idx as u64 * unit as u64;
            let Ok(b) = s.map_bytes(&self.catalog, at, unit) else {
                continue;
            };
            let is_active_leaf = active_leaves.contains(&node_idx);
            let is_leaf_shape = b[8] == 0xff && b[9] == 1;
            if !is_active_leaf && !is_leaf_shape {
                continue;
            }
            let n = be16(&b, 10) as usize;
            let offsets_valid = n <= (unit - 16) / 2;
            let table_start = if offsets_valid {
                unit - 2 * (n + 1)
            } else {
                unit
            };

            // 1) For freed/unlinked leaf nodes, inspect both their intact record slots and slack tail.
            let mut slack_start = 14usize;
            if offsets_valid {
                let free_off = be16(&b, unit - 2 * (n + 1)) as usize;
                if !is_active_leaf {
                    for i in 0..n {
                        let a = be16(&b, unit - 2 * (i + 1)) as usize;
                        let z = be16(&b, unit - 2 * (i + 2)) as usize;
                        if a >= 14 && a < z && z <= table_start {
                            let abs = self.catalog.absolute_at(at + a as u64);
                            if let Some((rec, _)) = self.try_parse_deleted_record(&b[a..z], abs) {
                                if !live_by_id.contains_key(&rec.id) {
                                    recovered
                                        .entry(rec.id)
                                        .or_insert((rec, "HFS+ 已释放 Catalog 叶节点记录"));
                                }
                            }
                        }
                    }
                }
                if free_off >= 14 && free_off <= table_start {
                    slack_start = free_off;
                }
            }

            // 2) Scan unzeroed slack space inside active and freed leaf nodes (2-byte aligned).
            let mut pos = slack_start;
            while pos + 96 <= table_start {
                let abs = self.catalog.absolute_at(at + pos as u64);
                if let Some((rec, consumed)) =
                    self.try_parse_deleted_record(&b[pos..table_start], abs)
                {
                    if !live_by_id.contains_key(&rec.id) {
                        let tag = if is_active_leaf {
                            "HFS+ Catalog 活跃叶节点尾部残留记录"
                        } else {
                            "HFS+ Catalog 已释放叶节点残留记录"
                        };
                        recovered.entry(rec.id).or_insert((rec, tag));
                    }
                    pos += consumed.max(2);
                } else {
                    pos += 2;
                }
            }
        }

        if recovered.is_empty() {
            return Ok(());
        }

        // Open Allocation File (CNID 6) for exact MSB-first overwrite conflict scoring.
        let alloc_map = if be64(&self.alloc_fork, 0) > 0 {
            fork(s, self.block, &self.extra, 6, 0, &self.alloc_fork).ok()
        } else {
            None
        };
        let mut alloc_win_pos = u64::MAX;
        let mut alloc_win = Vec::new();
        let mut is_block_allocated = |s: &mut Source<'_, R>, blk: u64| -> io::Result<bool> {
            let Some(amap) = alloc_map.as_ref() else {
                return Ok(false);
            };
            let byte_idx = blk / 8;
            if byte_idx >= amap.size {
                return Ok(true);
            }
            if alloc_win_pos == u64::MAX
                || !(alloc_win_pos..alloc_win_pos + alloc_win.len() as u64).contains(&byte_idx)
            {
                let win_start = byte_idx & !65535;
                let win_len = (amap.size - win_start).min(65536) as usize;
                alloc_win = s.map_bytes(amap, win_start, win_len)?;
                alloc_win_pos = win_start;
            }
            let byte = alloc_win[(byte_idx - alloc_win_pos) as usize];
            // HFS+ Allocation File is MSB-first (bit 7 = block 0).
            Ok(byte & (0x80u8 >> (blk % 8)) != 0)
        };

        // Reconstruct original paths using live directories plus recovered deleted directories.
        let mut ids: Vec<u32> = recovered.keys().copied().collect();
        ids.sort_unstable();
        let mut emitted_paths = HashSet::new();
        let mut found_any = 0usize;

        for id in ids {
            check(s.stop)?;
            let (rec, src_note) = &recovered[&id];
            let full_path = {
                let mut parts = vec![component(&rec.name).unwrap_or_else(|| format!("cnid_{id}"))];
                let mut cur_parent = rec.parent;
                let mut visited = HashSet::from([rec.id]);
                let mut anchored = cur_parent == 2;
                for _ in 0..s.opt.max_depth.min(256) {
                    if cur_parent == 2 {
                        anchored = true;
                        break;
                    }
                    if !visited.insert(cur_parent) {
                        break;
                    }
                    if let Some(&live_idx) = live_by_id.get(&cur_parent) {
                        let p = &live_rows[live_idx];
                        if p.directory {
                            if let Ok(base) = path(p, live_rows, live_by_id, s.opt.max_depth) {
                                parts.reverse();
                                let joined = parts.join("/");
                                parts = vec![format!("{base}/{joined}")];
                                anchored = true;
                            }
                        }
                        break;
                    } else if let Some((del_dir, _)) = recovered.get(&cur_parent) {
                        if del_dir.directory {
                            if let Some(seg) = component(&del_dir.name) {
                                parts.push(seg);
                                cur_parent = del_dir.parent;
                                continue;
                            }
                        }
                        break;
                    } else {
                        break;
                    }
                }
                if anchored && parts.len() == 1 && parts[0].starts_with('/') {
                    parts.pop().unwrap()
                } else if anchored {
                    parts.reverse();
                    format!("/{}", parts.join("/"))
                } else {
                    parts.reverse();
                    format!("/[已删除]/{}", parts.join("/"))
                }
            };

            let final_path = if live_paths.contains(&full_path)
                || !emitted_paths.insert(full_path.clone())
            {
                let (dir, name) = full_path.rsplit_once('/').unwrap_or(("", &full_path));
                format!("{dir}/[已删除_{id}]_{name}")
            } else {
                full_path
            };

            let d = &rec.data;
            let size = if rec.directory { 0 } else { be64(d, 88) };
            let mut entry = Entry::new(final_path, rec.directory, true, size, rec.absolute);
            entry.modified = date1904(be32(d, 16));
            entry.created = date1904(be32(d, 12));
            entry.accessed = date1904(be32(d, 24));
            entry.attributes = posix_mode(be16(d, 42));
            entry.annotate(src_note);
            if rec.normalized {
                entry.annotate("UTF-8 NFC 路径规范化");
            }

            if rec.directory {
                entry.set_recovery(RecoveryHealth::metadata_only(
                    "已删除目录（源自 Catalog 残留）",
                ));
            } else if size == 0 {
                let m = Map::new(1);
                entry.set_data(m.finish(0)?);
                entry.set_recovery(RecoveryHealth::resident("空文件（0 字节）"));
            } else {
                let mode = be16(d, 42) >> 12;
                if d[41] & 0x20 != 0 {
                    entry.annotate("HFS+ 历史压缩文件仅保留元数据");
                    entry.set_recovery(RecoveryHealth::metadata_only("已删除压缩文件暂仅显示元数据"));
                } else if !matches!(mode, 0 | 8 | 10) {
                    entry.annotate("特殊文件，仅显示元数据");
                    entry.set_recovery(RecoveryHealth::metadata_only("特殊文件仅显示元数据"));
                } else {
                    if mode == 10 {
                        entry.annotate("符号链接，仅导出链接文本");
                    }
                    match fork(s, self.block, &self.extra, rec.id, 0, &d[88..168]) {
                        Ok(map) => {
                            let health = if alloc_map.is_some() {
                                let mut total_blks = 0u64;
                                let mut conflicted = 0u64;
                                let mut first_conflicted = false;
                                let mut saw_first = false;
                                for (abs_off, len) in map.ranges() {
                                    if abs_off < s.part.start {
                                        continue;
                                    }
                                    let rel = abs_off - s.part.start;
                                    let b0 = rel / self.block;
                                    let b1 = (rel + len).div_ceil(self.block);
                                    for blk in b0..b1 {
                                        check(s.stop)?;
                                        let busy = is_block_allocated(s, blk)?;
                                        if !saw_first {
                                            first_conflicted = busy;
                                            saw_first = true;
                                        }
                                        if busy {
                                            conflicted += 1;
                                        }
                                        total_blks += 1;
                                        if total_blks >= 65536 {
                                            break;
                                        }
                                    }
                                    if total_blks >= 65536 {
                                        break;
                                    }
                                }
                                RecoveryHealth::from_conflicts(
                                    total_blks,
                                    conflicted,
                                    first_conflicted,
                                    false,
                                    "分配块",
                                )
                            } else {
                                RecoveryHealth::unknown("未读取到 Allocation File，覆盖风险未知")
                            };
                            let attach = health.conflicted_units == 0 || s.opt.allow_overwritten;
                            if health.conflicted_units > 0 && !health.reason.is_empty() {
                                entry.annotate(&health.reason);
                            }
                            entry.set_recovery(health);
                            if attach {
                                entry.set_data(map);
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            entry.annotate(&msg);
                            entry.set_recovery(RecoveryHealth::metadata_only(msg));
                        }
                    }
                }
            }
            s.push(entry)?;
            found_any += 1;
        }
        if found_any > 0 {
            s.detail("找回已删除 HFS+ 项", found_any);
        }
        Ok(())
    }

    pub(super) fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        if self.dirty {
            a.warn("HFS+ 卷未正常卸载或存在不一致标记，完整保留分区");
            return Ok(());
        }
        if be64(&self.alloc_fork, 0) == 0 {
            a.warn("HFS+ 卷头未包含分配文件，完整保留分区");
            return Ok(());
        }
        self.ensure_overflow(s)?;
        let alloc_map = match fork(s, self.block, &self.extra, 6, 0, &self.alloc_fork) {
            Ok(m) => m,
            Err(e) => {
                a.warn(format!("HFS+ Allocation File 解析失败，完整保留分区 · {e}"));
                return Ok(());
            }
        };
        let need_bytes = self.total_blocks.div_ceil(8);
        if alloc_map.size < need_bytes {
            a.warn("HFS+ Allocation File 长度短于总块数位图，完整保留分区");
            return Ok(());
        }

        // Protect primary volume header, alternate volume header, wrapper head (if any),
        // and all critical system files.
        let vol_bytes = mul(self.total_blocks, self.block)?;
        let head_protect = 1536u64.max(self.block).min(vol_bytes);
        a.protect(s.part.abs(0, head_protect)?, head_protect)?;
        let tail_protect = 1024u64.max(self.block).min(vol_bytes);
        a.protect(
            s.part.abs(vol_bytes - tail_protect, tail_protect)?,
            tail_protect,
        )?;
        a.protect_map(&alloc_map)?;
        a.protect_map(&self.catalog)?;
        if let Some(ov) = &self.overflow_file {
            a.protect_map(ov)?;
        }
        if be64(&self.attr_fork, 0) > 0 {
            if let Ok(m) = fork(s, self.block, &self.extra, 8, 0, &self.attr_fork) {
                a.protect_map(&m)?;
            }
        }
        if be64(&self.startup_fork, 0) > 0 {
            if let Ok(m) = fork(s, self.block, &self.extra, 7, 0, &self.startup_fork) {
                a.protect_map(&m)?;
            }
        }

        // HFS+ Allocation File uses MSB-first bit ordering (bit 7 = block 0).
        // Flip bit order per byte before passing to LSB-first Collector::bits.
        let mut start = 0u64;
        let mut free_seen = 0u64;
        while start < self.total_blocks {
            check(s.stop)?;
            a.progress(start, self.total_blocks);
            let take = (self.total_blocks - start).min(8 << 20);
            let mut raw = s.map_bytes(&alloc_map, start / 8, take.div_ceil(8) as usize)?;
            for byte in &mut raw {
                *byte = byte.reverse_bits();
            }
            let base = add(self.wrapper_offset, mul(start, self.block)?)?;
            free_seen += a.bits(&raw, take, base, self.block)?;
            start += take;
        }
        if free_seen != self.free_blocks {
            a.warn(format!(
                "HFS+ 卷头空闲块计数（{}）与 Allocation File 位图（{}）存在差异，已按位图保守处理",
                self.free_blocks, free_seen
            ));
        }
        a.progress(self.total_blocks, self.total_blocks);
        Ok(())
    }

    fn attach<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        e: &mut Entry,
        id: u32,
        kind: u8,
        data: &[u8],
    ) -> io::Result<()> {
        match fork(s, self.block, &self.extra, id, kind, data) {
            Ok(m) => e.set_data(m),
            Err(err) => {
                e.annotate(err.to_string());
                s.skip(&e.path, err)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nfc_normalization_composes_latin_and_hangul() {
        let (latin, changed) = normalize_nfc("Cafe\u{0301}_u\u{0308}ber");
        assert!(changed);
        assert_eq!(latin, "Café_über");
        // Hangul NFD: ᄒ + ᅡ + ᆫ = 한
        let (hangul, changed2) = normalize_nfc("\u{1112}\u{1161}\u{11AB}");
        assert!(changed2);
        assert_eq!(hangul, "한");
        let (plain, changed3) = normalize_nfc("盘序_Strata.txt");
        assert!(!changed3);
        assert_eq!(plain, "盘序_Strata.txt");
    }
}
