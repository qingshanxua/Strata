//! Guard all physical reads, including Btrfs mirror probes. Large XFS images
//! stay on disk and don't require an equally large in-memory copy.
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use volumes::{
    allocation, export, export_with_progress, inspect, preview, read_range, scan, ScanOptions,
};

const BASE: u64 = 777;
struct Guard {
    f: File,
    pos: u64,
    len: u64,
    flip: Option<u64>,
}
impl Guard {
    fn open(p: &Path) -> Self {
        let f = File::open(p).unwrap();
        let attrs = f.metadata().unwrap();
        assert!(attrs.is_file());
        Self {
            f,
            pos: 0,
            len: attrs.len(),
            flip: None,
        }
    }
}
impl Read for Guard {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let start = self.pos;
        assert!(
            start >= BASE && start + b.len() as u64 <= BASE + self.len,
            "read outside test partition"
        );
        let n = self.f.read(b)?;
        self.pos += n as u64;
        if let Some(flip) = self.flip {
            if (start..self.pos).contains(&flip) {
                b[(flip - start) as usize] ^= 1;
            }
        }
        Ok(n)
    }
}
impl Seek for Guard {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let SeekFrom::Start(target) = to else {
            panic!("underlying reader received a relative seek")
        };
        assert!(
            (BASE..=BASE + self.len).contains(&target),
            "seek outside test partition"
        );
        self.pos = BASE + self.f.seek(SeekFrom::Start(target - BASE))?;
        Ok(self.pos)
    }
}

#[test]
#[ignore = "requires tests/oracle/extra.sh fixtures"]
fn compare_native_xfs_hfs_btrfs() {
    let root = PathBuf::from(env::var_os("VOLUMES_FIXTURES").unwrap());
    let pattern = fs::read(root.join("tree/pattern.bin")).unwrap();
    let readme = fs::read(root.join("tree/sub/readme.txt")).unwrap();
    let long = fs::read(root.join("tree/sub/中文文件测试.txt")).unwrap();
    let opt = ScanOptions::default();
    let stop = AtomicBool::new(false);
    let mut count = 0usize;
    for (name, fs_type, label, rows) in [
        ("xfs4", "XFS", "VOLXFS", 237),
        ("xfs5", "XFS", "VOLXFS", 237),
        ("xfs-tree", "XFS", "VOLXFS", 900),
        ("hybrid", "HFS+", "ISOIMAGE", 4),
        ("btrfs", "Btrfs", "VOLBTRFS", 4),
        ("btrfs-xxhash", "Btrfs", "VOLBTRFS", 4),
        ("btrfs-sha256", "Btrfs", "VOLBTRFS", 4),
        ("btrfs-blake2", "Btrfs", "VOLBTRFS", 4),
    ] {
        let path = root.join("extra").join(format!("{name}.img"));
        let mut guard = Guard::open(&path);
        let len = guard.len;
        let info = inspect(&mut guard, BASE, len).unwrap();
        assert_eq!(info.fs, fs_type, "{name}");
        assert_eq!(info.label, label, "{name}");
        assert!(info.bytes > 0 && info.bytes <= len);
        let c = scan(&mut guard, BASE, len, &opt, &stop).unwrap();
        assert!(
            !c.truncated && c.warnings.is_empty(),
            "{name} {:?}",
            c.warnings
        );
        assert_eq!(c.entries.len(), rows, "{name}");
        let a = allocation(&mut guard, BASE, len, 61, &stop).unwrap();
        assert_eq!(a.used_bytes + a.free_bytes, len, "{name}");
        assert!(a.used_bytes > 0 && a.used_bytes <= len, "{name}");
        assert!(!a.ranges.is_empty(), "{name}");
        assert!(a.warnings.is_empty(), "{name} {:?}", a.warnings);
        let mut complete = 0;
        for e in &c.entries {
            assert!(!e.deleted);
            if e.is_dir {
                continue;
            }
            assert!(e.readable(), "{name} {} {:?}", e.path, e.note);
            let expected: &[u8] = match e.path.as_str() {
                "/link" => b"sub/readme.txt",
                "/pattern.bin" => &pattern,
                "/sub/readme.txt" => &readme,
                "/sub/中文文件测试.txt" => &long,
                _ if e.name.starts_with("item") => &readme,
                _ => panic!("unexpected {name} path {}", e.path),
            };
            let mut out = Vec::new();
            assert_eq!(
                export(&mut guard, e, &mut out, &stop).unwrap(),
                expected.len() as u64
            );
            assert!(out == expected, "{name} {} data mismatch", e.path);
            assert_eq!(preview(&mut guard, e, 11, &stop).unwrap(), expected[..11]);
            if e.path == "/pattern.bin" {
                for off in [0, 4090, 65532, pattern.len() - 1, pattern.len() + 1] {
                    let data = read_range(&mut guard, e, off as u64, 49, &stop).unwrap();
                    assert_eq!(
                        data,
                        expected[off.min(expected.len())..(off + 49).min(expected.len())]
                    );
                }
                let mut partial = Vec::new();
                let err = export_with_progress(&mut guard, e, &mut partial, &stop, |_, _| {
                    stop.store(true, Ordering::Relaxed)
                })
                .unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::Interrupted);
                assert!(partial.is_empty());
                stop.store(false, Ordering::Relaxed);
            }
            complete += 1;
        }
        assert_eq!(
            complete,
            match name {
                "xfs-tree" => 900,
                "xfs4" | "xfs5" => 234,
                _ => 3,
            }
        );
        count += complete;
        let limited = ScanOptions {
            max_entries: 2,
            ..Default::default()
        };
        let small = scan(&mut guard, BASE, len, &limited, &stop).unwrap();
        assert!(
            small.truncated && small.entries.len() == 2,
            "{name} {:?}",
            small.warnings
        );
        if name == "xfs5" || name == "btrfs" {
            guard.flip = Some(BASE + if name == "btrfs" { 65536 } else { 224 });
            assert!(inspect(&mut guard, BASE, len).is_err());
            guard.flip = None;
        }
        if name == "btrfs" {
            // Corrupt an actual data sector in the test fixture while leaving
            // the checksum tree intact. No bytes are changed on disk.
            let raw = fs::read(&path).unwrap();
            let at = raw.windows(64).position(|w| w == &pattern[..64]).unwrap();
            guard.flip = Some(BASE + at as u64);
            let e = c.entries.iter().find(|e| e.path == "/pattern.bin").unwrap();
            assert!(preview(&mut guard, e, 512, &stop).is_err());
        }
        println!("{name} rows={rows} matching files={complete}");
    }
    assert_eq!(count, 1383);
}

#[test]
#[ignore = "requires tests/oracle/media.sh fixtures"]
fn compare_udf_and_apfs_headers() {
    let root = PathBuf::from(env::var_os("VOLUMES_FIXTURES").unwrap());
    let stop = AtomicBool::new(false);
    for (name, kind, label, block, count) in [
        ("empty.apfs", "APFS", "EVIDENCE", 4096, 0),
        ("empty512.udf", "UDF", "UDF512", 512, 0),
        ("empty4096.udf", "UDF", "UDF4096", 4096, 0),
        ("wide.udf", "UDF", "VOLUDF", 2048, 4),
        ("inline.udf", "UDF", "UDF512", 512, 4),
    ] {
        let path = root.join("media").join(name);
        let mut disk = Guard::open(&path);
        let len = disk.len;
        let info = inspect(&mut disk, BASE, len).unwrap();
        assert_eq!(info.fs, kind);
        assert_eq!(info.label, label);
        assert_eq!(info.block_size, block);
        let catalog = scan(&mut disk, BASE, len, &ScanOptions::default(), &stop).unwrap();
        assert!(!catalog.truncated, "{name} {:?}", catalog.warnings);
        assert_eq!(catalog.entries.len(), count);
        for e in catalog.entries {
            if e.is_dir {
                assert_eq!(e.path, "/sub");
                continue;
            }
            let file = match e.path.as_str() {
                "/pattern.bin" => "tree/pattern.bin",
                "/sub/readme.txt" => "tree/sub/readme.txt",
                "/sub/中文文件测试.txt" | "/sub/long.txt" => "tree/sub/中文文件测试.txt",
                _ => panic!("unknown {name} path {}", e.path),
            };
            let expected = fs::read(root.join(file)).unwrap();
            let mut data = Vec::new();
            assert!(e.readable());
            assert!(!e.modified.is_empty());
            export(&mut disk, &e, &mut data, &stop).unwrap();
            assert!(data == expected, "{name} {} data mismatch", e.path);
            if name == "inline.udf" && e.path.starts_with("/sub/") {
                assert_eq!(e.offset, None);
                assert_eq!(e.fragments()[0].kind, "内联数据");
            }
        }
        let plan = allocation(&mut disk, BASE, len, 83, &stop).unwrap();
        if kind == "APFS" {
            assert!(plan.warnings.is_empty(), "{name} {:?}", plan.warnings);
            assert_eq!(plan.used_bytes + plan.free_bytes, len);
            assert!(plan.free_bytes > len / 2, "{name} free={}", plan.free_bytes);
            assert!(plan.retains(BASE, block as u64));
        } else {
            assert!(plan.retains(BASE, len));
        }
        if kind == "UDF" {
            disk.flip = Some(BASE + 256 * block as u64 + 4);
            let backup = inspect(&mut disk, BASE, len).unwrap();
            assert_eq!(backup.fs, "UDF", "{name}");
            assert!(backup.details.iter().any(|(key, _)| key == "备用元数据"));
        }
    }
}

#[test]
#[ignore = "requires tests/oracle/refs.sh fixtures"]
fn compare_refs_v3() {
    let root = PathBuf::from(env::var_os("VOLUMES_FIXTURES").unwrap()).join("refs");
    let stop = AtomicBool::new(false);
    let mut total = 0;
    for (name, block, rows) in [
        ("v3.4-4096-4096", 4096, 6),
        ("v3.7-4096-512", 4096, 6),
        ("v3.14-4096-512", 4096, 6),
        ("v3.14-65536-4096", 65536, 6),
        ("advanced", 4096, 146),
    ] {
        let dir = root.join(name);
        let mut disk = Guard::open(&dir.join("tree.img"));
        let len = disk.len;
        let catalog = scan(&mut disk, BASE, len, &ScanOptions::default(), &stop).unwrap();
        assert_eq!(catalog.info.fs, "ReFS");
        assert_eq!(catalog.info.label, "REFS-LAB");
        assert_eq!(catalog.info.block_size, block);
        assert!(!catalog.truncated, "{name} {:?}", catalog.warnings);
        assert_eq!(catalog.entries.len(), rows);
        let mut files = 0;
        for e in catalog.entries {
            let mut expected = dir.join("expected");
            for name in e.path.trim_start_matches('/').split('/') {
                assert!(
                    !name.is_empty() && !name.contains(['\\', ':']) && name != ".." && name != "."
                );
                expected.push(name);
            }
            if e.is_dir {
                assert!(expected.is_dir());
                continue;
            }
            let bytes = fs::read(expected).unwrap();
            assert!(e.readable(), "{} {}", e.path, e.note);
            assert!(e.attributes.contains('A'));
            assert!(e.created.starts_with("2025-01-01 "));
            let mut out = Vec::new();
            export(&mut disk, &e, &mut out, &stop).unwrap();
            assert!(out == bytes, "{name} {} data mismatch", e.path);
            for pos in [0, 1, 4093, 16381, 65532, bytes.len(), bytes.len() + 1] {
                let chunk = read_range(&mut disk, &e, pos as u64, 27, &stop).unwrap();
                assert_eq!(
                    chunk,
                    bytes[pos.min(bytes.len())..(pos + 27).min(bytes.len())]
                );
            }
            if e.path == "/scattered.bin" {
                assert_eq!(e.fragment_count(), 5);
            }
            if e.path == "/top.txt" && name.starts_with("v3.14-") {
                assert!(e.offset.is_none());
            }
            files += 1;
        }
        assert_eq!(files, if name == "advanced" { 73 } else { 4 });
        total += files;
        let plan = allocation(&mut disk, BASE, len, 17, &stop).unwrap();
        assert!(plan.warnings.is_empty(), "{name} {:?}", plan.warnings);
        assert_eq!(plan.used_bytes + plan.free_bytes, len);
        assert!(plan.free_bytes > len * 3 / 4, "{name} free={}", plan.free_bytes);
        assert!(plan.retains(BASE, 32 * block as u64));
        disk.flip = Some(BASE + 30 * block as u64 + 12);
        let backup = inspect(&mut disk, BASE, len).unwrap();
        assert!(backup
            .details
            .iter()
            .any(|(k, v)| k == "使用超级块簇号" && v != "30"));
        disk.flip = Some(BASE + 22);
        assert!(inspect(&mut disk, BASE, len).is_err());
        println!("{name} rows={rows} matching files={files}");
    }
    assert_eq!(total, 89);
}
