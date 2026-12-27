//! Read-only ReFS v3 (3.4 / 3.7 / 3.14) support. Geometry and placement are taken from
//! checksummed metadata, never guessed from a signature search. Supports checkpoint fallback,
//! sparse runs, multi-level external attribute/data-run trees, historical-checkpoint deleted
//! file recovery, and conservative Allocator-based used-block detection. No write or journal replay.
use super::*;

const ROOT: u64 = 0x600;
const INFO: u64 = 0x500;
const TABLE: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut n = 0;
    while n < 256 {
        let mut x = n as u64;
        let mut i = 0;
        while i < 8 {
            x = (x >> 1) ^ if x & 1 != 0 { 0x9a6c9329ac4bc9b5 } else { 0 };
            i += 1;
        }
        t[n] = x;
        n += 1;
    }
    t
};

fn crc64_nvme(b: &[u8]) -> u64 {
    let mut state = !0u64;
    for &byte in b {
        state = TABLE[((state as u8) ^ byte) as usize] ^ (state >> 8);
    }
    !state
}

#[derive(Clone, Copy, Debug)]
struct Reference {
    blocks: [u64; 4],
    sum: u64,
    wide: bool,
}
impl Reference {
    fn parse(b: &[u8], pieces: usize) -> io::Result<Self> {
        require(
            b.len() >= 48 && (1..=4).contains(&pieces),
            "ReFS 页引用过短",
        )?;
        let blocks = std::array::from_fn(|i| le64(b, i * 8));
        require(
            blocks[..pieces].iter().all(|x| *x != 0) && blocks[pieces..].iter().all(|x| *x == 0),
            "ReFS 页簇引用数量不符",
        )?;
        let wide = match (b[34], b[35], le16(b, 36)) {
            (1, 8, 4) => false,
            (2, 8, 8) => true,
            _ => return Err(unsupported("ReFS 未识别的元数据校验类型")),
        };
        Ok(Self {
            blocks,
            sum: if wide {
                le64(b, 40)
            } else {
                le32(b, 40) as u64
            },
            wide,
        })
    }
    fn check(self, b: &[u8]) -> io::Result<()> {
        let actual = if self.wide {
            crc64_nvme(b)
        } else {
            (!crc(!0, b)) as u64
        };
        require(actual == self.sum, "ReFS 元数据页校验失败")
    }
}

pub(super) struct Refs {
    minor: u8,
    cluster: u64,
    clusters: u64,
    span: u64,
    stamp: u32,
    fell_back: bool,
    bands: HashMap<u64, u64>,
    objects: HashMap<u64, Reference>,
    cp_tables: Vec<Reference>,
    super_lcns: Vec<u64>,
    chkp_lcns: Vec<u64>,
    older_checkpoints: Vec<(u64, Vec<u8>)>,
}
struct Row<'a> {
    at: usize,
    key: &'a [u8],
    value: &'a [u8],
    flags: u16,
}
struct Index<'a> {
    level: u8,
    compact: bool,
    rows: Vec<(usize, &'a [u8])>,
}
impl<'a> Index<'a> {
    fn parse_inner(b: &'a [u8], start: usize, allow_compact_standard_rows: bool) -> io::Result<Self> {
        require(start + 8 <= b.len(), "ReFS 树头被截断")?;
        let h = start + le16(b, start) as usize;
        require(h >= start + 8 && h + 32 <= b.len(), "ReFS 节点头位置越界")?;
        let data = &b[h..];
        let begin = le32(data, 0) as usize;
        let end = le32(data, 4) as usize;
        let list = le32(data, 16) as usize;
        let count = le32(data, 20) as usize;
        let level = data[12];
        let compact = data[13] & 4 != 0;
        require(
            level <= 16
                && begin >= 32
                && begin <= end
                && end <= data.len()
                && list <= data.len()
                && count <= (data.len() - list) / 4
                && (count == 0 || list >= end),
            "ReFS 节点数据区或记录索引越界",
        )?;
        let mut rows = Vec::with_capacity(count);
        let mut spans = Vec::with_capacity(count);
        for i in 0..count {
            let j = le16(data, list + 4 * i) as usize;
            require(j >= begin && j + 16 <= end, "ReFS 记录起点越界")?;
            let n = if compact && level == 0 && !allow_compact_standard_rows {
                le16(data, j + 10) as usize
            } else {
                le32(data, j) as usize
            };
            require(n >= 16 && n <= end - j, "ReFS 记录长度异常")?;
            spans.push((j, j + n));
            rows.push((h + j, &data[j..j + n]));
        }
        spans.sort_unstable();
        require(
            spans.windows(2).all(|p| p[0].1 <= p[1].0),
            "ReFS 节点记录重叠",
        )?;
        Ok(Self {
            level,
            compact,
            rows,
        })
    }

    fn parse(b: &'a [u8], start: usize) -> io::Result<Self> {
        Self::parse_inner(b, start, false)
    }

    fn parse_allocator(b: &'a [u8], start: usize) -> io::Result<Self> {
        Self::parse_inner(b, start, true)
    }
}
impl<'a> Row<'a> {
    fn parse(at: usize, r: &'a [u8]) -> io::Result<Self> {
        let key = le16(r, 4) as usize;
        let n = le16(r, 6) as usize;
        let value = le16(r, 10) as usize;
        let len = le16(r, 12) as usize;
        require(
            key + n <= r.len() && value + len <= r.len(),
            "ReFS 记录键或数值越界",
        )?;
        Ok(Self {
            at,
            key: &r[key..key + n],
            value: &r[value..value + len],
            flags: le16(r, 8),
        })
    }
}
fn self_block<R: Read + Seek>(
    s: &mut Source<'_, R>,
    cluster: u64,
    lcn: u64,
    magic: &[u8; 4],
    ptr: usize,
) -> io::Result<Vec<u8>> {
    let mut b = s.read(mul(cluster, lcn)?, cluster as usize)?;
    require(
        &b[..4] == magic && le64(&b, 32) == lcn,
        "ReFS 元数据标识或簇号不符",
    )?;
    let off = le32(&b, ptr) as usize;
    let len = le32(&b, ptr + 4) as usize;
    require(
        off >= 128 && (48..=104).contains(&len) && off + len <= b.len(),
        "ReFS 自校验引用越界",
    )?;
    let rf = Reference::parse(&b[off..off + len], 1)?;
    require(rf.blocks[0] == lcn, "ReFS 自校验簇号不符")?;
    b[off..off + len].fill(0);
    rf.check(&b)?;
    Ok(b)
}
fn time(t: u64) -> String {
    if t == 0 {
        String::new()
    } else {
        utc((t / 10_000_000) as i64 - 11_644_473_600)
    }
}

fn load_checkpoint<R: Read + Seek>(
    s: &mut Source<'_, R>,
    cp: &[u8],
    minor: u8,
    cluster: u64,
    span: u64,
    clusters: u64,
    stamp: u32,
) -> io::Result<(Refs, usize)> {
    let count = le32(cp, 144) as usize;
    let offsets = if minor == 14 {
        le32(cp, 148) as usize
    } else {
        148
    };
    require(
        (9..=64).contains(&count) && offsets >= 148 && offsets + count * 4 <= cp.len(),
        "ReFS 检查点表引用越界",
    )?;
    let pieces = (16384 / cluster).max(1) as usize;
    let mut cp_tables = Vec::with_capacity(count);
    for i in 0..count {
        let ptr = le32(cp, offsets + i * 4) as usize;
        require(
            ptr >= offsets + count * 4 && ptr + 48 <= cp.len(),
            "ReFS 索引引用越界",
        )?;
        cp_tables.push(Reference::parse(&cp[ptr..], pieces)?);
    }
    let mut fs = Refs {
        minor,
        cluster,
        clusters,
        span,
        stamp,
        fell_back: false,
        bands: HashMap::new(),
        objects: HashMap::new(),
        cp_tables: cp_tables.clone(),
        super_lcns: Vec::new(),
        chkp_lcns: Vec::new(),
        older_checkpoints: Vec::new(),
    };
    let mut bands = HashMap::new();
    let mut selected = 0;
    for index in [7, 8] {
        bands.clear();
        let root = cp_tables[index];
        let outcome = fs.walk(
            s,
            root,
            true,
            if index == 7 { 11 } else { 12 },
            |s, r, _| {
                require(
                    r.value.len() >= 160 && r.key.len() >= 8,
                    "ReFS 容器描述符过短",
                )?;
                let id = le64(r.value, 0);
                let base = le64(r.value, r.value.len() - 16);
                let n = le64(r.value, r.value.len() - 8);
                require(
                    le64(r.key, 0) == id
                        && n == fs.span
                        && add(base, n)? <= clusters
                        && bands.len() < s.opt.max_catalog_bytes / 64
                        && bands.insert(id, base).is_none(),
                    "ReFS 容器编号、位置或容量无效",
                )
            },
        );
        match outcome {
            Ok(()) if !bands.is_empty() => {
                selected = index;
                break;
            }
            Err(e) if s.stopped || e.kind() == io::ErrorKind::Interrupted => return Err(e),
            _ => {}
        }
    }
    require(selected != 0, "ReFS 主备容器表均不完整")?;
    fs.bands = bands;
    let mut objects = HashMap::new();
    fs.walk(s, cp_tables[0], false, 2, |s, r, _| {
        require(
            r.key.len() >= 16 && r.value.len() >= 80,
            "ReFS 对象索引记录被截断",
        )?;
        if le64(r.key, 0) != 0 {
            return Ok(());
        }
        let id = le64(r.key, 8);
        let reference = Reference::parse(&r.value[32..], pieces)?;
        require(
            objects.len() < s.opt.max_catalog_bytes / 160
                && objects.insert(id, reference).is_none(),
            "ReFS 对象表重复或超过内存上限",
        )
    })?;
    fs.objects = objects;
    require(fs.objects.contains_key(&ROOT), "ReFS 根目录对象不存在")?;
    Ok((fs, selected))
}

pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    b: &[u8],
) -> io::Result<(Refs, VolumeInfo)> {
    let sum = b
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 22 | 23))
        .fold(0u16, |v, (_, x)| v.rotate_right(1).wrapping_add(*x as u16));
    require(
        &b[16..20] == b"FSRS" && le16(b, 20) == 512 && le16(b, 22) == sum,
        "ReFS 卷头校验失败",
    )?;
    if b[40] != 3 || !matches!(b[41], 4 | 7 | 14) {
        return Err(unsupported(format!(
            "未验证的 ReFS 版本 {}.{}",
            b[40], b[41]
        )));
    }
    let sector = le32(b, 32) as u64;
    let cluster = sector * le32(b, 36) as u64;
    let bytes = mul(le64(b, 24), sector)?;
    let band = le64(b, 64);
    require(
        matches!(sector, 512 | 4096)
            && matches!(cluster, 4096 | 65536)
            && band == 64 << 20
            && bytes >= band
            && bytes.is_multiple_of(cluster),
        "ReFS 扇区、簇或容器大小不在已验证范围内",
    )?;
    s.part = s.part.within(bytes)?;
    let clusters = bytes / cluster;

    // Inspect all three superblock locations (primary + backups) so older checkpoints
    // referenced by lagging superblocks are also discovered for recovery.
    let mut supers: Vec<(u64, Vec<u8>)> = Vec::new();
    for lcn in [30, clusters - 3, clusters - 2] {
        match self_block(s, cluster, lcn, b"SUPB", 120) {
            Ok(page) => supers.push((lcn, page)),
            Err(e) if s.stopped || e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(_) => {}
        }
    }
    require(!supers.is_empty(), "ReFS 主备超级块均未通过校验")?;
    let (super_at, sup) = &supers[0];
    let super_at = *super_at;
    let stamp = le32(sup, 12);
    let super_lcns: Vec<u64> = supers
        .iter()
        .filter(|(_, p)| le32(p, 12) == stamp)
        .map(|(lcn, _)| *lcn)
        .collect();

    let mut cp_candidate_lcns: Vec<u64> = Vec::new();
    for (_, sp) in &supers {
        if le32(sp, 12) != stamp {
            continue;
        }
        let pos = le32(sp, 112) as usize;
        if le32(sp, 116) == 2 && pos >= 128 && pos + 16 <= sp.len() {
            for i in [pos, pos + 8] {
                let lcn = le64(sp, i);
                if lcn > 0 && lcn < clusters && !cp_candidate_lcns.contains(&lcn) {
                    cp_candidate_lcns.push(lcn);
                }
            }
        }
    }
    require(!cp_candidate_lcns.is_empty(), "ReFS 检查点引用无效")?;

    let mut valid: Vec<(u64, u64, Vec<u8>)> = Vec::new(); // (seq, lcn, raw)
    for lcn in cp_candidate_lcns {
        match self_block(s, cluster, lcn, b"CHKP", 88) {
            Ok(cp)
                if le32(&cp, 12) == stamp
                    && le16(&cp, 84) == 3
                    && le16(&cp, 86) == b[41] as u16 =>
            {
                valid.push((le64(&cp, 96), lcn, cp))
            }
            Err(e) if s.stopped || e.kind() == io::ErrorKind::Interrupted => return Err(e),
            _ => {}
        }
    }
    let good = valid.len();
    require(good > 0, "ReFS 检查点均未通过校验")?;
    // Try checkpoints newest-first; if the newest checkpoint's container/object
    // tables are damaged, automatically fall back to the previous validated checkpoint.
    valid.sort_by_key(|(seq, _, _)| std::cmp::Reverse(*seq));
    let span = band / cluster;
    let mut loaded = None;
    let mut fell_back = false;
    let mut chosen_idx = 0usize;
    let mut last_err = None;
    for (idx, (seq, _, cp)) in valid.iter().enumerate() {
        match load_checkpoint(s, cp, b[41], cluster, span, clusters, stamp) {
            Ok((fs, selected)) => {
                fell_back = idx > 0;
                chosen_idx = idx;
                loaded = Some((fs, selected, *seq));
                break;
            }
            Err(e) if s.stopped || e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(e) => last_err = Some(e),
        }
    }
    let (mut fs, selected, chosen_seq) = loaded
        .ok_or_else(|| last_err.unwrap_or_else(|| invalid("ReFS 所有已校验检查点均加载失败")))?;
    fs.fell_back = fell_back;
    fs.super_lcns = super_lcns;
    fs.chkp_lcns = valid.iter().map(|(_, lcn, _)| *lcn).collect();
    fs.older_checkpoints = valid
        .into_iter()
        .enumerate()
        .filter(|(i, (seq, _, _))| *i != chosen_idx && *seq < chosen_seq)
        .map(|(_, (seq, _, cp))| (seq, cp))
        .collect();

    if fell_back {
        s.warn(format!(
            "ReFS 最新检查点元数据受损，已自动回退到备用检查点序号 {chosen_seq}"
        ));
    }
    let mut label = String::new();
    if let Some(&id) = fs.objects.get(&INFO) {
        let res = fs.walk(s, id, false, INFO, |_, r, _| {
            if r.key.len() >= 8 && le64(r.key, 0) == 0x510 && r.value.len() <= 512 {
                label = component(&utf16(r.value)).unwrap_or_default();
            }
            Ok(())
        });
        if let Err(e) = res {
            if s.stopped || e.kind() == io::ErrorKind::Interrupted {
                return Err(e);
            }
            s.warn(format!("ReFS 卷信息对象读取异常，已继续浏览目录 · {e}"));
        }
    }
    let mut details = vec![
        ("版本".into(), format!("3.{}", b[41])),
        ("扇区字节".into(), sector.to_string()),
        ("序列号".into(), format!("{:016X}", le64(b, 56))),
        ("使用超级块簇号".into(), super_at.to_string()),
        ("通过校验的检查点数".into(), good.to_string()),
        ("选中检查点序号".into(), chosen_seq.to_string()),
        ("容器分配表编号".into(), selected.to_string()),
        ("容器数量".into(), fs.bands.len().to_string()),
        ("对象数量".into(), fs.objects.len().to_string()),
        (
            "读写边界".into(),
            "只读（ReFS 3.4/3.7/3.14 校验元数据、多级区段树、稀疏区段、检查点回退、历史检查点删除恢复与 Allocator 已用块识别）".into(),
        ),
    ];
    if fell_back {
        details.push(("检查点恢复".into(), "已回退至上一有效检查点".into()));
    }
    let info = VolumeInfo {
        fs: "ReFS".into(),
        label,
        block_size: cluster as u32,
        bytes,
        details,
    };
    Ok((fs, info))
}

fn mark_bit(bits: &mut [u8], lcn: u64) {
    let idx = (lcn / 8) as usize;
    if idx < bits.len() {
        bits[idx] |= 1u8 << (lcn % 8);
    }
}

fn test_bit(bits: &[u8], lcn: u64) -> bool {
    let idx = (lcn / 8) as usize;
    bits.get(idx)
        .is_none_or(|&byte| byte & (1u8 << (lcn % 8)) != 0)
}

fn mark_range(bits: &mut [u8], start: u64, count: u64, limit: u64) {
    let end = start.saturating_add(count).min(limit);
    let mut c = start;
    while c < end {
        if c.is_multiple_of(8) && end - c >= 8 {
            bits[(c / 8) as usize] = 0xFF;
            c += 8;
        } else {
            mark_bit(bits, c);
            c += 1;
        }
    }
}

impl Refs {
    fn physical(&self, v: u64) -> io::Result<u64> {
        let band = v / (self.span * 2);
        let base = self
            .bands
            .get(&band)
            .ok_or_else(|| invalid("ReFS 虚拟区段缺少容器映射"))?;
        add(*base, v % self.span)
    }

    fn read_meta_page<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        rf: Reference,
        direct: bool,
        owner: Option<u64>,
    ) -> io::Result<(Vec<u8>, [u64; 4])> {
        let pieces = (16384 / self.cluster).max(1) as usize;
        let mut offsets = [0u64; 4];
        let mut page = Vec::with_capacity(pieces * self.cluster as usize);
        for (i, off) in offsets.iter_mut().enumerate().take(pieces) {
            let n = if direct {
                rf.blocks[i]
            } else {
                self.physical(rf.blocks[i])?
            };
            *off = mul(n, self.cluster)?;
            page.extend_from_slice(&s.read(*off, self.cluster as usize)?);
        }
        rf.check(&page)?;
        require(
            &page[..4] == b"MSB+"
                && le32(&page, 12) == self.stamp
                && owner.is_none_or(|o| le64(&page, 72) == o)
                && rf
                    .blocks
                    .iter()
                    .enumerate()
                    .all(|(i, n)| le64(&page, 32 + 8 * i) == *n),
            "ReFS 元数据页与卷、所属对象或页引用不符",
        )?;
        Ok((page, offsets))
    }

    fn walk<R: Read + Seek, F: FnMut(&mut Source<'_, R>, Row<'_>, u64) -> io::Result<()>>(
        &self,
        s: &mut Source<'_, R>,
        root: Reference,
        direct: bool,
        owner: u64,
        mut record: F,
    ) -> io::Result<()> {
        let pieces = (16384 / self.cluster).max(1) as usize;
        let mut pending = vec![(root, None)];
        let mut seen = HashSet::new();
        let mut count = 0u64;
        while let Some((rf, expected_level)) = pending.pop() {
            check(s.stop)?;
            require(
                seen.len() < s.opt.max_fragments.min(1 << 20) && seen.insert(rf.blocks[0]),
                "ReFS 元数据页重复或数量超过上限",
            )?;
            let (page, offsets) = self.read_meta_page(s, rf, direct, Some(owner))?;
            let ix = Index::parse(&page, 80)?;
            require(
                expected_level.is_none_or(|l| l == ix.level) && !ix.compact,
                "ReFS 树层级或页类型异常",
            )?;
            if ix.level > 0 {
                require(
                    !ix.rows.is_empty()
                        && pending.len() + ix.rows.len() <= s.opt.max_fragments.min(1 << 20),
                    "ReFS 树子节点过多或缺失",
                )?;
                for (at, r) in ix.rows.into_iter().rev() {
                    let child = Row::parse(at, r)?;
                    pending.push((Reference::parse(child.value, pieces)?, Some(ix.level - 1)));
                }
            } else {
                for (at, r) in ix.rows {
                    count += 1;
                    require(count <= s.opt.max_records, "ReFS 节点记录达到扫描上限")?;
                    let row = Row::parse(at, r)?;
                    let loc =
                        offsets[row.at / self.cluster as usize] + row.at as u64 % self.cluster;
                    let abs = s.part.abs(loc, 1)?;
                    record(s, row, abs)?;
                }
            }
        }
        Ok(())
    }

    /// Walk a ReFS Allocator B+ tree (Small/Medium/Large/Physical), recording every visited
    /// metadata page cluster into `meta_pages` and yielding every leaf `(key, value)` row.
    fn walk_allocator<
        R: Read + Seek,
        F: FnMut(&mut Source<'_, R>, &[u8], &[u8]) -> io::Result<()>,
    >(
        &self,
        s: &mut Source<'_, R>,
        root: Reference,
        direct: bool,
        meta_pages: &mut Vec<u64>,
        mut record: F,
    ) -> io::Result<()> {
        let pieces = (16384 / self.cluster).max(1) as usize;
        let mut pending = vec![(root, None::<u8>)];
        let mut seen = HashSet::new();
        while let Some((rf, expected_level)) = pending.pop() {
            check(s.stop)?;
            require(
                seen.len() < 131_072 && seen.insert(rf.blocks[0]),
                "ReFS 分配器元数据页重复或超限",
            )?;
            let (page, offsets) = self.read_meta_page(s, rf, direct, None)?;
            for off in offsets.iter().take(pieces) {
                meta_pages.push(*off / self.cluster);
            }
            let ix = Index::parse_allocator(&page, 80)?;
            require(
                expected_level.is_none_or(|l| l == ix.level),
                "ReFS 分配器树层级异常",
            )?;
            if ix.level > 0 {
                require(
                    !ix.rows.is_empty() && pending.len() + ix.rows.len() <= 131_072,
                    "ReFS 分配器子节点异常",
                )?;
                for (at, r) in ix.rows.into_iter().rev() {
                    let child = Row::parse(at, r)?;
                    pending.push((Reference::parse(child.value, pieces)?, Some(ix.level - 1)));
                }
            } else {
                for (at, r) in ix.rows {
                    let row = Row::parse(at, r)?;
                    record(s, row.key, row.value)?;
                }
            }
        }
        Ok(())
    }

    /// Build a conservative full-volume physical cluster occupancy bitmap from the
    /// verified ReFS v3 Allocator tables (Small/Medium/Large/Physical) plus all reachable
    /// checkpoint metadata pages and superblock/checkpoint reserved areas.
    fn build_allocator_bitmap<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        protected_clusters: &mut Vec<u64>,
    ) -> io::Result<Vec<u8>> {
        require(
            self.cp_tables.len() >= 13 && !self.fell_back,
            "ReFS 检查点表数量不足或处于回退模式",
        )?;
        let bm_bytes = self.clusters.div_ceil(8);
        require(
            bm_bytes <= 64 << 20,
            "ReFS 卷簇位图超过 64 MiB 内存安全上限",
        )?;
        let mut bits = vec![0u8; bm_bytes as usize];

        // 1. Protect volume header/reserved prefix, trailing backup superblocks, and checkpoints.
        let head_end = 32u64.min(self.clusters);
        mark_range(&mut bits, 0, head_end, self.clusters);
        for c in 0..head_end {
            protected_clusters.push(c);
        }
        let tail_start = self.clusters.saturating_sub(4);
        mark_range(&mut bits, tail_start, self.clusters - tail_start, self.clusters);
        for c in tail_start..self.clusters {
            protected_clusters.push(c);
        }
        let pieces = (16384 / self.cluster).max(1);
        for &lcn in &self.super_lcns {
            mark_range(&mut bits, lcn, pieces, self.clusters);
            for k in 0..pieces {
                if lcn + k < self.clusters {
                    protected_clusters.push(lcn + k);
                }
            }
        }
        for &lcn in &self.chkp_lcns {
            mark_range(&mut bits, lcn, pieces, self.clusters);
            for k in 0..pieces {
                if lcn + k < self.clusters {
                    protected_clusters.push(lcn + k);
                }
            }
        }

        // 2. Walk the four core Allocator trees (Small=1, Medium=2, Large=6, Physical=12)
        //    and union every allocated bit / non-empty span. Verify Small Allocator covers the volume.
        let mut small_covered = 0u64;
        for (tbl_idx, direct) in [(1usize, false), (2, false), (6, false), (12, true)] {
            check(s.stop)?;
            let root = self.cp_tables[tbl_idx];
            if root.blocks[0] == 0 {
                continue;
            }
            let mut meta = Vec::new();
            self.walk_allocator(s, root, direct, &mut meta, |_, key, val| {
                require(key.len() >= 16 && val.len() >= 24, "ReFS 分配器记录过短")?;
                let start = le64(key, 0);
                let len = le64(key, 8);
                require(
                    len > 0 && add(start, len)? <= self.clusters,
                    "ReFS 分配器簇范围越界",
                )?;
                if tbl_idx == 1 {
                    small_covered = small_covered.saturating_add(len);
                }
                if val.len() > 24 {
                    let bm = &val[24..];
                    let covered = len.min(bm.len() as u64 * 8);
                    for bit in 0..covered {
                        if bm[(bit / 8) as usize] & (1u8 << (bit % 8)) != 0 {
                            mark_bit(&mut bits, start + bit);
                        }
                    }
                    // If the embedded bitmap were ever shorter than `len`, conservatively mark the tail used.
                    if covered < len {
                        mark_range(&mut bits, start + covered, len - covered, self.clusters);
                    }
                } else {
                    let flags_word = le64(val, 16);
                    let lo = flags_word & 0xFFFF;
                    let hi = (flags_word >> 48) & 0xFFFF;
                    // 0xFFFF in lo or hi marks a free or delegated span; any other descriptor is conservatively kept.
                    if lo != 0xFFFF && hi != 0xFFFF {
                        mark_range(&mut bits, start, len, self.clusters);
                    }
                }
                Ok(())
            })?;
            for c in meta {
                mark_bit(&mut bits, c);
                protected_clusters.push(c);
            }
        }
        if self.minor >= 7 {
            require(
                small_covered >= self.clusters,
                "ReFS Small Allocator 未完整覆盖卷集群范围",
            )?;
        } else {
            require(small_covered > 0, "ReFS 3.4 Small Allocator 为空")?;
        }

        // 3. Protect all reachable pages of every checkpoint system table (Object/Container/Schema/...).
        for (tbl_idx, &root) in self.cp_tables.iter().enumerate() {
            if root.blocks[0] == 0 || matches!(tbl_idx, 1 | 2 | 6 | 12) {
                continue;
            }
            let direct = matches!(tbl_idx, 7 | 8);
            let mut meta = Vec::new();
            if self
                .walk_allocator(s, root, direct, &mut meta, |_, _, _| Ok(()))
                .is_ok()
            {
                for c in meta {
                    mark_bit(&mut bits, c);
                    protected_clusters.push(c);
                }
            } else {
                // Protect at least the root page clusters directly.
                for &blk in root.blocks.iter().take(pieces as usize) {
                    if let Ok(phys) = if direct { Ok(blk) } else { self.physical(blk) } {
                        if phys < self.clusters {
                            mark_bit(&mut bits, phys);
                            protected_clusters.push(phys);
                        }
                    }
                }
            }
        }

        // 4. Protect every reachable metadata page of all registered volume objects and all live file runs.
        let mut obj_ids: Vec<u64> = self.objects.keys().copied().collect();
        obj_ids.sort_unstable();
        for obj_id in obj_ids {
            check(s.stop)?;
            let rf = self.objects[&obj_id];
            let mut meta = Vec::new();
            if self
                .walk_allocator(s, rf, false, &mut meta, |s, key, val| {
                    // For directory objects, also protect all non-resident file data runs.
                    if key.len() >= 4
                        && le16(key, 0) == 0x30
                        && le16(key, 2) == 1
                        && val.len() >= 104
                        && le16(val, 4) == 40
                    {
                        let attr = le32(val, 72);
                        let size = le64(val, 88);
                        if attr & (0x400 | 0x800 | 0x4000 | 0x8000) == 0 && size > 0 {
                            if let Ok((map, _)) = self.file(s, val, size) {
                                for (abs_off, len) in map.ranges() {
                                    if abs_off >= s.part.start {
                                        let rel = abs_off - s.part.start;
                                        let c0 = rel / self.cluster;
                                        let cn = (rel + len).div_ceil(self.cluster).saturating_sub(c0);
                                        mark_range(&mut bits, c0, cn, self.clusters);
                                    }
                                }
                            }
                        }
                    }
                    Ok(())
                })
                .is_ok()
            {
                for c in meta {
                    mark_bit(&mut bits, c);
                    protected_clusters.push(c);
                }
            }
        }
        Ok(bits)
    }

    pub(super) fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        let mut protected = Vec::new();
        let bits = match self.build_allocator_bitmap(s, &mut protected) {
            Ok(b) => b,
            Err(e) => {
                if e.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(e);
                }
                a.warn(format!(
                    "ReFS Allocator 表解析不完整，保守完整保留卷 · {e}"
                ));
                return Ok(());
            }
        };
        protected.sort_unstable();
        protected.dedup();
        // Coalesce contiguous protected clusters into minimal protect() ranges.
        let mut i = 0;
        while i < protected.len() {
            let start = protected[i];
            let mut end = start + 1;
            while i + 1 < protected.len() && protected[i + 1] == end {
                end += 1;
                i += 1;
            }
            let off = mul(start, self.cluster)?;
            let len = mul(end - start, self.cluster)?;
            a.protect(s.part.abs(off, len)?, len)?;
            i += 1;
        }
        a.progress(1, 2);
        a.bits(&bits, self.clusters, 0, self.cluster)?;
        a.progress(2, 2);
        Ok(())
    }

    fn collect_compact_runs<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        runs: Index<'_>,
        map: &mut Map,
        sparse: &mut bool,
    ) -> io::Result<()> {
        let pieces = (16384 / self.cluster).max(1) as usize;
        let part = s.part;
        let stop = s.stop;
        let emit_run = |run: &[u8], map: &mut Map, sparse: &mut bool| -> io::Result<()> {
            require(
                run.len() == 24 && le16(run, 8) == 0x50,
                "ReFS 数据区段格式未支持",
            )?;
            let mut virtual_cluster = le64(run, 0);
            let logical = le64(run, 12);
            let mut count = le32(run, 20) as u64;
            let logical_bytes = mul(logical, self.cluster)?;
            require(
                count > 0 && logical_bytes >= map.mapped,
                "ReFS 文件数据区段重叠或乱序",
            )?;
            if logical_bytes > map.mapped {
                *sparse = true;
                map.pad_to(logical_bytes)?;
            }
            while count > 0 {
                check(stop)?;
                let length = count.min(self.span - virtual_cluster % self.span);
                let physical = self.physical(virtual_cluster)?;
                map.disk(
                    part,
                    mul(physical, self.cluster)?,
                    mul(length, self.cluster)?,
                )?;
                count -= length;
                virtual_cluster = add(virtual_cluster, length)?;
            }
            Ok(())
        };

        if runs.level == 0 {
            require(runs.compact, "ReFS 数据区段叶节点格式未支持")?;
            for (_, run) in runs.rows {
                check(s.stop)?;
                emit_run(run, map, sparse)?;
            }
            return Ok(());
        }

        // Multi-level external B+ tree for highly fragmented or large ReFS files.
        let mut pending: Vec<(Reference, u8)> = Vec::new();
        for (at, raw) in runs.rows.into_iter().rev() {
            let child = Row::parse(at, raw)?;
            pending.push((Reference::parse(child.value, pieces)?, runs.level - 1));
        }
        let mut seen = HashSet::new();
        while let Some((rf, expected_level)) = pending.pop() {
            check(s.stop)?;
            require(
                seen.len() < s.opt.max_fragments.min(1 << 20) && seen.insert(rf.blocks[0]),
                "ReFS 外部区段树页重复或数量超过上限",
            )?;
            let (page, _) = self.read_meta_page(s, rf, false, None)?;
            let ix = Index::parse(&page, 80)?;
            require(ix.level == expected_level, "ReFS 外部区段树层级异常")?;
            if ix.level > 0 {
                require(
                    !ix.rows.is_empty()
                        && pending.len() + ix.rows.len() <= s.opt.max_fragments.min(1 << 20),
                    "ReFS 外部区段树子节点过多或缺失",
                )?;
                for (at, raw) in ix.rows.into_iter().rev() {
                    let child = Row::parse(at, raw)?;
                    pending.push((Reference::parse(child.value, pieces)?, ix.level - 1));
                }
            } else {
                require(ix.compact, "ReFS 外部区段叶页格式未支持")?;
                for (_, run) in ix.rows {
                    check(s.stop)?;
                    emit_run(run, map, sparse)?;
                }
            }
        }
        Ok(())
    }

    fn is_main_data_attr(r: &Row<'_>) -> Option<u32> {
        if r.key.len() < 12 {
            return None;
        }
        let typ = le32(r.key, 8);
        let ok = match typ {
            0x80 => r.key[12..].iter().all(|&x| x == 0),
            0x8000_0001 => r.key.len() >= 16 && le16(r.key, 12) == 0x80,
            0x8000_0002 => {
                r.key.len() >= 20
                    && le16(r.key, 12) == 0x80
                    && le32(r.key, 16) == 4096
                    && r.flags & 1 != 0
            }
            _ => false,
        };
        ok.then_some(typ)
    }

    fn file<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        value: &[u8],
        size: u64,
    ) -> io::Result<(Arc<Map>, bool)> {
        let attributes = Index::parse(value, 0)?;
        let pieces = (16384 / self.cluster).max(1) as usize;
        let mut owned_attr: Option<(u32, Vec<u8>)> = None;

        if attributes.level == 0 {
            require(!attributes.compact, "ReFS 文件属性叶节点格式异常")?;
            for (at, raw) in attributes.rows {
                let r = Row::parse(at, raw)?;
                if let Some(typ) = Self::is_main_data_attr(&r) {
                    require(
                        owned_attr.replace((typ, r.value.to_vec())).is_none(),
                        "ReFS 主数据属性不唯一",
                    )?;
                }
            }
        } else {
            // Traverse external attribute B+ tree to locate the main $DATA attribute.
            let mut pending = Vec::new();
            for (at, raw) in attributes.rows.into_iter().rev() {
                let child = Row::parse(at, raw)?;
                pending.push((Reference::parse(child.value, pieces)?, attributes.level - 1));
            }
            let mut seen = HashSet::new();
            while let Some((rf, expected_level)) = pending.pop() {
                check(s.stop)?;
                require(
                    seen.len() < 16384 && seen.insert(rf.blocks[0]),
                    "ReFS 外部属性树页重复或超限",
                )?;
                let (page, _) = self.read_meta_page(s, rf, false, None)?;
                let ix = Index::parse(&page, 80)?;
                require(
                    ix.level == expected_level && !ix.compact,
                    "ReFS 外部属性树层级或格式异常",
                )?;
                if ix.level > 0 {
                    for (at, raw) in ix.rows.into_iter().rev() {
                        let child = Row::parse(at, raw)?;
                        pending.push((Reference::parse(child.value, pieces)?, ix.level - 1));
                    }
                } else {
                    for (at, raw) in ix.rows {
                        let r = Row::parse(at, raw)?;
                        if let Some(typ) = Self::is_main_data_attr(&r) {
                            require(
                                owned_attr.replace((typ, r.value.to_vec())).is_none(),
                                "ReFS 主数据属性不唯一",
                            )?;
                        }
                    }
                }
            }
        }

        let (typ, v) = owned_attr.ok_or_else(|| invalid("ReFS 缺少支持的主数据属性"))?;
        let mut map = Map::new(s.opt.max_fragments);
        if typ == 0x8000_0001 {
            require(
                v.len() >= 60
                    && le32(&v, 0) == 0
                    && le32(&v, 12) == 48
                    && le32(&v, 8) == 12
                    && le64(&v, 32) == size
                    && le64(&v, 40) == size
                    && size <= (v.len() - 60) as u64,
                "ReFS 内联数据长度或格式异常",
            )?;
            map.inline(v[60..60 + size as usize].to_vec())?;
            return Ok((map.finish(size)?, false));
        }
        let length_fields = if typ == 0x80 { 52 } else { 48 };
        require(
            v.len() >= 136 && le16(&v, 4) == 40 && le64(&v, length_fields + 8) == size,
            "ReFS 文件大小与数据属性不符",
        )?;
        let allocated = le64(&v, length_fields);
        let valid = le64(&v, length_fields + 16);
        let runs = Index::parse(&v, 0)?;
        let mut sparse = false;
        self.collect_compact_runs(s, runs, &mut map, &mut sparse)?;
        if sparse || map.mapped < valid {
            if map.mapped < size {
                sparse = true;
                map.pad_to(size)?;
            }
            require(valid <= size, "ReFS 稀疏文件有效长度不符")?;
        } else {
            require(
                map.mapped == allocated && size <= allocated && valid <= size,
                "ReFS 分配量或有效长度不符",
            )?;
        }
        Ok((map.finish_with(size, valid, 0)?, sparse))
    }

    fn score_deleted_map(&self, part: Part, map: &Map, live_bitmap: Option<&[u8]>, live_clusters: &HashSet<u64>) -> RecoveryHealth {
        let mut has_disk = false;
        let mut total_clusters = 0u64;
        let mut conflicted = 0u64;
        let mut first_conflicted = false;
        let mut saw_first = false;
        for (abs_off, len) in map.ranges() {
            has_disk = true;
            if abs_off < part.start {
                continue;
            }
            let rel = abs_off - part.start;
            let c0 = rel / self.cluster;
            let c1 = (rel + len).div_ceil(self.cluster);
            for c in c0..c1 {
                let busy = match live_bitmap {
                    Some(bm) => test_bit(bm, c),
                    None => live_clusters.contains(&c),
                };
                if !saw_first {
                    first_conflicted = busy;
                    saw_first = true;
                }
                if busy {
                    conflicted += 1;
                }
                total_clusters += 1;
                if total_clusters >= 65536 {
                    break;
                }
            }
            if total_clusters >= 65536 {
                break;
            }
        }
        if !has_disk {
            return RecoveryHealth::resident("ReFS 历史检查点内联或全稀疏数据");
        }
        RecoveryHealth::from_conflicts(total_clusters, conflicted, first_conflicted, false, "簇")
    }

    fn scan_historical_deleted<R: Read + Seek>(
        &self,
        s: &mut Source<'_, R>,
        live_paths: &HashSet<String>,
        live_clusters: &HashSet<u64>,
    ) -> io::Result<()> {
        if self.older_checkpoints.is_empty() {
            return Ok(());
        }
        let mut dummy_prot = Vec::new();
        let live_bitmap = self.build_allocator_bitmap(s, &mut dummy_prot).ok();
        let mut recovered_paths = HashSet::new();
        let mut found_any = 0usize;

        for (old_seq, cp_raw) in &self.older_checkpoints {
            check(s.stop)?;
            let Ok((old_fs, _)) = load_checkpoint(
                s,
                cp_raw,
                self.minor,
                self.cluster,
                self.span,
                self.clusters,
                self.stamp,
            ) else {
                continue;
            };
            let mut queue = VecDeque::from([(ROOT, String::new(), 0usize)]);
            let mut seen = HashSet::from([ROOT]);
            while let Some((id, base, depth)) = queue.pop_front() {
                check(s.stop)?;
                let Some(&rf) = old_fs.objects.get(&id) else {
                    continue;
                };
                let _ = old_fs.walk(s, rf, false, id, |s, row, abs| {
                    if row.key.len() < 4 || le16(row.key, 0) != 0x30 {
                        return Ok(());
                    }
                    if depth + 1 > s.opt.max_depth.min(512) {
                        return Ok(());
                    }
                    let kind = le16(row.key, 2);
                    if !matches!(kind, 1 | 2)
                        || row.key.len() > 514
                        || !row.key.len().is_multiple_of(2)
                    {
                        return Ok(());
                    }
                    let Some(name) = component(&utf16(&row.key[4..])) else {
                        return Ok(());
                    };
                    let path = format!("{base}/{name}");
                    let v = row.value;
                    let directory = kind == 2;
                    if directory {
                        if v.len() >= 72 && le64(v, 0) == 0 {
                            let child = le64(v, 8);
                            if seen.insert(child) {
                                queue.push_back((child, path.clone(), depth + 1));
                            }
                        }
                    }
                    if live_paths.contains(&path) || !recovered_paths.insert(path.clone()) {
                        return Ok(());
                    }
                    let mut e = if directory {
                        let mut e = Entry::new(path, true, true, 0, Some(abs));
                        if v.len() >= 72 {
                            e.attributes = dos_attributes(le32(v, 64) | 0x10);
                        }
                        e.annotate(format!("ReFS 历史检查点序号 {old_seq} 已删除目录"));
                        e.set_recovery(RecoveryHealth::metadata_only(
                            "已删除目录（源自历史检查点）",
                        ));
                        e
                    } else {
                        if v.len() < 104 || le16(v, 4) != 40 {
                            return Ok(());
                        }
                        let size = le64(v, 88);
                        let attr = le32(v, 72);
                        let mut e = Entry::new(path, false, true, size, Some(abs));
                        e.attributes = dos_attributes(attr);
                        e.annotate(format!("ReFS 历史检查点序号 {old_seq} 已删除文件"));
                        if attr & (0x400 | 0x800 | 0x4000 | 0x8000) != 0 {
                            e.annotate("ReFS 特殊属性文件，仅显示元数据");
                            e.set_recovery(RecoveryHealth::metadata_only(
                                "特殊属性文件暂仅保留元数据",
                            ));
                        } else {
                            match old_fs.file(s, v, size) {
                                Ok((data, sparse)) => {
                                    if sparse || (attr & 0x200 != 0) {
                                        e.annotate("ReFS 稀疏文件");
                                    }
                                    let health = self.score_deleted_map(
                                        s.part,
                                        &data,
                                        live_bitmap.as_deref(),
                                        live_clusters,
                                    );
                                    let attach =
                                        health.conflicted_units == 0 || s.opt.allow_overwritten;
                                    if health.conflicted_units > 0 && !health.reason.is_empty() {
                                        e.annotate(&health.reason);
                                    }
                                    e.set_recovery(health);
                                    if attach {
                                        e.set_data(data);
                                    }
                                }
                                Err(err) => {
                                    let msg = err.to_string();
                                    e.annotate(&msg);
                                    e.set_recovery(RecoveryHealth::metadata_only(msg));
                                }
                            }
                        }
                        e
                    };
                    let p = if directory { 16 } else { 40 };
                    if v.len() >= p + 32 {
                        e.created = time(le64(v, p));
                        e.modified = time(le64(v, p + 8));
                        e.accessed = time(le64(v, p + 24));
                    }
                    s.push(e)?;
                    found_any += 1;
                    Ok(())
                });
            }
        }
        if found_any > 0 {
            s.detail("历史检查点找回已删除项", found_any);
        }
        Ok(())
    }

    pub fn scan<R: Read + Seek>(&self, s: &mut Source<'_, R>) -> io::Result<()> {
        let mut queue = VecDeque::from([(ROOT, None::<usize>, 0usize)]);
        let mut seen = HashSet::from([ROOT]);
        while let Some((id, idx, depth)) = queue.pop_front() {
            check(s.stop)?;
            let base = idx.map_or_else(String::new, |i| s.catalog.entries[i].path.clone());
            let Some(&rf) = self.objects.get(&id) else {
                s.truncate(format!("{base} · ReFS 目录对象缺失"));
                continue;
            };
            let result = self.walk(s, rf, false, id, |s, row, abs| {
                if row.key.len() < 4 || le16(row.key, 0) != 0x30 {
                    return Ok(());
                }
                if !s.depth(depth + 1) {
                    return Ok(());
                }
                let kind = le16(row.key, 2);
                if !matches!(kind, 1 | 2) {
                    s.truncate("ReFS 未识别的目录项类型已跳过");
                    return Ok(());
                }
                require(
                    row.key.len() <= 514 && row.key.len().is_multiple_of(2),
                    "ReFS 文件名长度异常",
                )?;
                let name =
                    component(&utf16(&row.key[4..])).ok_or_else(|| invalid("ReFS 文件名为空"))?;
                let path = format!("{base}/{name}");
                let v = row.value;
                let directory = kind == 2;
                let mut e = if directory {
                    require(
                        v.len() >= 72 && le64(v, 0) == 0,
                        "ReFS 目录对象标识不在支持范围内",
                    )?;
                    let child = le64(v, 8);
                    if seen.insert(child) {
                        queue.push_back((child, Some(s.catalog.entries.len()), depth + 1));
                    } else {
                        s.truncate("ReFS 检测到重复或循环目录引用");
                    }
                    let mut e = Entry::new(path, true, false, 0, Some(abs));
                    e.attributes = dos_attributes(le32(v, 64) | 0x10);
                    e
                } else {
                    require(v.len() >= 104 && le16(v, 4) == 40, "ReFS 文件记录头异常")?;
                    let size = le64(v, 88);
                    let attr = le32(v, 72);
                    let mut e = Entry::new(path, false, false, size, Some(abs));
                    e.attributes = dos_attributes(attr);
                    // ReFS reparse (0x400), compressed (0x800), encrypted (0x4000), integrity/reserved (0x8000)
                    // stay metadata-only; sparse (0x200) is now parsed with safe zero-padding.
                    if attr & (0x400 | 0x800 | 0x4000 | 0x8000) != 0 {
                        e.annotate("ReFS 特殊属性文件（重解析/压缩/加密），仅显示元数据");
                    } else {
                        match self.file(s, v, size) {
                            Ok((data, sparse)) => {
                                if sparse || (attr & 0x200 != 0) {
                                    e.annotate("ReFS 稀疏文件");
                                }
                                e.set_data(data);
                            }
                            Err(err) => {
                                e.annotate(err.to_string());
                                s.skip(&e.path, err)?;
                            }
                        }
                    }
                    e
                };
                let p = if directory { 16 } else { 40 };
                e.created = time(le64(v, p));
                e.modified = time(le64(v, p + 8));
                e.accessed = time(le64(v, p + 24));
                s.push(e)
            });
            if let Err(e) = result {
                if idx.is_none() {
                    return Err(e);
                }
                s.skip(&base, e)?;
            }
        }
        if s.opt.include_deleted {
            let live_paths: HashSet<String> = s
                .catalog
                .entries
                .iter()
                .filter(|e| !e.deleted)
                .map(|e| e.path.clone())
                .collect();
            let mut live_clusters = HashSet::new();
            for entry in &s.catalog.entries {
                if let Some(m) = &entry.data {
                    for (abs_off, len) in m.ranges() {
                        if abs_off >= s.part.start {
                            let rel = abs_off - s.part.start;
                            let c0 = rel / self.cluster;
                            let c1 = (rel + len).div_ceil(self.cluster);
                            for c in c0..c1 {
                                live_clusters.insert(c);
                            }
                        }
                    }
                }
            }
            if let Err(e) = self.scan_historical_deleted(s, &live_paths, &live_clusters) {
                if e.kind() == io::ErrorKind::Interrupted || s.stopped {
                    return Err(e);
                }
                s.warn(format!("ReFS 历史检查点删除扫描部分跳过 · {e}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn crc64_nvme_vector() {
        assert_eq!(super::crc64_nvme(b"123456789"), 0xae8b_1486_0a79_9888);
    }
}
