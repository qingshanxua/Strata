use layout::{Disk, Scheme, read};
use std::io::Cursor;

fn pair(a: &str, b: &str, ss: u32, scheme: Scheme) -> (Disk, Cursor<Vec<u8>>) {
    let scale = 1_048_576 / u64::from(ss);
    let mib = if a == "FAT32" || b == "FAT32" {
        48
    } else if ss == 4096 {
        32
    } else if a == "FAT12" {
        1
    } else {
        16
    };
    let size = (mib * 2 + 2) << 20;
    let mut d = Disk::new(size, ss, scheme).unwrap();
    let mut f = Cursor::new(vec![0; size as usize]);
    d.add(scale, mib * scale, "", "left").unwrap();
    d.add((1 + mib) * scale, mib * scale, "", "right").unwrap();
    d.format(&mut f, 1, a, "LEFT", |_, _| true).unwrap();
    d.format(&mut f, 2, b, "RIGHT", |_, _| true).unwrap();
    d.mkdir(&mut f, 1, "/left").unwrap();
    d.mkdir(&mut f, 2, "/相册").unwrap();
    d.mkdir(&mut f, 2, "/相册/空目录").unwrap();
    d.write_file(&mut f, 1, "/same.txt", &mut &b"left"[..], 4, |_, _| true)
        .unwrap();
    d.write_file(&mut f, 2, "/same.txt", &mut &b"right"[..], 5, |_, _| true)
        .unwrap();
    d.write_file(&mut f, 2, "/empty", &mut &b""[..], 0, |_, _| true)
        .unwrap();
    let mut data = std::io::repeat(0x5D);
    d.write_file(&mut f, 2, "/相册/照片.bin", &mut data, 156745, |_, _| true)
        .unwrap();
    d.save(&mut f).unwrap();
    (read(&mut f, size, ss).unwrap(), f)
}

fn verify(rw: &mut Cursor<Vec<u8>>, d: &Disk) {
    let p = d.partition(1).unwrap();
    assert_eq!(p.label, "LEFT");
    let s = d.sector_size as usize;
    let view = Cursor::new(&rw.get_ref()[p.start as usize * s..(p.start + p.sectors) as usize * s]);
    macro_rules! check {
        ($reader:expr) => {{
            let mut r = $reader;
            assert!(r.lookup("/归档/相册/空目录".as_bytes()).unwrap().is_dir());
            assert!(r.lookup(b"/left").unwrap().is_dir());
            for (path, expected) in [
                ("/same.txt", b"left".to_vec()),
                ("/归档/same.txt", b"right".to_vec()),
                ("/归档/empty", Vec::new()),
                ("/归档/相册/照片.bin", vec![0x5d; 156745]),
            ] {
                let node = r.lookup(path.as_bytes()).unwrap();
                assert!(r.read_data(&node).unwrap() == expected, "{path}");
            }
        }};
    }
    if p.fs == "exFAT" {
        check!(ferrosys::exfat::Reader::open(view).unwrap())
    } else {
        check!(ferrosys::fat::Reader::open(view).unwrap())
    }
}

struct TestVolume<'a>(&'a mut [u8]);
impl fs_ntfs::block_io::BlockIo for TestVolume<'_> {
    fn read_exact_at(&mut self, p: u64, b: &mut [u8]) -> Result<(), String> {
        b.copy_from_slice(&self.0[p as usize..p as usize + b.len()]);
        Ok(())
    }
    fn write_all_at(&mut self, p: u64, b: &[u8]) -> Result<(), String> {
        self.0[p as usize..p as usize + b.len()].copy_from_slice(b);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn can_sync(&self) -> bool {
        false
    }
}
#[test]
fn ntfs_refuses_links_streams_and_system_trees_before_mutating() {
    use fs_ntfs::write as w;
    for kind in 0..4 {
        let (mut d, mut rw) = pair("NTFS", "NTFS", 512, Scheme::Gpt);
        let right = d.partition(2).unwrap();
        let start = (right.start * 512) as usize;
        let end = start + (right.sectors * 512) as usize;
        let mut io = TestVolume(&mut rw.get_mut()[start..end]);
        match kind {
            0 => {
                w::write_named_stream_resident_io(&mut io, "/same.txt", "second", b"preserve this")
                    .unwrap()
            }
            1 => w::link_io(&mut io, "/same.txt", "/", "linked.txt").unwrap(),
            2 => {
                w::mkdir_io(&mut io, "/", "Windows").unwrap();
            }
            _ => {}
        }
        let before = crc32fast::hash(rw.get_ref());
        assert!(
            d.merge(
                &mut rw,
                1,
                2,
                if kind == 3 { "left" } else { "Archive" },
                |_, _| true
            )
            .is_err()
        );
        assert_eq!(d.partitions.len(), 2);
        assert_eq!(before, crc32fast::hash(rw.get_ref()));
    }
}

#[test]
fn preserve_both_trees_in_nested_unicode_directory() {
    for (a, b, ss, scheme) in [
        ("FAT16", "FAT16", 512, Scheme::Gpt),
        ("FAT12", "FAT12", 512, Scheme::Mbr),
        ("FAT32", "FAT32", 512, Scheme::Gpt),
        ("exFAT", "exFAT", 512, Scheme::Gpt),
        ("exFAT", "FAT16", 4096, Scheme::Gpt),
        ("FAT16", "exFAT", 512, Scheme::Mbr),
    ] {
        let (mut d, mut rw) = pair(a, b, ss, scheme);
        let last = d.partition(2).unwrap().end();
        let mut prior = 0;
        let result = d.merge(&mut rw, 1, 2, "归档", |i, n| {
            assert!(i >= prior && i <= n, "{i} after {prior}");
            prior = i;
            true
        });
        assert!(result.is_ok(), "merge {a} {b} {ss}: {result:?}");
        d.save(&mut rw).unwrap();
        let reread = read(&mut rw, d.size, ss).unwrap();
        assert!(reread.issues.is_empty(), "{:?}", reread.issues);
        assert_eq!(reread.partitions.len(), 1);
        assert_eq!(reread.partition(1).unwrap().end(), last);
        verify(&mut rw, &reread);
    }
}

#[test]
fn migrated_dos_flags_and_timestamps_survive_across_formats() {
    for target in ["FAT16", "exFAT"] {
        let (mut d, mut rw) = pair(target, "FAT16", 512, Scheme::Gpt);
        let start = d.partition(2).unwrap().start as usize * 512;
        let v = &mut rw.get_mut()[start..];
        let le = |i| u16::from_le_bytes([v[i], v[i + 1]]) as usize;
        let root = (le(14) + v[16] as usize * le(22)) * 512;
        let entries = le(17);
        let record = v[root..root + entries * 32]
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .find(|e| &e[..11] == b"SAME    TXT")
            .unwrap();
        record[11] |= 7;
        let date = ((2024u16 - 1980) << 9) | (3 << 5) | 7;
        let time = (13u16 << 11) | (23 << 5) | 7;
        record[13] = 91;
        for i in [16, 18, 24] {
            record[i..i + 2].copy_from_slice(&date.to_le_bytes())
        }
        for i in [14, 22] {
            record[i..i + 2].copy_from_slice(&time.to_le_bytes())
        }
        d.merge(&mut rw, 1, 2, "Copy", |_, _| true).unwrap();
        let p = d.partition(1).unwrap();
        let view = Cursor::new(&rw.get_ref()[p.start as usize * 512..(p.end() + 1) as usize * 512]);
        let (flags, t) = if target == "exFAT" {
            let n = ferrosys::exfat::Reader::open(view)
                .unwrap()
                .lookup(b"/Copy/same.txt")
                .unwrap();
            (n.attributes.bits() as u8, n.times.unwrap().create)
        } else {
            let n = ferrosys::fat::Reader::open(view)
                .unwrap()
                .lookup(b"/Copy/same.txt")
                .unwrap();
            (n.attributes.bits(), n.times.unwrap().create.unwrap())
        };
        assert_eq!(flags & 7, 7);
        assert_eq!(t.nanos, 910_000_000);
        let day = t.civil();
        assert_eq!(
            (
                day.year, day.month, day.day, day.hour, day.minute, day.second
            ),
            (2024, 3, 7, 13, 23, 14)
        );
    }
}

#[test]
fn preflight_collision_cancellation_and_separate_scratch() {
    let (mut d, mut rw) = pair("FAT16", "FAT16", 512, Scheme::Gpt);
    let before = crc32fast::hash(rw.get_ref());
    for name in ["LEFT", "same.txt", "../x", "/", "x/y"] {
        assert!(d.merge(&mut rw, 1, 2, name, |_, _| true).is_err(), "{name}");
    }
    assert!(d.merge(&mut rw, 2, 1, "归档", |_, _| true).is_err());
    assert!(d.merge(&mut rw, 1, 2, "归档", |i, n| i < n / 5).is_err());
    let mut used = Cursor::new(vec![1, 2]);
    assert!(
        d.merge_with_scratch(&mut rw, 1, 2, "归档", &mut used, |_, _| true)
            .is_err()
    );
    assert_eq!(used.into_inner(), vec![1, 2]);
    assert_eq!(before, crc32fast::hash(rw.get_ref()));
    assert_eq!(d.partitions.len(), 2);
    let mut scratch = Cursor::new(Vec::new());
    d.merge_with_scratch(&mut rw, 1, 2, "归档", &mut scratch, |_, _| true)
        .unwrap();
    assert_eq!(scratch.get_ref().len(), 156750);
    verify(&mut rw, &d)
}

#[test]
fn ntfs_pairs_migrate_unicode_streams_and_keep_both_trees() {
    for (ss, scheme) in [(512, Scheme::Gpt), (512, Scheme::Mbr)] {
        let (mut d, mut rw) = pair("NTFS", "NTFS", ss, scheme);
        let size = rw.get_ref().len() as u64;
        let mut stage = Cursor::new(Vec::new());
        d.merge_with_scratch(&mut rw, 1, 2, "归档", &mut stage, |_, _| true)
            .unwrap();
        d.save(&mut rw).unwrap();
        assert_eq!(stage.get_ref().len(), 156750);
        let merged = read(&mut rw, size, ss).unwrap();
        assert_eq!(merged.partitions.len(), 1);
        let p = merged.partition(1).unwrap();
        assert_eq!(p.fs, "NTFS");
        assert_eq!(p.label, "LEFT");
        assert_eq!(p.sectors * u64::from(ss), size - (2 << 20));
    }
}
