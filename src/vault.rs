//! SDI1 is an independent block archive, with compressed, zero and base-reference blocks.
//! Supports multi-generation incremental chains, deduplication reporting, and offline
//! BitLocker FVE structure backup.
mod bitlocker;
mod chain;
mod create;
use crate::flow::*;
use anyhow::{Context, Result, bail, ensure};
pub use bitlocker::{
    BitLockerStructureReport, FveCopyStatus, backup_bitlocker_structures,
    inspect_bitlocker_metadata,
};
pub use chain::{
    ArchiveHeaderSummary, ChainReport, DedupStats, VersionEntry, consolidate_chain,
    create_incremental, inspect_chain, open_chain, peek_header,
};
pub use create::{Level, Settings, create, reference};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};
const MAGIC: &[u8; 8] = b"STRATA1\0";
const HEADER: u64 = 120;
const CHUNK: usize = 1 << 20;
const LIMIT: u64 = 8_388_608;

#[derive(Debug, Clone)]
pub struct Info {
    pub len: u64,
    pub sector: u32,
    pub saved: u64,
    pub sha256: String,
    pub inherited: u64,
    pub zeros: u64,
    pub packed: u64,
}
pub fn write<R: Read + Seek>(
    src: &mut R,
    start: u64,
    len: u64,
    sector: u32,
    base: Option<Reader>,
    w: &mut File,
    m: &Meter,
) -> Result<Info> {
    encode(
        src,
        Encoding {
            start,
            len,
            sector,
            base,
            level: Level::Fast,
            map: None,
        },
        w,
        m,
    )
}

struct Encoding<'a> {
    start: u64,
    len: u64,
    sector: u32,
    base: Option<Reader>,
    level: Level,
    map: Option<&'a volumes::Allocation>,
}
fn encode<R: Read + Seek>(src: &mut R, job: Encoding<'_>, w: &mut File, m: &Meter) -> Result<Info> {
    let Encoding {
        start,
        len,
        sector,
        mut base,
        level,
        map,
    } = job;
    ensure!(
        len > 0 && len.div_ceil(CHUNK as u64) <= LIMIT && start.checked_add(len).is_some(),
        "归档长度应在 1 字节至 8 TiB"
    );
    ensure!(
        matches!(
            sector,
            512 | 1024 | 2048 | 4096 | 8192 | 16384 | 32768 | 65536
        ),
        "扇区大小无效"
    );
    ensure!(w.metadata()?.len() == 0, "归档必须写入新文件");
    let mut bh = Sha256::new();
    let mut all = Sha256::new();
    let mut table = Sha256::new();
    if let Some(b) = base.as_mut() {
        ensure!(b.seek(SeekFrom::End(0))? == len, "基准镜像的逻辑容量不匹配");
        b.rewind()?;
    }
    src.seek(SeekFrom::Start(start))?;
    w.rewind()?;
    w.write_all(&[0; HEADER as usize])?;
    let mut data = vec![0; CHUNK];
    let mut old = data.clone();
    let mut pos = 0;
    let (mut inherited, mut zeros, mut packed) = (0, 0, 0);
    m.begin(
        if base.is_some() {
            "生成差异备份"
        } else {
            "创建压缩备份"
        },
        len,
        true,
    );
    while pos < len {
        m.check()?;
        let n = (len - pos).min(CHUNK as u64) as usize;
        let s = &mut data[..n];
        if let Some(a) = map {
            create::read_mapped(src, &a.ranges, start + pos, s)?;
        } else {
            src.read_exact(s)?;
        }
        all.update(&*s);
        let same = if let Some(b) = base.as_mut() {
            b.read_exact(&mut old[..n])?;
            bh.update(&old[..n]);
            s == &old[..n]
        } else {
            false
        };
        let mut z = vec![];
        let tag = if s.iter().all(|b| *b == 0) {
            zeros += 1;
            0
        } else if same {
            inherited += 1;
            1
        } else if level == Level::Store {
            3
        } else {
            let mut enc = ZlibEncoder::new(Vec::new(), level.compression());
            enc.write_all(s)?;
            z = enc.finish()?;
            if z.len() < n {
                packed += 1;
                2
            } else {
                3
            }
        };
        let bytes: &[u8] = match tag {
            2 => &z,
            3 => s,
            _ => &[],
        };
        let mut d = [0; 37];
        d[0] = tag;
        d[1..5].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        d[5..].copy_from_slice(&Sha256::digest(&*s));
        table.update(d);
        w.write_all(&d)?;
        w.write_all(bytes)?;
        pos += n as u64;
        m.progress(pos, len);
    }
    let saved = w.stream_position()?;
    w.rewind()?;
    let dig = all.finalize();
    let mut head = vec![];
    head.extend(MAGIC);
    head.extend(len.to_le_bytes());
    head.extend(sector.to_le_bytes());
    head.extend((CHUNK as u32).to_le_bytes());
    head.extend(dig);
    if inherited > 0 {
        head.extend(bh.finalize())
    } else {
        head.extend([0; 32])
    };
    table.update(&head);
    head.extend(table.finalize());
    w.write_all(&head)?;
    w.flush()?;
    m.check()?;
    Ok(Info {
        len,
        sector,
        saved,
        sha256: hex(&dig),
        inherited,
        zeros,
        packed,
    })
}
struct Block {
    at: u64,
    tag: u8,
    bytes: u32,
    hash: [u8; 32],
}
pub struct Archive {
    src: File,
    base: Option<Reader>,
    index: Vec<Block>,
    pub info: Info,
    base_sha256: Option<String>,
    pos: u64,
    cache: Vec<u8>,
    cached: Option<usize>,
}
pub fn is_archive(f: &mut File) -> Result<bool> {
    f.rewind()?;
    let mut d = [0; 8];
    let ok = f.metadata()?.len() >= 8 && {
        f.read_exact(&mut d)?;
        &d == MAGIC
    };
    f.rewind()?;
    Ok(ok)
}
impl Archive {
    pub fn open(mut src: File, mut base: Option<Reader>, m: &Meter) -> Result<Self> {
        let saved = src.metadata()?.len();
        src.rewind()?;
        let mut head = [0; HEADER as usize];
        src.read_exact(&mut head)?;
        ensure!(&head[..8] == MAGIC, "非 SDI1 备份");
        let len = u64::from_le_bytes(head[8..16].try_into()?);
        let sector = u32::from_le_bytes(head[16..20].try_into()?);
        ensure!(
            u32::from_le_bytes(head[20..24].try_into()?) == CHUNK as u32
                && (512..=65536).contains(&sector)
                && sector.is_power_of_two(),
            "无效的块大小或逻辑扇区"
        );
        let n = len.div_ceil(CHUNK as u64);
        ensure!(
            (1..=LIMIT).contains(&n) && saved >= HEADER + 37 * n,
            "归档索引长度不合理"
        );
        let mut table = Sha256::new();
        let (mut inherited, mut zeros, mut packed) = (0, 0, 0);
        let mut index = Vec::new();
        m.begin("验证 SDI 索引", n, false);
        for i in 0..n {
            m.check()?;
            let mut d = [0; 37];
            src.read_exact(&mut d)?;
            table.update(d);
            let at = src.stream_position()?;
            let bytes = u32::from_le_bytes(d[1..5].try_into()?);
            let raw = (len - i * CHUNK as u64).min(CHUNK as u64);
            match (d[0], bytes) {
                (0, 0) => zeros += 1,
                (1, 0) => inherited += 1,
                (2, k) if k > 0 && k as u64 <= raw => packed += 1,
                (3, k) if k as u64 == raw => {}
                _ => bail!("第 {} 块长度或编码不合法", i + 1),
            }
            ensure!(at + bytes as u64 <= saved, "数据被截断");
            index.push(Block {
                tag: d[0],
                at,
                bytes,
                hash: d[5..].try_into()?,
            });
            src.seek(SeekFrom::Current(bytes as i64))?;
            m.progress(i + 1, n);
        }
        table.update(&head[..88]);
        ensure!(
            table.finalize()[..] == head[88..] && src.stream_position()? == saved,
            "SDI 索引校验失败"
        );
        if inherited > 0 {
            let b = base
                .as_mut()
                .context("这是差异归档，请在备份页选择对应的完整 SDI 或 RAW 基准文件")?;
            ensure!(
                b.seek(SeekFrom::End(0))? == len && hash_range(b, 0, len, m)? == hex(&head[56..88]),
                "基准镜像校验失败"
            );
        }
        let base_sha256 = if inherited > 0 {
            Some(hex(&head[56..88]))
        } else {
            None
        };
        Ok(Self {
            src,
            base,
            index,
            info: Info {
                len,
                sector,
                saved,
                sha256: hex(&head[24..56]),
                inherited,
                zeros,
                packed,
            },
            base_sha256,
            pos: 0,
            cache: vec![],
            cached: None,
        })
    }
    pub fn base_sha256(&self) -> Option<&str> {
        self.base_sha256.as_deref()
    }
    pub fn dedup_stats(&self) -> DedupStats {
        DedupStats::from_info(&self.info)
    }
    fn load(&mut self, i: usize) -> Result<()> {
        if self.cached == Some(i) {
            return Ok(());
        }
        self.cached = None;
        let b = self.index.get(i).context("块超出索引")?;
        let n = (self.info.len - i as u64 * CHUNK as u64).min(CHUNK as u64) as usize;
        self.cache.clear();
        match b.tag {
            0 => self.cache.resize(n, 0),
            1 => {
                self.cache = read_at(
                    self.base.as_mut().context("缺少基准镜像")?,
                    i as u64 * CHUNK as u64,
                    n,
                )?
            }
            2 => {
                let v = read_at(&mut self.src, b.at, b.bytes as usize)?;
                let mut z = ZlibDecoder::new(&v[..]);
                z.by_ref().take(n as u64 + 1).read_to_end(&mut self.cache)?;
                ensure!(z.total_in() == v.len() as u64, "压缩块多余数据")
            }
            3 => self.cache = read_at(&mut self.src, b.at, n)?,
            _ => bail!("无效编码"),
        }
        ensure!(
            self.cache.len() == n && Sha256::digest(&self.cache)[..] == b.hash,
            "第 {} 块 SHA-256 校验失败",
            i + 1
        );
        self.cached = Some(i);
        Ok(())
    }
    pub fn verify(&mut self, m: &Meter) -> Result<String> {
        let len = self.info.len;
        let v = hash_range(self, 0, len, m)?;
        ensure!(v == self.info.sha256, "整盘校验失败");
        Ok(v)
    }
}
impl Read for Archive {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.info.len || to.is_empty() {
            return Ok(0);
        }
        let i = (self.pos / CHUNK as u64) as usize;
        let from = (self.pos % CHUNK as u64) as usize;
        self.load(i).map_err(io::Error::other)?;
        let n = to.len().min(self.cache.len() - from);
        to[..n].copy_from_slice(&self.cache[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}
impl Seek for Archive {
    fn seek(&mut self, s: SeekFrom) -> io::Result<u64> {
        self.pos = match s {
            SeekFrom::Start(a) => Some(a),
            SeekFrom::End(x) => self.info.len.checked_add_signed(x),
            SeekFrom::Current(x) => self.pos.checked_add_signed(x),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn differential_and_damage() {
        let old = vec![123; CHUNK * 2 + 247];
        let mut data = old.clone();
        data[CHUNK..CHUNK * 2].fill(0);
        data[CHUNK * 2 + 42] = 59;
        let mut w = tempfile::tempfile().unwrap();
        let m = Meter::default();
        let info = write(
            &mut Cursor::new(&data),
            0,
            data.len() as u64,
            512,
            Some(Box::new(Cursor::new(old.clone()))),
            &mut w,
            &m,
        )
        .unwrap();
        assert_eq!(info.zeros, 1);
        assert_eq!(info.inherited, 1);
        assert_eq!(info.packed, 1);
        assert!(Archive::open(w.try_clone().unwrap(), None, &m).is_err());
        assert!(
            Archive::open(
                w.try_clone().unwrap(),
                Some(Box::new(Cursor::new(data.clone()))),
                &m
            )
            .is_err()
        );
        let mut r = Archive::open(
            w.try_clone().unwrap(),
            Some(Box::new(Cursor::new(old.clone()))),
            &m,
        )
        .unwrap();
        assert_eq!(r.verify(&m).unwrap(), info.sha256);
        assert_eq!(
            read_at(&mut r, CHUNK as u64 - 10, 30).unwrap(),
            &data[CHUNK - 10..CHUNK + 20]
        );
        drop(r);
        w.seek(SeekFrom::End(-5)).unwrap();
        w.write_all(&[7; 5]).unwrap();
        assert!(
            Archive::open(w, Some(Box::new(Cursor::new(old))), &m)
                .unwrap()
                .verify(&m)
                .is_err()
        );
    }
}
