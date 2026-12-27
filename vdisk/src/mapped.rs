use crate::{util::*, Disk, Format};
use flate2::{Decompress, FlushDecompress, Status};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const PAGE: u64 = 16 * KIB;
const MAX_IO: u64 = 16 * MIB;

struct Page {
    start: u64,
    data: Vec<u8>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Packed {
    pub at: u64,
    pub packed: u64,
    pub capacity: u64,
    pub zlib: bool,
    pub min_output: u64,
}

pub(crate) enum Span {
    Data(u64, u64), // absolute host offset, consecutive length
    Zero(u64),
    Inherited(u64),
    Compressed(Packed, u64),
}
impl Span {
    pub(crate) fn absent(parent: bool, count: u64) -> Self {
        if parent {
            Self::Inherited(count)
        } else {
            Self::Zero(count)
        }
    }
}

pub(crate) struct Source {
    file: File,
    pub len: u64,
    pages: Vec<Page>,
    inflated: Option<(Packed, Vec<u8>)>,
}
impl Source {
    pub fn new(file: File) -> io::Result<Self> {
        let md = file.metadata()?;
        if !md.is_file() {
            return Err(arg("请选择普通镜像文件"));
        }
        ensure(md.len() <= i64::MAX as u64, "镜像文件过大")?;
        Ok(Self {
            file,
            len: md.len(),
            pages: Vec::new(),
            inflated: None,
        })
    }
    pub(crate) fn read(&mut self, at: u64, data: &mut [u8]) -> io::Result<()> {
        range(at, data.len() as u64, self.len)?;
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read_exact(data)
    }
    pub(crate) fn get(&mut self, at: u64, len: u64) -> io::Result<Vec<u8>> {
        ensure(len <= MAX_IO, "元数据区段过大")?;
        range(at, len, self.len)?;
        let mut data = vec![0; len as usize];
        self.read(at, &mut data)?;
        Ok(data)
    }
    /// Tiny LRU to keep L1, L2 and bitmap pages hot during sequential copying.
    pub fn meta(&mut self, at: u64, len: usize) -> io::Result<&[u8]> {
        range(at, len as u64, self.len)?;
        ensure(len <= 4096, "元数据请求超过限制")?;
        let start = at / PAGE * PAGE;
        let i = (at - start) as usize;
        if let Some(index) = self.pages.iter().position(|p| p.start == start) {
            if index > 0 {
                self.pages[..=index].rotate_right(1)
            }
        } else {
            let page = Page {
                start,
                data: self.get(start, (self.len - start).min(PAGE + 4096))?,
            };
            self.pages.truncate(7);
            self.pages.insert(0, page);
        }
        Ok(&self.pages[0].data[i..i + len])
    }
    pub fn le32(&mut self, at: u64) -> io::Result<u32> {
        Ok(le32(self.meta(at, 4)?, 0))
    }
    pub fn le64(&mut self, at: u64) -> io::Result<u64> {
        Ok(le64(self.meta(at, 8)?, 0))
    }
    pub fn be32(&mut self, at: u64) -> io::Result<u32> {
        Ok(be32(self.meta(at, 4)?, 0))
    }
    pub fn be64(&mut self, at: u64) -> io::Result<u64> {
        Ok(be64(self.meta(at, 8)?, 0))
    }
    fn inflate(&mut self, p: Packed) -> io::Result<&[u8]> {
        if self.inflated.as_ref().is_none_or(|(info, _)| info != &p) {
            ensure(
                p.capacity > 0
                    && p.capacity <= MAX_IO
                    && p.packed > 0
                    && p.min_output <= p.capacity,
                "压缩簇参数无效",
            )?;
            let input = self.get(p.at, p.packed)?;
            let mut data = vec![0; p.capacity as usize + 1];
            let mut decoder = Decompress::new(p.zlib);
            let status = decoder
                .decompress(&input, &mut data, FlushDecompress::Finish)
                .map_err(|_| bad("压缩簇校验失败"))?;
            ensure(
                status == Status::StreamEnd
                    && (p.min_output..=p.capacity).contains(&decoder.total_out()),
                "压缩簇长度无效或数据截断",
            )?;
            data.truncate(decoder.total_out() as usize);
            self.inflated = Some((p, data));
        }
        Ok(&self.inflated.as_ref().unwrap().1)
    }
}

impl Disk {
    pub(crate) fn mapped(
        src: Source,
        kind: Format,
        size: u64,
        sector: u32,
        about: impl Into<String>,
        map: impl FnMut(&mut Source, u64) -> io::Result<Span> + Send + 'static,
    ) -> io::Result<Self> {
        Self::mapped_parent(src, kind, size, sector, about, None, map)
    }
    pub(crate) fn mapped_parent(
        mut src: Source,
        kind: Format,
        size: u64,
        sector: u32,
        about: impl Into<String>,
        mut parent: Option<Disk>,
        mut map: impl FnMut(&mut Source, u64) -> io::Result<Span> + Send + 'static,
    ) -> io::Result<Self> {
        ensure(size != 0, "虚拟磁盘容量为零")?;
        let mut about = about.into();
        let depth = parent.as_ref().map_or(0, |d| d.depth + 1);
        if depth != 0 {
            about.push_str(&format!(" · 显式差分链 {depth} 层"))
        }
        let mut disk = Self::new(kind, size, sector, about, move |mut pos, mut out| {
            while !out.is_empty() {
                let n = out.len() as u64;
                let done = match map(&mut src, pos)? {
                    Span::Data(at, count) => {
                        let k = n.min(count) as usize;
                        src.read(at, &mut out[..k])?;
                        k
                    }
                    Span::Zero(count) => {
                        let k = n.min(count) as usize;
                        out[..k].fill(0);
                        k
                    }
                    Span::Inherited(count) => {
                        let d = parent.as_mut().ok_or_else(|| bad("缺少差分盘的基盘"))?;
                        let k = n.min(count) as usize;
                        let covered = (k as u64).min(d.size.saturating_sub(pos)) as usize;
                        if covered > 0 {
                            d.exact(pos, &mut out[..covered])?
                        }
                        out[covered..k].fill(0);
                        k
                    }
                    Span::Compressed(p, within) => {
                        let bytes = src.inflate(p)?;
                        ensure(within < bytes.len() as u64, "压缩区间过短")?;
                        let data = &bytes[within as usize..];
                        let k = data.len().min(out.len());
                        out[..k].copy_from_slice(&data[..k]);
                        k
                    }
                };
                ensure(done != 0, "镜像区段长度为零")?;
                pos += done as u64;
                out = &mut out[done..];
            }
            Ok(())
        })?;
        disk.depth = depth;
        Ok(disk)
    }
}
