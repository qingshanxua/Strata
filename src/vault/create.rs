//! SDI creation and differential reference handling shared by GUI and CLI.
use super::*;
use crate::{
    media::{Media, Stamp},
    scan::Span,
};
use std::path::Path;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Level {
    Store,
    #[default]
    Fast,
    Balanced,
    Dense,
}
impl Level {
    pub(super) fn compression(self) -> Compression {
        match self {
            Self::Store => Compression::none(),
            Self::Fast => Compression::fast(),
            Self::Balanced => Compression::default(),
            Self::Dense => Compression::best(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Settings {
    pub base: Option<Stamp>,
    pub allocated: bool,
    pub level: Level,
}

/// One full reference, selected by the user. Never follow embedded filenames.
/// The digest in the difference header always describes the logical bytes.
pub fn reference(stamp: &Stamp, m: &Meter) -> Result<Reader> {
    open_base_checked(stamp, None, m)
}

fn open_base_checked(stamp: &Stamp, sector: Option<u32>, m: &Meter) -> Result<Reader> {
    let mut file = stamp.open()?;
    if is_archive(&mut file)? {
        let mut disk = Archive::open(file, None, m)
            .context("请选择完整的 SDI 作为基准，不能使用需要上级镜像的差异备份")?;
        ensure!(
            sector.is_none_or(|n| disk.info.sector == n),
            "SDI 基准逻辑扇区大小不匹配"
        );
        disk.verify(m).context("完整 SDI 基准数据未通过校验")?;
        disk.rewind()?;
        Ok(Box::new(disk))
    } else {
        ensure!(
            !crate::rescue::recognized(&mut file)?,
            "分段记录不能用作基准，请选择完整 RAW 或 SDI"
        );
        file.rewind()?;
        Ok(Box::new(file))
    }
}

/// Read only occupied source ranges. The included spans have been checked for
/// overflow, order, bounds and conflicts with live files by space::checked_map.
pub(super) fn read_mapped<R: Read + Seek>(
    src: &mut R,
    ranges: &[(u64, u64)],
    at: u64,
    out: &mut [u8],
) -> Result<()> {
    out.fill(0);
    let end = at.checked_add(out.len() as u64).context("读取范围越界")?;
    let first = ranges.partition_point(|&(offset, len)| offset + len <= at);
    for &(offset, len) in &ranges[first..] {
        if offset >= end {
            break;
        }
        let begin = offset.max(at);
        let until = (offset + len).min(end);
        src.seek(SeekFrom::Start(begin))?;
        src.read_exact(&mut out[(begin - at) as usize..(until - at) as usize])?;
    }
    Ok(())
}

/// Create a fresh archive, reopen its reference(s), and verify the logical
/// stream before the temporary file is published under the requested path.
pub fn create(
    media: &Media,
    span: &Span,
    out: &Path,
    opt: &Settings,
    m: &Meter,
) -> Result<(Info, u64)> {
    Span::new(span.start, span.len, media.len)?;
    media.source.protect(out)?;
    let mut source = media.source.open(m)?;
    let map = if opt.allocated {
        ensure!(
            media.source.physical().is_none(),
            "仅已用簇备份需要静态镜像"
        );
        ensure!(
            (span.start == 0 && span.len == media.len)
                || media
                    .areas
                    .iter()
                    .any(|p| p.start == span.start && p.bytes == span.len),
            "只可选取完整分区或单卷镜像"
        );
        Some(crate::space::checked_map(
            &mut source,
            span.start,
            span.len,
            m,
        )?)
    } else {
        None
    };
    let skipped = map.as_ref().map_or(0, |a| a.free_bytes);
    let open_base = || {
        opt.base
            .as_ref()
            .map(|s| open_base_checked(s, Some(media.sector), m))
            .transpose()
    };
    let base = open_base()?;
    new_file(out, |w| {
        let job = Encoding {
            start: span.start,
            len: span.len,
            sector: media.sector,
            base,
            level: opt.level,
            map: map.as_ref(),
        };
        let info = encode(&mut source, job, w, m)?;
        w.sync_all()?;
        let mut verify = Archive::open(w.try_clone()?, open_base()?, m)?;
        ensure!(verify.verify(m)? == info.sha256, "备份回读结果与输入不一致");
        m.check()?;
        Ok((info, skipped))
    })
}
