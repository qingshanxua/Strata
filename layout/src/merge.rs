//! Join ordinary NTFS pairs or FAT-family data partitions inside an isolated image copy.
//! The right tree is staged before any overlap. Nothing points at its original
//! sectors after growth starts. Every retained and migrated file is re-read.
mod nt;
use crate::{
    BASIC, Disk, Partition, Scheme, attributes::Metadata, change::pct, format::fail,
    fsedit::normalize, util::*,
};
use ferrosys::{exfat, fat};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashSet},
    io::{self, Cursor, Read, Result, Seek, SeekFrom, Write},
};

const MAX_ITEMS: usize = 65_536;
const MAX_PATH_BYTES: usize = 16 << 20;
const MEMORY_BYTES: u64 = 128 << 20;
const CHUNK: usize = 1 << 20;
type Index = BTreeMap<String, Item>;

#[derive(Debug)]
struct Item {
    directory: bool,
    size: u64,
    crc: u32,
    offset: u64,
    metadata: Metadata,
    nt: Option<nt::Details>,
}

struct WalkError(io::Error);
impl From<fat::ReadError> for WalkError {
    fn from(e: fat::ReadError) -> Self {
        Self(fail(e))
    }
}
impl From<exfat::ReadError> for WalkError {
    fn from(e: exfat::ReadError) -> Self {
        Self(fail(e))
    }
}

struct Meter<'a, R, F> {
    inner: R,
    done: &'a Cell<u64>,
    total: u64,
    cb: &'a mut F,
    calls: u64,
    bytes: u64,
    stopped: bool,
}
impl<R: Read, F: FnMut(u64, u64) -> bool> Read for Meter<'_, R, F> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.calls += 1;
        if self.calls.is_multiple_of(128) || self.bytes >= CHUNK as u64 {
            self.bytes = 0;
            self.stopped |= !(self.cb)(self.done.get(), self.total)
        }
        if self.stopped || self.calls > 64_000_000 {
            self.stopped = true;
            return Err(bad("合并校验已取消或读取次数超限"));
        }
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }
}
impl<R: Seek, F> Seek for Meter<'_, R, F> {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.inner.seek(pos)
    }
}

trait Scratch: Read + Write + Seek {}
impl<S: Read + Write + Seek> Scratch for S {}
enum Stage<'a> {
    Original {
        prefix: &'a str,
    },
    Incoming {
        prefix: &'a str,
        scratch: &'a mut dyn Scratch,
        limit: u64,
    },
    Verify {
        incoming: &'a Index,
        scratch: &'a mut dyn Scratch,
    },
}

#[derive(Clone, Copy)]
struct Phase {
    sector: u32,
    total: u64,
    base: u64,
    span: u64,
}
impl Phase {
    fn progress(self, done: u64, total: u64) -> u64 {
        pct(done, total, self.total, self.base, self.span)
    }
}

fn inventory(
    rw: &mut (impl Read + Seek),
    volume: &Partition,
    phase: Phase,
    mut stage: Stage<'_>,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<Index> {
    let bytes = volume.sectors * u64::from(phase.sector);
    let mut index = Index::new();
    let mut names = HashSet::new();
    let mut path_bytes = 0usize;
    let mut contents = 0u64;
    let at = Cell::new(phase.progress(0, bytes));
    progress(cb, at.get(), phase.total)?;
    let region = Region::new(rw, volume.start * u64::from(phase.sector), bytes);
    let mut meter = Meter {
        inner: region,
        done: &at,
        total: phase.total,
        cb,
        calls: 0,
        bytes: 0,
        stopped: false,
    };
    let mut buf = vec![0; CHUNK];
    let mut compare = vec![0; CHUNK];
    let reserved_name = if let Stage::Original { prefix } = &stage {
        Some(*prefix)
    } else {
        None
    };
    let mut visit = |path: Vec<u8>,
                     mut entry: Item,
                     read: &mut dyn FnMut(u64, &mut [u8]) -> Result<usize>|
     -> Result<()> {
        if path == b"/" {
            return Ok(());
        }
        let old = String::from_utf8(path).map_err(fail)?;
        ensure(
            old.starts_with('/') && !old.contains(char::REPLACEMENT_CHARACTER),
            "文件名编码存在歧义，停止合并",
        )?;
        let path = if let Stage::Incoming { prefix, .. } = &stage {
            format!("{prefix}{old}")
        } else {
            old
        };
        ensure(normalize(&path)? == path, "卷内路径不规范")?;
        path_bytes += path.len();
        ensure(
            index.len() < MAX_ITEMS && path_bytes <= MAX_PATH_BYTES,
            "目录条目数或路径总长度超出合并上限",
        )?;
        ensure(
            names.insert(path.to_lowercase()),
            "存在大小写不敏感的重名路径",
        )?;
        entry.offset = contents;
        ensure(entry.size <= bytes - contents, "文件内容合计超出卷边界")?;
        if let Stage::Incoming { limit, .. } = &stage {
            ensure(
                entry.size + contents <= *limit,
                "右侧文件超过内存暂存上限，请使用空白暂存流",
            )?;
        }
        let expected = match &mut stage {
            Stage::Verify { incoming, scratch } => {
                if let Some(before) = incoming.get(&path) {
                    ensure(
                        entry.size == before.size && entry.directory == before.directory,
                        "合并后文件类型或长度发生变化",
                    )?;
                    scratch.seek(SeekFrom::Start(before.offset))?;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        let mut hasher = crc32fast::Hasher::new();
        while contents - entry.offset < entry.size {
            let offset = contents - entry.offset;
            let take = (entry.size - offset).min(CHUNK as u64) as usize;
            let n = read(offset, &mut buf[..take])?;
            ensure(n > 0 && n <= take, "读取待合并文件时提前结束")?;
            match &mut stage {
                Stage::Incoming { scratch, .. } => scratch.write_all(&buf[..n])?,
                Stage::Verify { scratch, .. } if expected => {
                    scratch.read_exact(&mut compare[..n])?;
                    ensure(
                        compare[..n] == buf[..n],
                        format!("合并后内容不一致，{path}"),
                    )?;
                }
                _ => {}
            }
            hasher.update(&buf[..n]);
            contents += n as u64;
            at.set(phase.progress(contents, bytes))
        }
        entry.crc = hasher.finalize();
        index.insert(path, entry);
        Ok(())
    };
    macro_rules! walk {
        ($reader:expr, $node:ident, $size:expr) => {{
            let reader = &mut $reader;
            let report = reader.scan();
            ensure(
                !report.is_truncated() && report.source_failures().is_empty(),
                "合并前后目录校验未能完成",
            )?;
            if let Some(a) = report.anomalies().first() {
                return Err(bad(format!(
                    "分区 {} 目录或分配表存在异常，{}",
                    volume.number, a.detail
                )));
            }
            reader
                .walk_with::<WalkError>(|r, v| {
                    let $node = &v.node;
                    let dir = $node.is_dir();
                    let entry = Item {
                        directory: dir,
                        size: if dir { 0 } else { $size },
                        crc: 0,
                        offset: 0,
                        metadata: Metadata::from($node),
                        nt: None,
                    };
                    visit(v.path, entry, &mut |pos, b| {
                        r.read_into($node, pos, b).map_err(fail)
                    })
                    .map_err(WalkError)
                })
                .map_err(|e| e.0)?;
        }};
    }
    if volume.fs == "NTFS" {
        nt::walk(&mut meter, bytes, visit)?;
    } else if volume.fs == "exFAT" {
        crate::exresize::boot_pair(&mut meter, bytes, phase.sector)?;
        let mut reader = exfat::Reader::open(&mut meter).map_err(fail)?;
        walk!(reader, node, node.data_length);
    } else {
        let mut reader = fat::Reader::open(&mut meter).map_err(fail)?;
        reader.verify_tables().map_err(fail)?;
        if let Some(prefix) = reserved_name {
            let root = reader.root();
            let items = reader.read_dir(&root).map_err(fail)?;
            ensure(
                !items
                    .iter()
                    .any(|e| e.short_name.eq_ignore_ascii_case(&prefix.as_bytes()[1..])),
                "左侧存在同名 FAT 短文件名",
            )?
        }
        walk!(reader, node, u64::from(node.size));
    }
    ensure(!meter.stopped, "合并已取消")?;
    progress(cb, phase.progress(bytes, bytes), phase.total)?;
    Ok(index)
}

fn data_volume(d: &Disk, p: &Partition) -> Result<()> {
    ensure(
        matches!(
            p.fs.as_str(),
            "FAT12" | "FAT16" | "FAT32" | "exFAT" | "NTFS"
        ),
        "合并支持 FAT12/16/32、exFAT 或两个普通 NTFS 数据卷",
    )?;
    ensure(!p.active, "请保留活动分区的引导配置")?;
    match d.scheme {
        Scheme::Gpt => ensure(
            p.kind.eq_ignore_ascii_case(BASIC) && p.attrs & 7 == 0,
            "只合并普通数据分区，请保留系统或固件分区",
        ),
        Scheme::Mbr => ensure(
            matches!(
                p.kind.to_ascii_uppercase().as_str(),
                "01" | "04"
                    | "06"
                    | "07"
                    | "0B"
                    | "0C"
                    | "0E"
                    | "11"
                    | "14"
                    | "16"
                    | "17"
                    | "1B"
                    | "1C"
                    | "1E"
            ),
            "只合并普通 MBR 数据分区",
        ),
        Scheme::Raw => Err(bad("整卷镜像没有可合并的分区")),
    }
}

struct Request<'a> {
    left: u32,
    right: u32,
    directory: &'a str,
    limit: u64,
}

impl Disk {
    /// Memory-backed merge. At most 128 MiB of right-hand file payload is staged.
    /// Both inputs must be adjacent, ordinary FAT-family data partitions or a pair of simple NTFS data volumes.
    pub fn merge(
        &mut self,
        rw: &mut (impl Read + Write + Seek + Send),
        left: u32,
        right: u32,
        directory: &str,
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        self.merge_inner(
            rw,
            Request {
                left,
                right,
                directory,
                limit: MEMORY_BYTES,
            },
            &mut Cursor::new(Vec::new()),
            &mut cb,
        )
    }

    /// For larger volumes supply a distinct, empty temporary stream. It holds
    /// user file contents and must be discarded on success, failure or cancel.
    pub fn merge_with_scratch(
        &mut self,
        rw: &mut (impl Read + Write + Seek + Send),
        left: u32,
        right: u32,
        directory: &str,
        scratch: &mut (impl Read + Write + Seek),
        mut cb: impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        self.merge_inner(
            rw,
            Request {
                left,
                right,
                directory,
                limit: u64::MAX,
            },
            scratch,
            &mut cb,
        )
    }

    fn merge_inner(
        &mut self,
        rw: &mut (impl Read + Write + Seek + Send),
        request: Request<'_>,
        scratch: &mut dyn Scratch,
        cb: &mut impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        ensure(
            scratch.seek(SeekFrom::End(0))? == 0,
            "合并需要独立的空白临时流",
        )?;
        let Request {
            left,
            right,
            directory,
            limit,
        } = request;
        let prefix = normalize(directory)?;
        ensure(!prefix[1..].contains('/'), "请指定左侧根目录下的新文件夹名")?;
        let (a, off_a, len_a) = self.writable(left)?;
        let (b, off_b, len_b) = self.writable(right)?;
        data_volume(self, &a)?;
        data_volume(self, &b)?;
        let ntfs = a.fs == "NTFS";
        ensure(
            !ntfs || self.sector_size == 512,
            "NTFS 合并目前仅支持 512 字节逻辑扇区",
        )?;
        ensure(
            ntfs == (b.fs == "NTFS"),
            "NTFS 合并需要两个相邻的普通 NTFS 数据卷",
        )?;
        ensure(
            off_a + len_a <= off_b && off_b - off_a - len_a <= 1 << 20,
            "需按从左到右选择相邻分区，间隔最多 1 MiB",
        )?;
        let ss = self.sector_size;
        let s = u64::from(ss);
        let total = off_b + len_b - off_a;
        progress(cb, 0, total)?;
        for p in [&a, &b] {
            let end = p.start + p.sectors;
            let current = crate::probe_volume(rw, end * s, ss, p.start)?
                .ok_or_else(|| bad("合并前卷校验失败"))?;
            ensure(
                current.fs == p.fs && current.fs_bytes.is_some_and(|n| n <= p.sectors * s),
                "待合并卷已改变，请重新打开镜像",
            )?
        }
        if off_a + len_a < off_b {
            let gap = get(rw, off_a + len_a, (off_b - off_a - len_a) as usize)?;
            for (i, sector) in gap.chunks_exact(ss as usize).enumerate() {
                let lba = a.start + a.sectors + i as u64;
                ensure(
                    b.ebr == Some(lba) || sector.iter().all(|&v| v == 0),
                    "分区之间存在额外数据，未合并",
                )?
            }
        }
        let mut next = self.clone();
        next.remove(right)?;
        ensure(
            next.partition(left)?.start == a.start,
            "删除右分区会改变左侧编号",
        )?;
        let mut check = next.clone();
        check.partition_mut(left)?.sectors = total / s;
        check.validate()?;
        let phase = |base, span| Phase {
            sector: ss,
            total,
            base,
            span,
        };
        let rights = if ntfs {
            let left = nt::check(rw, off_a, len_a, ss, 0, total, cb)?;
            let right = nt::check(rw, off_b, len_b, ss, 0, total, cb)?;
            ensure(left == right, "卷根目录权限不同，未迁移")?;
            Some(left)
        } else {
            None
        };
        let original = inventory(
            rw,
            &a,
            phase(0, 12),
            Stage::Original { prefix: &prefix },
            cb,
        )?;
        let folded = prefix.to_lowercase();
        ensure(
            !original.keys().any(|k| k.to_lowercase() == folded),
            "左侧已有同名文件或目录",
        )?;
        let incoming = inventory(
            rw,
            &b,
            phase(12, 20),
            Stage::Incoming {
                prefix: &prefix,
                scratch,
                limit,
            },
            cb,
        )?;
        let bytes = incoming.values().map(|v| v.size).sum::<u64>();
        ensure(
            original.len() + incoming.len() < MAX_ITEMS,
            "合并后的文件数量超过上限",
        )?;
        let paths = original
            .keys()
            .chain(incoming.keys())
            .map(String::len)
            .sum::<usize>();
        ensure(
            paths + prefix.len() <= MAX_PATH_BYTES,
            "合并后的路径总长度超出上限",
        )?;
        if !ntfs && a.fs != "exFAT" {
            ensure(
                incoming.values().all(|x| x.size <= u64::from(u32::MAX)),
                "右分区存在超出 FAT 大小限制的文件",
            )?;
        }
        scratch.flush()?;
        ensure(
            scratch.seek(SeekFrom::End(0))? == bytes,
            "暂存数据长度不一致",
        )?;
        progress(cb, phase(32, 0).progress(1, 1), total)?;
        next.resize(rw, left, total / s, |i, n| {
            cb(pct(i, n, total, 32, 24), total)
        })?;
        next.mkdir(rw, left, &prefix)?;
        let mut written = 0;
        let mut metadata = Vec::with_capacity(incoming.len());
        for (path, v) in &incoming {
            progress(cb, pct(written, bytes.max(1), total, 56, 22), total)?;
            if v.directory {
                next.mkdir(rw, left, path)?;
            } else {
                scratch.seek(SeekFrom::Start(v.offset))?;
                next.write_file(
                    rw,
                    left,
                    path,
                    &mut (&mut *scratch).take(v.size),
                    v.size,
                    |i, _| cb(pct(written + i, bytes.max(1), total, 56, 22), total),
                )?;
                written += v.size;
            }
            metadata.push((path.as_str(), v.metadata))
        }
        let mut mp = |i, n| cb(pct(i, n, total, 78, 7), total);
        if ntfs {
            nt::apply(rw, off_a, total, &incoming, &mut mp)?;
        } else {
            crate::attributes::apply(rw, off_a, total, &a.fs, &metadata, &mut mp)?;
        }
        rw.flush()?;
        if let Some(expected) = rights {
            let after = nt::check(rw, off_a, total, ss, phase(85, 0).progress(1, 1), total, cb)?;
            ensure(expected == after, "合并后权限信息发生变化")?;
        }
        let current = inventory(
            rw,
            next.partition(left)?,
            phase(85, 14),
            Stage::Verify {
                incoming: &incoming,
                scratch,
            },
            cb,
        )?;
        ensure(
            current.len() == original.len() + incoming.len() + 1
                && current.get(&prefix).is_some_and(|v| v.directory),
            "合并后目录数量或类型异常",
        )?;
        for (name, old) in original.iter().chain(incoming.iter()) {
            let new = current
                .get(name)
                .ok_or_else(|| bad(format!("合并后缺少 {name}")))?;
            ensure(
                old.directory == new.directory
                    && old.size == new.size
                    && old.crc == new.crc
                    && if ntfs {
                        old.nt == new.nt
                    } else {
                        old.metadata.matches(new.metadata, &a.fs)?
                    },
                format!("合并后文件校验失败，{name}"),
            )?;
        }
        progress(cb, total, total)?;
        *self = next;
        Ok(())
    }
}
