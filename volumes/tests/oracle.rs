//! Independent Linux-tool fixtures. Run tests/oracle/generate.sh in an empty
//! scratch directory first, then set VOLUMES_FIXTURES to that directory.
use std::{env, fs, io::Cursor, path::PathBuf, sync::atomic::AtomicBool};
use volumes::{allocation, export, inspect, preview, read_range, scan, Entry, ScanOptions};

fn bytes(r: &mut Cursor<Vec<u8>>, e: &Entry) -> Vec<u8> {
    let stop = AtomicBool::new(false);
    let mut data = Vec::new();
    assert_eq!(export(r, e, &mut data, &stop).unwrap(), e.size);
    assert_eq!(
        preview(r, e, 17, &stop).unwrap(),
        data[..data.len().min(17)]
    );
    for i in [
        0,
        1,
        17,
        509,
        4091,
        65530,
        data.len().saturating_sub(4),
        data.len(),
        data.len() + 1,
    ] {
        let got = read_range(r, e, i as u64, 29, &stop).unwrap();
        assert_eq!(got, data[i.min(data.len())..(i + 29).min(data.len())]);
    }
    data
}

#[test]
#[ignore = "requires independently generated filesystem images"]
fn compare_files_and_allocated_clones() {
    let root = PathBuf::from(env::var_os("VOLUMES_FIXTURES").expect("set VOLUMES_FIXTURES"));
    let output = env::var_os("VOLUMES_COPY_DIR").map(PathBuf::from);
    if let Some(dest) = &output {
        fs::create_dir(dest).expect("output directory must be new");
    }
    let pattern = fs::read(root.join("tree/pattern.bin")).unwrap();
    let readme = fs::read(root.join("tree/sub/readme.txt")).unwrap();
    let gone = fs::read(root.join("gone.txt")).unwrap();
    let mut checked = 0;
    let mut deleted = 0;
    let mut copied = 0;
    let stop = AtomicBool::new(false);
    let opts = ScanOptions {
        include_deleted: true,
        ..Default::default()
    };
    for (name, fs_name) in [
        ("fat12.img", "FAT12"),
        ("fat16.img", "FAT16"),
        ("fat32.img", "FAT32"),
        ("exfat.img", "exFAT"),
        ("exfat-data.img", "exFAT"),
        ("ext2.img", "ext2"),
        ("ext3.img", "ext3"),
        ("ext4.img", "ext4"),
        ("ext4inline.img", "ext4"),
        ("ntfs.img", "NTFS"),
        ("ntfs-delete.img", "NTFS"),
        ("joliet.iso", "ISO 9660 / Joliet"),
    ] {
        let mut raw = vec![0x5a; 777];
        let mut input = fs::File::open(root.join("images").join(name)).unwrap();
        let len = std::io::Read::read_to_end(&mut input, &mut raw).unwrap() as u64;
        raw.extend_from_slice(&[0xa5; 321]);
        let mut r = Cursor::new(raw);
        let info = inspect(&mut r, 777, len).unwrap();
        assert_eq!(info.fs, fs_name);
        let catalog = scan(&mut r, 777, len, &opts, &stop).unwrap();
        assert!(!catalog.truncated, "{name}: {:?}", catalog.warnings);
        let plan = allocation(&mut r, 777, len, 113, &stop).unwrap();
        assert_eq!(plan.used_bytes + plan.free_bytes, len);
        assert!(plan
            .ranges
            .iter()
            .all(|(off, n)| *off >= 777 && *off + *n <= 777 + len && *n != 0));
        assert!(plan.ranges.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0));
        assert_eq!(plan.bins.len(), 113);
        assert!(plan.bins.iter().all(|p| (0.0..=1.0).contains(p)));
        let mut image = vec![0; len as usize];
        for (off, n) in &plan.ranges {
            let dest = (*off - 777) as usize;
            let src = *off as usize;
            let n = *n as usize;
            image[dest..dest + n].copy_from_slice(&r.get_ref()[src..src + n]);
        }
        if let Some(dir) = &output {
            let mut f = fs::File::create_new(dir.join(name)).unwrap();
            std::io::Write::write_all(&mut f, &image).unwrap();
        }
        let mut clone = Cursor::new(image);
        let current = scan(&mut clone, 0, len, &ScanOptions::default(), &stop).unwrap();
        assert!(!current.truncated);
        assert_eq!(
            current.entries.len(),
            catalog.entries.iter().filter(|e| !e.deleted).count()
        );
        for e in &catalog.entries {
            if !e.deleted {
                if let Some(off) = e.metadata_offset {
                    assert!(plan.retains(off, 1));
                }
                for seg in e.fragments() {
                    if let Some(off) = seg.offset {
                        assert!(plan.retains(off, seg.len), "{name} {} {seg:?}", e.path);
                    }
                }
            }
            if e.is_dir {
                continue;
            }
            let data = bytes(&mut r, e);
            if e.name == "pattern.bin" {
                if name.starts_with("fat") {
                    assert!(e.short_name.eq_ignore_ascii_case("pattern.bin"), "{name}");
                    assert!(e.attributes.contains('A'), "{name}");
                }
                if name.starts_with("ntfs") {
                    assert!(!e.created.is_empty(), "{name}");
                }
                if name.starts_with("ext") {
                    assert!(e.attributes.starts_with("-r"), "{name}");
                }
            }
            let expected: &[u8] = match e.name.as_str() {
                "pattern.bin" | "碎片测试 fragmented.bin" | "lost.bin" => &pattern,
                "readme.txt" | "notes.txt" => &readme,
                "中文文件测试.txt" => b"Hello from long name",
                "pattern.bin:Extra"
                | "Long Lost Filename.txt"
                | "gone.txt"
                | "Gone Forever Long Filename.txt" => &gone,
                "uninitialized.bin" => b"HEAD\0\0\0\0\0\0",
                _ => panic!("unexpected row {:?}", e.path),
            };
            assert!(data == expected, "{name} {} file bytes mismatch", e.path);
            if e.deleted {
                deleted += 1;
            } else {
                let matched = current.entries.iter().find(|t| t.path == e.path).unwrap();
                assert!(
                    bytes(&mut clone, matched) == expected,
                    "{name} {} clone mismatch",
                    e.path
                );
                copied += 1;
            }
            checked += 1;
        }
        let expected_deleted = match name {
            "fat12.img" | "fat16.img" | "fat32.img" | "exfat-data.img" | "ext2.img"
            | "ext3.img" | "ext4.img" => 1,
            "ntfs-delete.img" => 2,
            _ => 0,
        };
        assert_eq!(
            catalog.entries.iter().filter(|e| e.deleted).count(),
            expected_deleted
        );
        println!(
            "{name} rows={} deleted={} retained={} spans={}",
            catalog.entries.len(),
            expected_deleted,
            plan.used_bytes,
            plan.ranges.len()
        );
    }
    assert_eq!(deleted, 9);
    assert_eq!(checked, 45);
    assert_eq!(copied, 36);
    println!(
        "verified {checked} files, {deleted} deleted, {copied} active files re-read from clones"
    );
}

#[test]
#[ignore = "requires tests/oracle/edges.sh fixtures"]
fn compare_extra_geometries() {
    let source = PathBuf::from(env::var_os("VOLUMES_FIXTURES").unwrap()).join("edge");
    let output = env::var_os("VOLUMES_COPY_DIR").map(|p| PathBuf::from(p).with_extension("edge"));
    if let Some(p) = &output {
        fs::create_dir(p).unwrap();
    }
    let mut count = 0;
    let mut files = 0;
    let stop = AtomicBool::new(false);
    for image in fs::read_dir(&source).unwrap() {
        let path = image.unwrap().path();
        if path.extension().is_none_or(|v| v != "img") {
            continue;
        }
        let mut f = fs::File::open(&path).unwrap();
        let n = f.metadata().unwrap().len();
        let plan = allocation(&mut f, 0, n, 193, &stop).unwrap();
        let catalog = scan(&mut f, 0, n, &Default::default(), &stop).unwrap();
        assert!(!catalog.truncated);
        let mut image = vec![0; n as usize];
        for &(off, len) in &plan.ranges {
            std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(off)).unwrap();
            std::io::Read::read_exact(&mut f, &mut image[off as usize..(off + len) as usize])
                .unwrap();
        }
        if let Some(dir) = &output {
            let mut clone = fs::File::create_new(dir.join(path.file_name().unwrap())).unwrap();
            for &(off, len) in &plan.ranges {
                std::io::Seek::seek(&mut clone, std::io::SeekFrom::Start(off)).unwrap();
                std::io::Write::write_all(&mut clone, &image[off as usize..(off + len) as usize])
                    .unwrap();
            }
            clone.set_len(n).unwrap();
        }
        let mut clone = Cursor::new(image);
        let check = scan(&mut clone, 0, n, &Default::default(), &stop).unwrap();
        assert_eq!(catalog.entries.len(), check.entries.len());
        let live = check.entries.iter().filter(|e| !e.is_dir).count();
        assert_eq!(
            live,
            if catalog.info.fs.starts_with("ext") {
                7
            } else {
                1
            }
        );
        for entry in check.entries.iter().filter(|e| !e.is_dir) {
            let mut expected = if entry.name == "link.txt" {
                b"readme.txt".to_vec()
            } else {
                fs::read(source.join("data").join(entry.path.trim_start_matches('/'))).unwrap()
            };
            // Some mke2fs versions truncate a sparse file's all-zero tail on
            // inline_data filesystems. Confirm the tail is entirely zero.
            if entry.name == "sparse.bin" && entry.size != expected.len() as u64 {
                assert!(entry.size >= 9000004 && entry.size < expected.len() as u64);
                assert!(expected[entry.size as usize..].iter().all(|v| *v == 0));
                expected.truncate(entry.size as usize);
            }
            assert!(
                bytes(&mut clone, entry) == expected,
                "{:?} {}",
                path,
                entry.path
            );
            files += 1;
        }
        println!(
            "{:?}: {live} files · used={} free={} {:?}",
            path.file_name().unwrap(),
            plan.used_bytes,
            plan.free_bytes,
            plan.warnings
        );
        count += 1;
    }
    assert_eq!(count, 10);
    assert_eq!(files, 58);
}

#[test]
#[ignore = "requires ntfs-delete.img from tests/oracle/generate.sh"]
fn recover_detached_file_records() {
    let source =
        PathBuf::from(env::var_os("VOLUMES_FIXTURES").unwrap()).join("images/ntfs-delete.img");
    let root = source.parent().unwrap().parent().unwrap();
    let expected = fs::read(root.join("tree/pattern.bin")).unwrap();
    let mut raw = fs::read(&source).unwrap();
    let len = raw.len();
    let sector = u16::from_le_bytes(raw[11..13].try_into().unwrap()) as usize;
    let cluster = raw[13] as usize * sector;
    let primary = u64::from_le_bytes(raw[48..56].try_into().unwrap()) as usize * cluster;
    let mirror = u64::from_le_bytes(raw[56..64].try_into().unwrap()) as usize * cluster;
    let stop = AtomicBool::new(false);
    let opt = ScanOptions {
        include_deleted: true,
        ..Default::default()
    };
    for (stage, forced) in [
        ("primary", 0),
        ("backup", 0),
        ("self", 0),
        ("unknown", 0),
        ("manual", cluster as u32),
    ] {
        if stage == "backup" {
            raw[..sector].fill(0);
        }
        if stage == "self" {
            raw[len - sector..].fill(0);
        }
        if stage == "unknown" {
            raw[primary..primary + 4].fill(0);
            raw[mirror..mirror + 4].fill(0);
        }
        let mut progress = 0;
        let mut r = Cursor::new(&raw);
        let c = volumes::scan_ntfs_remnants(
            &mut r,
            0,
            len as u64,
            forced,
            0,
            &opt,
            &stop,
            |n, total| {
                assert!(n >= progress && n <= total);
                progress = n;
            },
        )
        .unwrap();
        assert_eq!(progress, len as u64);
        let lost = c
            .entries
            .iter()
            .find(|e| e.path == "/sub/lost.bin")
            .unwrap();
        let gone = c.entries.iter().find(|e| e.path == "/gone.txt").unwrap();
        assert!(lost.deleted && gone.deleted);
        assert_eq!(
            preview(&mut r, gone, 128, &stop).unwrap(),
            b"Gone but still recoverable\n"
        );
        if stage == "unknown" {
            assert_eq!(c.info.block_size, 0);
            assert!(!lost.readable());
        } else {
            assert_eq!(c.info.block_size, cluster as u32);
            let mut data = Vec::new();
            export(&mut r, lost, &mut data, &stop).unwrap();
            assert!(data == expected, "remnant mismatch at {stage}");
        }
        println!(
            "{stage} · {} records · {:?}",
            c.entries.len(),
            c.info.details.first()
        );
    }
    let mut r = Cursor::new(&raw);
    let coarse =
        volumes::scan_ntfs_remnants(&mut r, 0, len as u64, 4096, 4096, &opt, &stop, |_, _| {})
            .unwrap();
    assert!(coarse.entries.is_empty());
    let canceled = volumes::scan_ntfs_remnants(&mut r, 0, len as u64, 0, 0, &opt, &stop, |n, _| {
        if n != 0 {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    assert_eq!(
        canceled.unwrap_err().kind(),
        std::io::ErrorKind::Interrupted
    );
}
