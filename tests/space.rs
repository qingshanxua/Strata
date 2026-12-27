//! Synthetic bounded images only. Check every byte of occupied data, partition
//! table and trailing padding. Also check actual exports after unlink.
use anyhow::{Context, Result};
use layout::{Disk, Scheme};
use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom, Write},
};
use strata::{
    edit::{self, Edit},
    flow::Meter,
};

const MIB: u64 = 1 << 20;
fn fixture(fs: &str, mib: u64) -> Result<(Disk, File, u64)> {
    let len = (mib + 3) * MIB;
    let mut f = tempfile::tempfile()?;
    f.set_len(len)?;
    let mut d = Disk::new(len, 512, Scheme::Gpt)?;
    let n = d.add(2048, mib * 2048, layout::BASIC, "DATA")?;
    d.save(&mut f)?;
    d.format(&mut f, n, fs, "TEST", |_, _| true)?;
    d.save(&mut f)?;
    let d = layout::read(&mut f, len, 512)?;
    assert_eq!(d.partition(1)?.fs, fs);
    Ok((d, f, len))
}
fn read_all(f: &mut File) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    f.rewind()?;
    f.read_to_end(&mut buf)?;
    Ok(buf)
}
const FATS: [(&str, u64); 5] = [
    ("FAT12", 1),
    ("FAT16", 16),
    ("FAT32", 48),
    ("exFAT", 16),
    ("NTFS", 32),
];
#[test]
fn free_space_preserves_occupied_bytes_and_guards() -> Result<()> {
    let m = Meter::default();
    for (fs, mib) in FATS
        .into_iter()
        .chain([("ext2", 32), ("ext3", 32), ("ext4", 32)])
    {
        let (d, mut w, len) = fixture(fs, mib).with_context(|| format!("fixture {fs}"))?;
        if !fs.starts_with("ext") {
            d.write_file(
                &mut w,
                1,
                "/KEEP.DAT",
                &mut Cursor::new(vec![0x35; 50005]),
                50005,
                |_, _| true,
            )?;
        }
        let plan = volumes::allocation(&mut w, MIB, mib * MIB, 4, &m.stop)
            .with_context(|| format!("allocation {fs}"))?;
        assert!(plan.free_bytes > 0, "{fs}");
        let mut pos = MIB;
        let mut seen = 0;
        let mut expected = read_all(&mut w)?;
        let mut ranges = plan.ranges.clone();
        ranges.push((MIB + mib * MIB, 0));
        for (at, n) in ranges {
            let gap = at - pos;
            if gap > 0 {
                w.seek(SeekFrom::Start(pos))?;
                w.write_all(&vec![0xa9; gap as usize])?;
                expected[pos as usize..at as usize].fill(0);
                seen += gap;
            }
            pos = at + n;
        }
        assert_eq!(seen, plan.free_bytes);
        edit::run(&mut w, len, 512, &[Edit::ClearFree(1)], &m)
            .with_context(|| format!("free {fs}"))?;
        let after = read_all(&mut w)?;
        assert_eq!(after.len(), expected.len());
        assert_eq!(
            after.iter().zip(&expected).position(|(a, b)| a != b),
            None,
            "{fs}"
        );
        println!("{fs} exactly {seen} free bytes cleared and rechecked");
    }
    Ok(())
}
#[test]
fn backup_only_omits_confirmed_free_clusters() -> Result<()> {
    use strata::{
        media::Media,
        vault::{self, Level, Settings},
    };
    let m = Meter::default();
    for (fs, mib) in FATS
        .into_iter()
        .chain([("ext2", 32), ("ext3", 32), ("ext4", 32)])
    {
        let tmp = tempfile::tempdir()?;
        let raw = tmp.path().join("source.img");
        let dest = tmp.path().join("backup.sdi");
        let (disk, mut w, _) = fixture(fs, mib)?;
        if !fs.starts_with("ext") {
            disk.write_file(
                &mut w,
                1,
                "/KEEP.DAT",
                &mut Cursor::new(vec![0x57; 509121]),
                509121,
                |_, _| true,
            )?;
        }
        let plan = volumes::allocation(&mut w, MIB, mib * MIB, 1, &m.stop)?;
        let mut before = read_all(&mut w)?;
        let mut expected = vec![0; (mib * MIB) as usize];
        let mut pos = MIB;
        for (at, n) in &plan.ranges {
            before[pos as usize..*at as usize].fill(0xd9);
            let active = &before[*at as usize..(at + n) as usize];
            expected[(at - MIB) as usize..(at - MIB + n) as usize].copy_from_slice(active);
            pos = at + n;
        }
        before[pos as usize..((mib + 1) * MIB) as usize].fill(0xd9);
        std::fs::write(&raw, &before)?;
        let d = Media::image(&raw, None, None, &m)?;
        let span = d.range(Some(0))?;
        let opt = Settings {
            level: Level::Balanced,
            allocated: true,
            base: None,
        };
        let (info, omitted) = vault::create(&d, &span, &dest, &opt, &m).with_context(|| fs)?;
        assert_eq!(info.len, mib * MIB);
        assert!(omitted > 0);
        assert_eq!(omitted, plan.free_bytes);
        let mut check = vault::Archive::open(File::open(&dest)?, None, &m)?;
        let mut actual = Vec::new();
        check.read_to_end(&mut actual)?;
        assert_eq!(actual.len(), expected.len());
        assert_eq!(
            actual.iter().zip(expected).position(|(a, b)| *a != b),
            None,
            "{fs}"
        );
        drop(actual);
        assert!(std::fs::read(&raw)? == before);
        println!("{fs} verified {omitted} skipped bytes and all occupied content");
    }
    Ok(())
}

#[test]
fn erase_only_after_file_extents_are_free() -> Result<()> {
    let m = Meter::default();
    for (fs, mib) in FATS {
        let (d, mut w, len) = fixture(fs, mib)?;
        for (path, v) in [("/TARGET.BIN", 0x3b), ("/KEEP.DAT", 0xab)] {
            d.write_file(
                &mut w,
                1,
                path,
                &mut Cursor::new(vec![v; 67001]),
                67001,
                |_, _| true,
            )?;
        }
        let cat = volumes::scan(&mut w, MIB, mib * MIB, &Default::default(), &m.stop)?;
        let e = cat
            .entries
            .iter()
            .find(|v| v.name == "TARGET.BIN")
            .context(fs)?;
        let frags = e.fragments();
        assert!(!frags.is_empty());
        edit::run(
            &mut w,
            len,
            512,
            &[Edit::EraseFile(1, "/TARGET.BIN".to_string())],
            &m,
        )
        .with_context(|| format!("erase {fs}"))?;
        for frag in frags {
            let mut buf = vec![0xff; frag.len as usize];
            w.seek(SeekFrom::Start(frag.offset.unwrap()))?;
            w.read_exact(&mut buf)?;
            assert!(buf.iter().all(|&b| b == 0), "{fs}");
        }
        let cat = volumes::scan(&mut w, MIB, mib * MIB, &Default::default(), &m.stop)?;
        assert!(!cat.entries.iter().any(|v| v.name == "TARGET.BIN"));
        let mut buf = vec![];
        let e = cat
            .entries
            .iter()
            .find(|v| v.name == "KEEP.DAT")
            .context(fs)?;
        volumes::export(&mut w, e, &mut buf, &m.stop)?;
        assert!(buf.len() == 67001 && buf.iter().all(|v| *v == 0xab));
        println!("{fs} surviving file exact and released data zero");
    }
    Ok(())
}
#[test]
fn inconsistent_tables_and_inline_data_preserved() -> Result<()> {
    let m = Meter::default();
    let (_, mut w, len) = fixture("FAT16", 16)?;
    let mut boot = [0; 512];
    w.seek(SeekFrom::Start(MIB))?;
    w.read_exact(&mut boot)?;
    let val = |at| u16::from_le_bytes([boot[at], boot[at + 1]]) as u64;
    assert_eq!(boot[16], 2);
    let second = MIB + (val(14) + val(22)) * 512;
    w.seek(SeekFrom::Start(second + 400))?;
    w.write_all(&[0xf8, 0xff])?;
    let before = read_all(&mut w)?;
    assert!(edit::run(&mut w, len, 512, &[Edit::ClearFree(1)], &m).is_err());
    assert!(read_all(&mut w)? == before);
    let (d, mut w, len) = fixture("NTFS", 32)?;
    d.write_file(
        &mut w,
        1,
        "/tiny.txt",
        &mut Cursor::new(b"hello"),
        5,
        |_, _| true,
    )?;
    let before = read_all(&mut w)?;
    assert!(
        edit::run(
            &mut w,
            len,
            512,
            &[Edit::EraseFile(1, "/tiny.txt".into())],
            &m
        )
        .is_err()
    );
    assert!(read_all(&mut w)? == before);
    Ok(())
}
