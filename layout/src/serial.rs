//! Volume serials are filesystem metadata, independent of the partition GUID
//! and disk ID. Only the relevant fields and checksums are replaced.
use crate::{
    Disk,
    format::{NtDisk, exfat_checksum},
    probe_volume,
    util::*,
};
use std::io::{Read, Result, Seek, Write};

fn field(boot: &[u8], fs: &str, ss: u32) -> Result<(usize, bool)> {
    ensure(u16le(boot, 510) == 0xaa55, "卷缺少引导标识")?;
    if fs == "exFAT" {
        ensure(
            &boot[3..11] == b"EXFAT   " && boot[108] == ss.trailing_zeros() as u8,
            "exFAT 逻辑扇区大小不符",
        )?;
        return Ok((100, false));
    }
    ensure(u32::from(u16le(boot, 11)) == ss, "卷逻辑扇区大小不符")?;
    match fs {
        "NTFS" if &boot[3..11] == b"NTFS    " => Ok((72, true)),
        "FAT32" if matches!(boot[66], 0x28 | 0x29) => Ok((67, false)),
        "FAT12" | "FAT16" if matches!(boot[38], 0x28 | 0x29) => Ok((39, false)),
        _ => Err(bad("仅支持含扩展引导记录的 FAT、exFAT 和 NTFS 卷序列号")),
    }
}
impl Disk {
    /// Read the 32-bit FAT/exFAT or 64-bit NTFS filesystem volume serial.
    pub fn volume_serial(&self, r: &mut (impl Read + Seek), number: u32) -> Result<u64> {
        let p = self.partition(number)?;
        let ss = self.sector_size;
        let n = geometry(self.size, ss)?;
        ensure(
            p.start < n && p.sectors > 0 && p.sectors <= n - p.start,
            "卷范围无效",
        )?;
        let start = p.start * u64::from(ss);
        let end = start + p.sectors * u64::from(ss);
        let parsed = probe_volume(r, end, ss, p.start)?.ok_or_else(|| bad("未识别的卷"))?;
        ensure(
            parsed.fs == p.fs && parsed.fs_bytes.is_some_and(|b| b <= end - start),
            "卷信息已改变，请重新打开镜像",
        )?;
        let b = get(r, start, ss as usize)?;
        let (pos, wide) = field(&b, &p.fs, ss)?;
        Ok(if wide {
            u64le(&b, pos)
        } else {
            u64::from(u32le(&b, pos))
        })
    }

    /// Replace the complete filesystem serial, retaining every other BPB field.
    /// NTFS accepts all 64 bits. Narrow formats reject overflow.
    pub fn set_serial(
        &self,
        rw: &mut (impl Read + Write + Seek),
        number: u32,
        value: u64,
    ) -> Result<()> {
        let (p, start, len) = self.writable(number)?;
        self.volume_serial(rw, number)?;
        let ss = self.sector_size;
        let s = u64::from(ss);
        let mut region = Region::new(&mut *rw, start, len);
        let boot = get(&mut region, 0, ss as usize)?;
        let (pos, wide) = field(&boot, &p.fs, ss)?;
        ensure(
            wide || value <= u64::from(u32::MAX),
            "FAT 与 exFAT 卷序列号最多 32 位",
        )?;
        let bytes = value.to_le_bytes();
        match p.fs.as_str() {
            "NTFS" => {
                let mut dev = NtDisk { region, bytes: len };
                crate::ntfs::check_edit(&mut dev, ss)?;
                let mirror = u64le(&boot, 40) * s;
                put(&mut dev.region, mirror + pos as u64, &bytes)?;
                put(&mut dev.region, pos as u64, &bytes)?;
                crate::ntfs::check_edit(&mut dev, ss)?;
            }
            "exFAT" => {
                let (mut first, mut second) = crate::exresize::boot_pair(&mut region, len, ss)?;
                for (base, area) in [(12 * s, &mut second), (0, &mut first)] {
                    let (body, tail) = area.split_at_mut((11 * s) as usize);
                    w32(body, pos, value as u32);
                    let crc = exfat_checksum(body);
                    for word in tail.as_chunks_mut::<4>().0 {
                        w32(word, 0, crc)
                    }
                    put(&mut region, base, area)?;
                }
                crate::exresize::boot_pair(&mut region, len, ss)?;
            }
            _ => {
                if p.fs == "FAT32" {
                    let copy = u16le(&boot, 50);
                    if !matches!(copy, 0 | 0xffff) {
                        ensure(copy < u16le(&boot, 14), "FAT32 引导备份指向保留区外")?;
                        let off = u64::from(copy) * s;
                        let mirror = get(&mut region, off, ss as usize)?;
                        ensure(
                            mirror[..pos + 4] == boot[..pos + 4] && u16le(&mirror, 510) == 0xaa55,
                            "FAT32 引导备份不一致",
                        )?;
                        put(&mut region, off + pos as u64, &bytes[..4])?;
                        ensure(
                            get(&mut region, off + pos as u64, 4)? == bytes[..4],
                            "FAT32 引导备份写回校验失败",
                        )?;
                    }
                }
                put(&mut region, pos as u64, &bytes[..4])?;
            }
        }
        rw.flush()?;
        ensure(
            self.volume_serial(rw, number)? == value,
            "卷序列号写回校验失败",
        )
    }
}
