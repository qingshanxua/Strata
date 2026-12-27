//! Tests against the independent Windows Server LDM fixture set in libldm.
use std::{
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};
use vdisk::{ldm_simple_ranges, ldm_volumes, open_ldm, Disk, Format};

fn group(version: u32) -> io::Result<Vec<Disk>> {
    let folder = PathBuf::from(std::env::var_os("VDISK_LDM_FIXTURES").expect("LDM fixture folder"));
    let mut all = Vec::new();
    for (what, count) in [
        ("simple", usize::from(version == 2003)),
        ("mirrored", 2),
        ("raid5", 3),
        ("spanned", 2),
        ("striped", 2),
    ] {
        for i in 1..=count {
            all.push(Disk::open(
                folder.join(format!("ldm-{version}r2-{what}-{i}.img")),
            )?)
        }
    }
    Ok(all)
}

#[test]
#[ignore = "requires optional independent Windows LDM images"]
fn windows_volumes() -> io::Result<()> {
    for (version, count) in [(2003, 6), (2008, 5)] {
        let mut disks = group(version)?;
        let info = ldm_volumes(&mut disks)?;
        println!("{info:#?}");
        assert_eq!(info.len(), count);
        for v in info {
            assert!(v.available, "{} {}", v.name, v.detail);
            let mut img = open_ldm(group(version)?, &v.name)?;
            assert_eq!(img.format(), Format::Ldm);
            let mut data = [0; 512];
            img.read_exact(&mut data)?;
            println!("{} {} bytes {:?}", v.name, v.len, &data[..16]);
            assert_eq!(&data[3..11], b"NTFS    ");
            let sectors = u64::from_le_bytes(data[40..48].try_into().unwrap());
            assert_eq!((sectors + 1) * 512, v.len);
            let mut backup = [0; 512];
            img.seek(SeekFrom::End(-512))?;
            img.read_exact(&mut backup)?;
            assert_eq!(data, backup);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires optional independent Windows LDM images"]
fn windows_simple_and_non_simple() -> io::Result<()> {
    let mut disks = group(2003)?;
    let v = ldm_simple_ranges(&mut disks[0])?;
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].disk, 0);
    assert_eq!(v[0].offset, 63 * 512);
    assert_eq!(v[0].len, 96256 * 512);
    for d in &mut disks[1..] {
        assert!(ldm_simple_ranges(d).is_err())
    }
    for d in &mut group(2008)? {
        assert!(ldm_simple_ranges(d).is_err())
    }
    Ok(())
}

fn sum(mut image: Disk) -> io::Result<(u64, u32)> {
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = image.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok((image.len(), h.finalize()))
}
#[test]
#[ignore = "requires optional independent Windows LDM images"]
fn windows_redundancy() -> io::Result<()> {
    for year in [2003, 2008] {
        let mut full = group(year)?;
        let shift = usize::from(year == 2003);
        let list = ldm_volumes(&mut full)?;
        for (label, members) in [("镜像卷", 0..2), ("RAID 5", 2..5)] {
            let v = list.iter().find(|v| v.detail.contains(label)).unwrap();
            let expected = sum(open_ldm(group(year)?, &v.name)?)?;
            for i in members {
                let mut remaining = group(year)?;
                remaining.remove(i + shift);
                remaining.reverse();
                let actual = sum(open_ldm(remaining, &v.name)?)?;
                assert_eq!(actual, expected, "{label} {year}, member {i}");
            }
        }
    }
    Ok(())
}
