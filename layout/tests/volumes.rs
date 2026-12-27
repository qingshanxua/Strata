use layout::*;
use std::io::Cursor;

fn fixture(size_mib: u64, ss: u32, fs: &str, label: &str) -> (Disk, Cursor<Vec<u8>>) {
    let size = (size_mib + 2) << 20;
    let s = u64::from(ss);
    let mut d = Disk::new(size, ss, Scheme::Gpt).unwrap();
    d.add((1 << 20) / s, size_mib * (1 << 20) / s, "", "Root")
        .unwrap();
    let mut f = Cursor::new(vec![0; size as usize]);
    f.get_mut()[..1 << 20].fill(0x55);
    f.get_mut()[(size as usize - (1 << 20))..].fill(0x43);
    let err = d.format(&mut f, 1, fs, label, |a, b| a <= b);
    assert!(err.is_ok(), "format {fs}, ss {ss}, error {err:?}");
    assert!(f.get_ref()[..1 << 20].iter().all(|&x| x == 0x55));
    assert!(
        f.get_ref()[(size as usize - (1 << 20))..]
            .iter()
            .all(|&x| x == 0x43)
    );
    d.save(&mut f).unwrap();
    let d = read(&mut f, size, ss).unwrap();
    let p = d.partition(1).unwrap();
    assert!(p.fs.eq_ignore_ascii_case(fs), "{p:?} != {fs}");
    assert_eq!(p.label, label, "{p:?}");
    assert!(d.issues.is_empty(), "{:?}", d.issues);
    (d, f)
}

#[test]
fn format_fat_families_and_labels() {
    for (fs, mib, ss) in [
        ("FAT12", 1, 512),
        ("FAT16", 16, 512),
        ("FAT32", 48, 512),
        ("FAT16", 32, 4096),
        ("exFAT", 8, 512),
        ("exFAT", 8, 4096),
        ("NTFS", 32, 512),
    ] {
        let (mut d, mut f) = fixture(mib, ss, fs, "START");
        let name = if fs.starts_with("FAT") {
            "FINISH"
        } else {
            "数据卷"
        };
        d.set_label(&mut f, 1, name)
            .unwrap_or_else(|e| panic!("label {fs}: {e}"));
        assert_eq!(read(&mut f, d.size, ss).unwrap().partitions[0].label, name);
        d.set_label(&mut f, 1, "").unwrap();
        assert_eq!(read(&mut f, d.size, ss).unwrap().partitions[0].label, "");
    }
}

#[test]
fn ntfs_moves_tail_into_holes_after_preflight() {
    let (mut d, mut f) = fixture(40, 512, "NTFS", "TAIL");
    d.write_file(
        &mut f,
        1,
        "/free.dat",
        &mut std::io::repeat(0x88),
        20 << 20,
        |_, _| true,
    )
    .unwrap();
    let raw = (0..(3 * 1024 * 1024 + 97))
        .map(|j: usize| ((j ^ j.rotate_left(13) ^ (j >> 16)) % 251) as u8)
        .collect::<Vec<_>>();
    d.write_file(
        &mut f,
        1,
        "/test.bin",
        &mut &raw[..],
        raw.len() as u64,
        |_, _| true,
    )
    .unwrap();
    d.save(&mut f).unwrap();
    let before = crc32fast::hash(f.get_ref());
    assert!(d.resize(&mut f, 1, 16 * 2048, |_, _| true).is_err());
    assert_eq!(before, crc32fast::hash(f.get_ref()));
    d.delete(&mut f, 1, "/free.dat").unwrap();
    let before = crc32fast::hash(f.get_ref());
    assert!(d.resize(&mut f, 1, 16 * 2048, |x, t| x < t / 2).is_err());
    assert_eq!(before, crc32fast::hash(f.get_ref()));
    d.resize(&mut f, 1, 16 * 2048, |_, _| true).unwrap();
    d.save(&mut f).unwrap();
    let after = read(&mut f, d.size, 512).unwrap();
    let a = after.partition(1).unwrap();
    assert_eq!(a.sectors, 16 * 2048);
    struct Source<'a>(&'a [u8]);
    impl fs_ntfs::block_io::BlockIo for Source<'_> {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn can_sync(&self) -> bool {
            false
        }
        fn write_all_at(&mut self, _: u64, _: &[u8]) -> Result<(), String> {
            panic!("read-only")
        }
        fn read_exact_at(&mut self, off: u64, out: &mut [u8]) -> Result<(), String> {
            out.copy_from_slice(&self.0[off as usize..off as usize + out.len()]);
            Ok(())
        }
    }
    let mut src = Source(&f.get_ref()[1 << 20..17 << 20]);
    let id = fs_ntfs::read::resolve_path(&mut src, "/test.bin").unwrap();
    let bytes = fs_ntfs::read::read_attribute_range(
        &mut src,
        id,
        fs_ntfs::attr_io::AttrType::Data,
        None,
        0,
        raw.len(),
    )
    .unwrap();
    assert_eq!(bytes.len(), raw.len());
    assert!(bytes == raw);
}

#[test]
fn serial_fields_and_backup_checksums_roundtrip() {
    for (fs, mib, ss) in [
        ("FAT12", 1, 512),
        ("FAT16", 16, 512),
        ("FAT32", 48, 512),
        ("exFAT", 16, 512),
        ("exFAT", 16, 4096),
        ("NTFS", 32, 512),
    ] {
        let (d, mut f) = fixture(mib, ss, fs, "SERIAL");
        let before = crc32fast::hash(f.get_ref());
        let serial = if fs == "NTFS" {
            0x13579BDF2468ACE1
        } else {
            assert!(d.set_serial(&mut f, 1, 1 << 32).is_err());
            assert_eq!(crc32fast::hash(f.get_ref()), before);
            0x2468ACE1
        };
        d.set_serial(&mut f, 1, serial).unwrap();
        assert_eq!(d.volume_serial(&mut f, 1).unwrap(), serial);
        let after = read(&mut f, d.size, ss).unwrap();
        assert_eq!(after.partition(1).unwrap().label, "SERIAL");
        assert_eq!(after.volume_serial(&mut f, 1).unwrap(), serial);
    }
}

#[test]
fn format_linux_families_and_labels() {
    for fs in ["ext2", "ext3", "ext4", "Btrfs"] {
        let (mut d, mut f) = fixture(if fs == "Btrfs" { 128 } else { 32 }, 512, fs, "缓冲区");
        if fs != "Btrfs" {
            d.set_label(&mut f, 1, "恢复").unwrap();
            assert_eq!(
                read(&mut f, d.size, 512).unwrap().partitions[0].label,
                "恢复"
            );
        }
    }
}

#[test]
fn write_rename_delete_fat_ntfs_exfat() {
    for (fs, mib) in [
        ("FAT12", 1),
        ("FAT16", 16),
        ("FAT32", 48),
        ("exFAT", 16),
        ("NTFS", 32),
    ] {
        let (d, mut f) = fixture(mib, 512, fs, "DATA");
        let check = |result: std::io::Result<()>| {
            result.unwrap_or_else(|e| panic!("write {fs} failed: {e}"))
        };
        check(d.mkdir(&mut f, 1, "/相册"));
        assert!(d.mkdir(&mut f, 1, "/相册").is_err(), "{fs} duplicate dir");
        let content = vec![0x6e; 78624];
        let len = content.len() as u64;
        check(d.write_file(
            &mut f,
            1,
            "/相册/中文文件.txt",
            &mut &content[..],
            len,
            |_, _| true,
        ));
        assert!(
            d.write_file(
                &mut f,
                1,
                "/相册/中文文件.txt",
                &mut &b"x"[..],
                1,
                |_, _| true
            )
            .is_err(),
            "{fs} duplicate not rejected"
        );
        assert!(
            d.delete(&mut f, 1, "/相册").is_err(),
            "{fs} deleted nonempty folder"
        );
        check(d.rename(&mut f, 1, "/相册/中文文件.txt", "/相册/一号.txt"));
        check(d.delete(&mut f, 1, "/相册/一号.txt"));
        check(d.delete(&mut f, 1, "/相册"));
        assert!(d.delete(&mut f, 1, "/").is_err());
        assert!(d.mkdir(&mut f, 1, "dir/../escape").is_err());
        d.save(&mut f).unwrap();
        let reread = read(&mut f, d.size, 512).unwrap();
        assert_eq!(reread.partitions[0].label, "DATA");
    }
}

#[test]
fn scanning_and_recovery_uses_volume_length() {
    for (fs, mib, ss) in [
        ("FAT12", 1, 512),
        ("FAT16", 16, 512),
        ("FAT32", 48, 512),
        ("exFAT", 16, 4096),
        ("NTFS", 24, 512),
        ("ext4", 32, 512),
    ] {
        let (mut d, mut f) = fixture(mib, ss, fs, "DATA");
        let p = d.partitions[0].clone();
        d.remove(1).unwrap();
        d.save(&mut f).unwrap();
        for step in [1, 1_048_576 / u64::from(ss)] {
            let found = scan(&mut f, d.size, ss, 0, 0, step, |a, b| a <= b).unwrap();
            assert_eq!(found.len(), 1, "{fs} duplicates {found:?}");
            assert_eq!(found[0].start, p.start);
            assert_eq!(found[0].sectors, p.fs_bytes.unwrap() / u64::from(ss));
            assert_eq!(found[0].fs, fs);
            assert_eq!(found[0].label, "DATA");
            let mut draft = d.clone();
            draft.recover(&found[0]).unwrap();
            assert!(draft.recover(&found[0]).is_err());
            draft.save(&mut f).unwrap();
            assert_eq!(read(&mut f, d.size, ss).unwrap().partitions[0].fs, fs);
            d.save(&mut f).unwrap();
        }
    }
}

#[test]
fn resize_fat_preserves_content_and_guards_shrink() {
    for (fs, mib) in [("FAT16", 16u64), ("FAT32", 48)] {
        let (mut d, mut f) = fixture(mib, 512, fs, "DATA");
        let bytes: Vec<_> = (0usize..234567).map(|i| ((i * i) % 251) as u8).collect();
        d.write_file(
            &mut f,
            1,
            "test.bin",
            &mut &bytes[..],
            bytes.len() as u64,
            |_, _| true,
        )
        .unwrap();
        let original = d.partitions[0].sectors;
        for new_len in [original + 1024, original] {
            d.resize(&mut f, 1, new_len, |a, b| a <= b).unwrap();
            d.save(&mut f).unwrap();
            let d = read(&mut f, d.size, 512).unwrap();
            let p = &d.partitions[0];
            assert_eq!(p.fs_bytes, Some(new_len * 512));
            let start = p.start as usize * 512;
            let v = Cursor::new(f.get_ref()[start..start + (p.sectors * 512) as usize].to_vec());
            let vol = fatfs::FileSystem::new(v, fatfs::FsOptions::new()).unwrap();
            let mut data = Vec::new();
            std::io::Read::read_to_end(
                &mut vol.root_dir().open_file("test.bin").unwrap(),
                &mut data,
            )
            .unwrap();
            assert!(data == bytes);
        }
        assert!(d.resize(&mut f, 1, 512, |_, _| true).is_err());
        assert!(d.resize(&mut f, 1, original * 3, |_, _| true).is_err());
    }
}

#[test]
fn damaged_mirrors_and_occupied_tails_abort_before_resize_writes() {
    for fs in ["exFAT", "NTFS"] {
        let (mut d, mut f) = fixture(32, 512, fs, "TEST");
        let mirror = if fs == "NTFS" {
            (33 << 20) - 512
        } else {
            (1 << 20) + 12 * 512
        };
        f.get_mut()[mirror + 100] ^= 1;
        let before = crc32fast::hash(f.get_ref());
        assert!(d.resize(&mut f, 1, 30 * 2048, |_, _| true).is_err());
        assert!(d.move_partition(&mut f, 1, 1024, |_, _| true).is_err());
        assert_eq!(crc32fast::hash(f.get_ref()), before);
    }
    for fs in ["FAT16", "exFAT"] {
        let (mut d, mut f) = fixture(16, 512, fs, "DATA");
        let mut data = std::io::repeat(0x48);
        d.write_file(&mut f, 1, "/large.bin", &mut data, 13 << 20, |_, _| true)
            .unwrap();
        let before = crc32fast::hash(f.get_ref());
        assert!(d.resize(&mut f, 1, 11 * 2048, |_, _| true).is_err());
        assert_eq!(crc32fast::hash(f.get_ref()), before);
        assert_eq!(d.partition(1).unwrap().sectors, 16 * 2048);
    }
}

#[test]
fn moving_volume_changes_boot_offsets() {
    for (fs, mib) in [("FAT16", 16), ("FAT32", 48), ("exFAT", 8), ("NTFS", 32)] {
        let (mut d, mut f) = fixture(mib, 512, fs, "TEST");
        d.move_partition(&mut f, 1, 1024, |_, _| true).unwrap();
        d.save(&mut f).unwrap();
        let d = read(&mut f, d.size, 512).unwrap();
        let p = d.partition(1).unwrap();
        assert_eq!(p.fs, fs);
        assert_eq!(p.label, "TEST");
        let b = &f.get_ref()[1024 * 512..];
        let at = if fs == "exFAT" { 64 } else { 28 };
        assert_eq!(u32::from_le_bytes(b[at..at + 4].try_into().unwrap()), 1024);
        if fs == "exFAT" {
            d.mkdir(&mut f, 1, "/目录").unwrap();
        }
    }
}

#[test]
fn ntfs_resize_bitmap_and_mirror() {
    let size = 168u64 << 20;
    let mut f = Cursor::new(vec![0; size as usize]);
    let mut d = Disk::new(size, 512, Scheme::Gpt).unwrap();
    d.add(2048, 48 * 2048, "", "test").unwrap();
    d.format(&mut f, 1, "NTFS", "RESIZE", |_, _| true).unwrap();
    let sample = b"payload recorded before resizing";
    d.write_file(
        &mut f,
        1,
        "/file.txt",
        &mut &sample[..],
        sample.len() as u64,
        |_, _| true,
    )
    .unwrap();
    d.save(&mut f).unwrap();
    for target in [160, 64, 16, 32] {
        let new_len = target * 2048;
        let result = d.resize(&mut f, 1, new_len, |a, b| a <= b);
        assert!(result.is_ok(), "resize {target}: {result:?}");
        d.save(&mut f).unwrap();
        d = read(&mut f, size, 512).unwrap();
        let p = d.partition(1).unwrap();
        assert_eq!(p.fs_bytes, Some(new_len * 512));
        assert_eq!(p.label, "RESIZE");
        d.rename(&mut f, 1, "file.txt", "retained.txt").unwrap();
        d.rename(&mut f, 1, "retained.txt", "file.txt").unwrap();
    }
    let start = 1 << 20;
    let mirror = start + 32 * 1024 * 1024 - 512;
    f.get_mut()[mirror + 100] ^= 1;
    assert!(d.resize(&mut f, 1, 40 * 2048, |_, _| true).is_err());
    assert!(d.move_partition(&mut f, 1, 4096, |_, _| true).is_err());
}

#[test]
fn exfat_resize_bitmap_and_heap() {
    for ss in [512, 4096] {
        let size = 168u64 << 20;
        let mut f = Cursor::new(vec![0; size as usize]);
        let mut d = Disk::new(size, ss, Scheme::Gpt).unwrap();
        let unit = 1_048_576 / u64::from(ss);
        d.add(unit, 16 * unit, "", "test").unwrap();
        d.format_with_cluster(&mut f, 1, "exFAT", "ARCHIVE", 4096, |_, _| true)
            .unwrap();
        let sample = vec![0x49; 128321];
        d.write_file(
            &mut f,
            1,
            "/file.txt",
            &mut &sample[..],
            sample.len() as u64,
            |_, _| true,
        )
        .unwrap();
        d.save(&mut f).unwrap();
        for target in [160, 64, 16, 32] {
            let new_len = target * unit;
            let result = d.resize(&mut f, 1, new_len, |a, b| a <= b);
            assert!(result.is_ok(), "resize {ss} {target}: {result:?}");
            d.save(&mut f).unwrap();
            d = read(&mut f, size, ss).unwrap();
            let p = d.partition(1).unwrap();
            assert_eq!(p.fs_bytes, Some(new_len * u64::from(ss)));
            assert_eq!(p.label, "ARCHIVE");
            d.rename(&mut f, 1, "file.txt", "retained.txt").unwrap();
            d.rename(&mut f, 1, "retained.txt", "file.txt").unwrap();
            let vol = Cursor::new(&f.get_ref()[1 << 20..((target + 1) << 20) as usize]);
            let mut reader = ferrosys::exfat::Reader::open(vol).unwrap();
            let file = reader.lookup(b"/file.txt").unwrap();
            let out = reader.read_data(&file).unwrap();
            assert!(out == sample)
        }
    }
}
