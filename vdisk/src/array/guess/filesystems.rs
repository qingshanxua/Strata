//! Score independent, bounded on-disk consistency signals. The probes neither
//! mount filesystems nor follow paths. Avoid awarding points for all-zero copies.
use super::*;

fn boot(b: &Sector) -> bool {
    b[510..] == [0x55, 0xaa]
}
fn valid_gpt(h: &Sector, lba: u64) -> bool {
    let n = le32(h, 12) as usize;
    if &h[..8] != b"EFI PART" || !(92..=512).contains(&n) || le64(h, 24) != lba || zeros(&h[56..72])
    {
        return false;
    }
    let mut copy = *h;
    p32(&mut copy, 16, 0);
    crc32fast::hash(&copy[..n]) == le32(h, 16)
}
fn gpt_table(v: &mut View<'_, '_>, h: &Sector) -> io::Result<Vec<u8>> {
    let step = le32(h, 84) as usize;
    let count = le32(h, 80) as usize;
    let lba = le64(h, 72);
    if !(128..=512).contains(&step) || count == 0 || count > 65536 / step || lba >= v.len / v.bps {
        return Ok(vec![]);
    }
    let table = v.region(lba * v.bps, step * count)?;
    if table.len() != step * count || crc32fast::hash(&table) != le32(h, 88) {
        return Ok(vec![]);
    }
    Ok(table)
}
pub(super) fn score(v: &mut View<'_, '_>, e: &mut Evidence) -> io::Result<()> {
    let b = v.sector(0)?;
    let mut areas = Vec::new();
    let h = v.sector(v.bps)?;
    let sectors = v.len / v.bps;
    if valid_gpt(&h, 1) {
        e.add(9, "GPT 主头 CRC");
        let table = gpt_table(v, &h)?;
        if !table.is_empty() {
            e.add(14, "GPT 主表 CRC");
            for row in table.chunks_exact(le32(&h, 84) as usize) {
                if zeros(&row[..16]) {
                    continue;
                }
                let (first, last) = (le64(row, 32), le64(row, 40));
                if first > 1 && first <= last && last < sectors {
                    areas.push((first * v.bps, (last + 1 - first) * v.bps));
                    if areas.len() == 4 {
                        break;
                    }
                }
            }
        }
        let last = le64(&h, 32);
        if last > 1 && last < sectors {
            let mirror = v.sector(last * v.bps)?;
            if valid_gpt(&mirror, last) && le64(&mirror, 32) == 1 && h[56..72] == mirror[56..72] {
                e.add(10, "GPT 备份头及磁盘标识");
                if !table.is_empty() && gpt_table(v, &mirror)? == table {
                    e.add(14, "GPT 双表一致")
                }
            }
        }
    } else if boot(&b) {
        for row in b[446..510].chunks_exact(16) {
            let start = u64::from(le32(row, 8));
            let count = u64::from(le32(row, 12));
            if matches!(row[0], 0 | 0x80)
                && !matches!(row[4], 0 | 0xee | 5 | 15 | 0x85)
                && start > 0
                && count > 0
                && start + count <= sectors
            {
                areas.push((start * v.bps, count * v.bps));
            }
        }
        if !areas.is_empty() {
            e.add(3, "MBR 分区边界")
        }
    }
    areas.push((0, v.len));
    for (base, len) in areas {
        probe(v, e, base, len)?
    }
    Ok(())
}

fn probe(v: &mut View<'_, '_>, e: &mut Evidence, base: u64, len: u64) -> io::Result<()> {
    if len < 2048 {
        return Ok(());
    }
    let b = v.sector(base)?;
    if boot(&b) {
        if &b[3..11] == b"NTFS    " {
            return ntfs(v, e, base, len, &b);
        }
        if &b[3..11] == b"EXFAT   " {
            return exfat(v, e, base, len, &b);
        }
        if &b[82..90] == b"FAT32   " || matches!(&b[54..62], b"FAT16   " | b"FAT12   ") {
            return fat(v, e, base, len, &b);
        }
    }
    if &b[3..11] == b"ReFS\0\0\0\0" && &b[16..20] == b"FSRS" && le16(&b, 20) == 512 {
        let sum = b
            .iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 22 | 23))
            .fold(0u16, |acc, (_, x)| acc.rotate_right(1).wrapping_add(*x as u16));
        if le16(&b, 22) == sum && b[40] == 3 {
            e.add(12, format!("ReFS 3.{} 卷头校验和", b[41]));
            return Ok(());
        }
    }
    if &b[32..36] == b"NXSB" {
        let bs = u64::from(le32(&b, 36));
        let blocks = le64(&b, 40);
        if bs.is_power_of_two()
            && (4096..=65536).contains(&bs)
            && blocks > 0
            && blocks <= len / bs
            && !zeros(&b[72..88])
        {
            e.add(10, "APFS 容器头 (NXSB)");
            return Ok(());
        }
    }
    if &b[..4] == b"XFSB" {
        let bs = u64::from(be32(&b, 4));
        let blocks = u64::from(be32(&b, 84));
        let groups = u64::from(be32(&b, 88));
        if (512..=65536).contains(&bs)
            && bs.is_power_of_two()
            && blocks > 0
            && groups > 0
            && !zeros(&b[32..48])
            && be64(&b, 8) > 0
            && be64(&b, 8) <= len / bs
        {
            e.add(8, "XFS 超级块");
            let mut found = 0;
            for i in 1..groups.min(9) {
                let at = i * blocks * bs;
                if at + 512 > len {
                    break;
                }
                let next = v.sector(base + at)?;
                if next[..16] == b[..16] && next[32..48] == b[32..48] {
                    found += 1
                }
            }
            if found > 0 {
                e.add(found * 5, format!("XFS 分配组标识 {found} 处"))
            }
            return Ok(());
        }
    }
    let label = v.sector(base + 512)?;
    if label.starts_with(b"LABELONE") && &label[24..32] == b"LVM2 001" && le64(&label, 8) == 1 {
        let mut h = crc32fast::Hasher::new_with_initial(!0xf597a6cfu32);
        h.update(&label[20..]);
        if !h.finalize() == le32(&label, 16) {
            e.add(9, "LVM2 标签 CRC")
        }
    }
    let s = v.sector(base + 1024)?;
    if matches!(&s[..2], b"H+" | b"HX") && matches!(be16(&s, 2), 4 | 5) {
        let bs = u64::from(be32(&s, 40));
        let blocks = u64::from(be32(&s, 44));
        if bs.is_power_of_two() && (512..=1 << 24).contains(&bs) && blocks > 0 && blocks <= len / bs {
            e.add(8, if &s[..2] == b"HX" { "HFSX 卷头" } else { "HFS+ 卷头" });
            let vol_len = blocks * bs;
            if vol_len >= 2048 && vol_len <= len {
                let alt = v.sector(base + vol_len - 1024)?;
                if alt[..4] == s[..4] && alt[40..48] == s[40..48] {
                    e.add(10, "HFS+ 备用卷头匹配");
                }
            }
        }
    }
    let log = le32(&s, 24);
    if le16(&s, 56) == 0xef53
        && log <= 6
        && le32(&s, 32) > 0
        && le32(&s, 4) > 0
        && !zeros(&s[104..120])
    {
        let size = 1024u64 << log;
        let first = u64::from(le32(&s, 20));
        let group = u64::from(le32(&s, 32));
        if first > 1 || u64::from(le32(&s, 4)) > len / size {
            return Ok(());
        }
        e.add(8, "ext 超级块");
        let mut count = 0;
        for i in [1, 3, 5, 7, 9, 25, 27, 49] {
            let at = (first + group * i) * size;
            if at + 512 > len {
                break;
            }
            let backup = v.sector(base + at)?;
            if le16(&backup, 56) == 0xef53
                && backup[104..120] == s[104..120]
                && u64::from(le16(&backup, 90)) == i
            {
                count += 1
            }
        }
        if count > 0 {
            e.add(count * 6, format!("ext 备份超级块 {count} 处"))
        }
    }
    if len >= 64 * KIB + 4096 {
        let sb = v.sector(base + 64 * KIB)?;
        if &sb[64..72] == b"_BHRfS_M" && le64(&sb, 48) == 64 * KIB && !zeros(&sb[32..48]) {
            e.add(8, "Btrfs 超级块");
            if len >= 64 * MIB + 4096 {
                let second = v.sector(base + 64 * MIB)?;
                if second[64..72] == sb[64..72]
                    && le64(&second, 48) == 64 * MIB
                    && second[32..48] == sb[32..48]
                {
                    e.add(10, "Btrfs 备份标识")
                }
            }
        }
    }
    Ok(())
}

fn ntfs(v: &mut View<'_, '_>, e: &mut Evidence, base: u64, len: u64, b: &Sector) -> io::Result<()> {
    let bps = u64::from(le16(b, 11));
    let sectors = le64(b, 40);
    let cluster = u64::from(b[13]) * bps;
    if !matches!(bps, 512 | 1024 | 2048 | 4096)
        || !cluster.is_power_of_two()
        || sectors < 16
        || sectors >= len / bps
    {
        return Ok(());
    }
    let n = match b[64] as i8 {
        -12..=-9 => 1u64 << (-(b[64] as i8)),
        1..=8 => u64::from(b[64]) * cluster,
        _ => return Ok(()),
    };
    if !(512..=4096).contains(&n) || !n.is_power_of_two() {
        return Ok(());
    }
    e.add(8, "NTFS 引导参数");
    if v.sector(base + sectors * bps)? == *b {
        e.add(9, "NTFS 备份引导扇区")
    }
    let mut found = 0;
    for (idx, field) in [48, 56].into_iter().enumerate() {
        let lcn = le64(b, field);
        if lcn == 0 || lcn >= len / cluster {
            continue;
        }
        let start = lcn * cluster;
        for record in [
            0, 1, 2, 3, 4, 7, 8, 11, 15, 16, 24, 31, 32, 47, 63, 64, 95, 127, 128, 255, 256, 511,
            512, 1023, 2048, 4096,
        ] {
            if idx == 1 && record >= 4 {
                break;
            }
            if (record + 1) * n > len - start {
                break;
            }
            let at = base + start + record * n;
            let first = v.sector(at)?;
            if &first[..4] != b"FILE"
                || u64::from(le32(&first, 28)) != n
                || u64::from(le32(&first, 44)) != record
            {
                continue;
            }
            let fix = le16(&first, 4) as usize;
            let count = u64::from(le16(&first, 6));
            if !(40..=510).contains(&fix)
                || count < 2
                || count != n / 512 + 1
                || first[fix..fix + 2] != first[510..]
            {
                continue;
            }
            if n > 512 && v.sector(at + n - 512)?[510..] != first[fix..fix + 2] {
                continue;
            }
            found += 1;
        }
    }
    if found > 0 {
        e.add(
            found * 3,
            format!("NTFS 连续 MFT 记录编号和修复序列 {found} 处"),
        )
    }
    Ok(())
}

fn fat(v: &mut View<'_, '_>, e: &mut Evidence, base: u64, len: u64, b: &Sector) -> io::Result<()> {
    let bps = u64::from(le16(b, 11));
    let first = u64::from(le16(b, 14));
    let size = if le16(b, 22) != 0 {
        u64::from(le16(b, 22))
    } else {
        u64::from(le32(b, 36))
    };
    if !matches!(bps, 512 | 1024 | 2048 | 4096)
        || !b[13].is_power_of_two()
        || !matches!(b[16], 1 | 2)
        || first == 0
        || size == 0
        || first + size * u64::from(b[16]) > len / bps
    {
        return Ok(());
    }
    e.add(8, "FAT 引导参数");
    if &b[82..90] == b"FAT32   " {
        let mirror = u64::from(le16(b, 50));
        if mirror > 0 && mirror < first && v.sector(base + mirror * bps)? == *b {
            e.add(8, "FAT32 备份引导扇区")
        }
        let info = u64::from(le16(b, 48));
        if info > 0 && info < first {
            let page = v.sector(base + info * bps)?;
            if &page[..4] == b"RRaA" && &page[484..488] == b"rrAa" && boot(&page) {
                e.add(5, "FAT32 FSInfo")
            }
        }
    }
    if b[16] == 2 {
        let mut good = 0;
        for i in [0, 1, 3, 7, 15, 31, 63, 127, 255, 511, 1023, 2047] {
            if i >= size {
                break;
            }
            let page = v.sector(base + (first + i) * bps)?;
            if !zeros(&page)
                && page.iter().any(|&v| v != page[0])
                && page == v.sector(base + (first + size + i) * bps)?
            {
                good += 1
            }
        }
        if good > 0 {
            e.add(good * 3, format!("FAT 双表相同的非空样本 {good} 处"))
        }
    }
    Ok(())
}

fn exfat(
    v: &mut View<'_, '_>,
    e: &mut Evidence,
    base: u64,
    len: u64,
    b: &Sector,
) -> io::Result<()> {
    if !(9..=12).contains(&b[108]) || b[109] > 25 - b[108] || !matches!(b[110], 1 | 2) {
        return Ok(());
    }
    let bps = 1u64 << b[108];
    if le64(b, 72) > len / bps || le64(b, 72) < 24 {
        return Ok(());
    }
    e.add(8, "exFAT 引导参数");
    if v.sector(base + 12 * bps)? == *b {
        e.add(7, "exFAT 备份引导扇区")
    }
    let data = v.region(base, (bps * 12) as usize)?;
    if data.len() == (bps * 12) as usize {
        let (bytes, sum) = data.split_at((bps * 11) as usize);
        let mut crc = 0u32;
        for (i, &byte) in bytes.iter().enumerate() {
            if !matches!(i, 106 | 107 | 112) {
                crc = crc.rotate_right(1).wrapping_add(u32::from(byte))
            }
        }
        if sum.chunks_exact(4).all(|word| le32(word, 0) == crc) {
            e.add(12, "exFAT 主引导区校验和")
        }
    }
    Ok(())
}
