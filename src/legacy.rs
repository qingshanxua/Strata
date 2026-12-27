//! Package a user-supplied bootable FAT volume in a new, ordinary disk image.
//! The operating system and VBR come from the selected source, never this binary.
use crate::{flow::*, media::Media, scan::Span};
use anyhow::{Result, bail, ensure};
use std::{
    io::{Seek, SeekFrom, Write},
    path::Path,
};
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Floppy,
    Zip,
    #[default]
    Disk,
}
impl Style {
    pub const ALL: [Style; 3] = [Self::Floppy, Self::Zip, Self::Disk];
    pub fn name(self) -> &'static str {
        match self {
            Self::Floppy => "USB-FDD",
            Self::Zip => "USB-ZIP",
            Self::Disk => "USB-HDD",
        }
    }
    pub fn offset(self) -> u64 {
        match self {
            Self::Floppy => 0,
            Self::Zip => 32 * 512,
            Self::Disk => 1 << 20,
        }
    }
}
fn chs(lba: u64, heads: u16, spt: u16) -> [u8; 3] {
    let cylinder = lba / (heads as u64 * spt as u64);
    let head = lba / spt as u64 % heads as u64;
    let sector = lba % spt as u64 + 1;
    if cylinder > 1023 {
        return [0xfe, 0xff, 0xff];
    }
    [
        head as u8,
        sector as u8 | ((cylinder >> 2) as u8 & 0xc0),
        cylinder as u8,
    ]
}
fn word(data: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([data[i], data[i + 1]])
}
fn dword(data: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(data[i..i + 4].try_into().unwrap())
}
pub fn wrap(
    source: &Media,
    span: Span,
    output: &Path,
    style: Style,
    capacity: Option<u64>,
    m: &Meter,
) -> Result<()> {
    source.source.protect(output)?;
    ensure!(
        source.sector == 512
            && span.len >= 512 * 16
            && span.start.is_multiple_of(512)
            && span.len.is_multiple_of(512),
        "需要一份 512 字节扇区的 FAT 卷"
    );
    Span::new(span.start, span.len, source.len)?;
    let mut read = source.source.open(m)?;
    let volume = volumes::inspect(&mut read, span.start, span.len)?;
    let (kind, is32) = match volume.fs.as_str() {
        "FAT12" => (1, false),
        "FAT16" => (if style == Style::Zip { 6 } else { 14 }, false),
        "FAT32" => (12, true),
        _ => bail!("只接受 FAT12 / FAT16 / FAT32 的启动卷，请核对分区"),
    };
    let vbr = read_at(&mut read, span.start, 512)?;
    ensure!(
        word(&vbr, 11) == 512 && vbr[510..] == [0x55, 0xaa] && matches!(vbr[0], 0xe9 | 0xeb),
        "FAT 启动扇区缺少跳转指令或引导签名"
    );
    let total = if word(&vbr, 19) != 0 {
        word(&vbr, 19) as u64
    } else {
        dword(&vbr, 32) as u64
    };
    ensure!(
        total >= 16 && total <= span.len / 512,
        "FAT 声明容量超出源卷"
    );
    let mut headers = vec![0];
    if is32 {
        let backup = word(&vbr, 50);
        if backup != 0 && backup != 0xffff {
            ensure!(
                backup < word(&vbr, 14) && (backup as u64) < total,
                "FAT32 备份引导区位置异常"
            );
            let second = read_at(&mut read, span.start + backup as u64 * 512, 512)?;
            ensure!(second == vbr, "两份 FAT32 引导记录不一致，请先在副本中处理");
            headers.push(backup as u64 * 512);
        }
    }
    let (heads, spt): (u16, u16) = match style {
        Style::Zip => (64, 32),
        Style::Disk => (255, 63),
        Style::Floppy => match total {
            1440 => (2, 9),
            2400 => (2, 15),
            2880 => (2, 18),
            5760 => (2, 36),
            _ => (2, 18),
        },
    };
    let offset = style.offset();
    let min = offset + total * 512;
    let len = capacity.unwrap_or(if style == Style::Zip {
        min.div_ceil(1 << 20) << 20
    } else {
        min
    });
    ensure!(
        len >= min && len.is_multiple_of(512) && len <= 2u64 << 40,
        "需要至少 {min} 字节且按 512 B 对齐，不超过 2 TiB"
    );
    let mut header = vbr;
    header[24..26].copy_from_slice(&spt.to_le_bytes());
    header[26..28].copy_from_slice(&heads.to_le_bytes());
    header[28..32].copy_from_slice(&((offset / 512) as u32).to_le_bytes());
    let disk_number = if is32 { 64 } else { 36 };
    if matches!(header[disk_number + 2], 0x28 | 0x29) {
        header[disk_number] = if style == Style::Floppy { 0 } else { 128 }
    }
    new_file(output, |w| {
        let _ = crate::deploy::sparse(w);
        w.set_len(len)?;
        if style != Style::Floppy {
            let mut sector = [0u8; 512];
            sector[..440].copy_from_slice(include_bytes!("boot/active.bin"));
            sector[440..444].copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..4]);
            let slot = if style == Style::Zip { 3 } else { 0 };
            let at = 446 + 16 * slot;
            sector[at] = 128;
            sector[at + 4] = kind;
            sector[at + 1..at + 4].copy_from_slice(&chs(offset / 512, heads, spt));
            sector[at + 5..at + 8].copy_from_slice(&chs(offset / 512 + total - 1, heads, spt));
            sector[at + 8..at + 12].copy_from_slice(&((offset / 512) as u32).to_le_bytes());
            sector[at + 12..at + 16].copy_from_slice(&(total as u32).to_le_bytes());
            sector[510..].copy_from_slice(&[0x55, 0xaa]);
            w.rewind()?;
            w.write_all(&sector)?;
        }
        let mut pos = 0;
        let mut ranges = Vec::new();
        for &at in &headers {
            w.seek(SeekFrom::Start(offset + pos))?;
            if at > pos {
                ranges.push((
                    pos,
                    at - pos,
                    pump(&mut read, span.start + pos, at - pos, w, m, "复制保留区")?,
                ))
            }
            w.write_all(&header)?;
            pos = at + 512;
        }
        if total * 512 > pos {
            ranges.push((
                pos,
                total * 512 - pos,
                pump(
                    &mut read,
                    span.start + pos,
                    total * 512 - pos,
                    w,
                    m,
                    "复制 FAT 卷",
                )?,
            ))
        }
        w.flush()?;
        for at in headers {
            ensure!(
                read_at(w, offset + at, 512)? == header,
                "卷引导区回读不相同"
            )
        }
        for (at, n, sum) in ranges {
            ensure!(
                hash_range(w, offset + at, n, m)? == sum,
                "卷数据回读校验未通过"
            )
        }
        let target = volumes::inspect(w, offset, total * 512)?;
        ensure!(
            target.fs == volume.fs && target.label == volume.label,
            "生成卷的类型或标识不一致"
        );
        if style != Style::Floppy {
            let table = layout::read(w, len, 512)?;
            let p = table.partition(if style == Style::Zip { 4 } else { 1 })?;
            ensure!(
                p.active
                    && p.start == offset / 512
                    && p.sectors == total
                    && table.issues.is_empty(),
                "生成分区表的校验结果异常"
            );
        }
        m.check()
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repack_and_read_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for (fs, sz) in [("FAT12", 2u64), ("FAT16", 16), ("FAT32", 70)] {
            let input = dir.path().join(format!("new-{fs}.img"));
            new_file(&input, |w| {
                let bytes = (sz + 2) << 20;
                w.set_len(bytes)?;
                let mut d = layout::Disk::new(bytes, 512, layout::Scheme::Mbr)?;
                let n = d.add(2048, sz << 11, "0C", "")?;
                d.save(w)?;
                d.format(w, n, fs, "PACK", |_, _| true)?;
                d.write_file(
                    w,
                    n,
                    "/SOURCE.TXT",
                    &mut std::io::Cursor::new(b"example"),
                    7,
                    |_, _| true,
                )?;
                d.save(w)?;
                Ok(())
            })?;
            let m = Meter::default();
            let media = Media::image(&input, None, None, &m)?;
            for style in Style::ALL {
                let output = dir.path().join(format!("{}-{fs}.img", style.name()));
                wrap(&media, media.range(Some(0))?, &output, style, None, &m)?;
                let mut reader = regular(&output)?;
                let at = style.offset();
                let boot = read_at(&mut reader, at, 512)?;
                assert_eq!(dword(&boot, 28) as u64, at / 512);
                if style == Style::Zip {
                    assert_eq!((word(&boot, 24), word(&boot, 26)), (32, 64))
                }
                let data = volumes::scan(&mut reader, at, sz << 20, &Default::default(), &m.stop)?;
                let entry = data
                    .entries
                    .iter()
                    .find(|x| x.name.eq_ignore_ascii_case("SOURCE.TXT"))
                    .unwrap();
                assert_eq!(
                    volumes::preview(&mut reader, entry, 16, &m.stop)?,
                    b"example"
                );
            }
        }
        Ok(())
    }
}
