//! Unencrypted APFS. Optionally emit the generated fixture to a new regular
//! image for independent 7-Zip and apfsck validation.
use ferrosys::apfs::{format_to, FormatOptions, NameKind, VolumeName, VolumeRequest};
use ferrosys::{Metadata, Timestamp, TreeBuilder};
use std::{
    env,
    fs::File,
    io::{Cursor, Write},
    sync::atomic::AtomicBool,
};
use volumes::{export, inspect, read_range, scan, ScanOptions};

#[test]
fn apfs_live_volume() {
    let stamp = Timestamp::from_secs(1_700_000_000);
    let request = VolumeRequest::new(VolumeName::new("TestDrive").unwrap(), [0x55; 16])
        .names(NameKind::CaseKeeping);
    let opts = FormatOptions::new([0x33; 16], stamp, request);
    let pattern: Vec<u8> = (0..1_070_943).map(|n| (n * 71 + 13) as u8).collect();
    let files = TreeBuilder::new()
        .directory("/子目录", Metadata::new(0o755, stamp))
        .file(
            "/子目录/中文样本.bin",
            pattern.clone(),
            Metadata::new(0o640, stamp),
        )
        .file(
            "/test.txt",
            "Hello from APFS\n",
            Metadata::new(0o644, stamp),
        )
        .hardlink("/copy.txt", "/test.txt", Metadata::new(0o644, stamp))
        .symlink("/symbolic", "test.txt", Metadata::new(0o777, stamp));
    let len = 128u64 << 20;
    let mut storage = Vec::with_capacity(len as usize + 777);
    storage.resize(len as usize, 0u8);
    let mut disk = Cursor::new(storage);
    format_to(&mut disk, files, len, opts).unwrap();
    if let Some(out) = env::var_os("VOLUMES_APFS_IMAGE") {
        File::create_new(out)
            .unwrap()
            .write_all(disk.get_ref())
            .unwrap();
    }
    let mut buf = disk.into_inner();
    buf.resize(len as usize + 777, 0);
    buf.copy_within(0..len as usize, 777);
    buf[..777].fill(0x5a);
    let mut input = Cursor::new(buf);
    let stop = AtomicBool::new(false);
    let info = inspect(&mut input, 777, len).unwrap();
    assert_eq!(info.fs, "APFS");
    assert_eq!(info.label, "TestDrive");
    let c = scan(&mut input, 777, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!c.truncated && c.warnings.is_empty(), "{:?}", c.warnings);
    assert_eq!(c.entries.len(), 5);
    for e in c.entries {
        assert!(!e.attributes.is_empty());
        if e.is_dir {
            assert_eq!(e.name, "子目录");
            continue;
        }
        let wanted: &[u8] = match e.path.as_str() {
            "/test.txt" | "/copy.txt" => b"Hello from APFS\n",
            "/子目录/中文样本.bin" => &pattern,
            "/symbolic" => b"test.txt",
            _ => panic!("{}", e.path),
        };
        assert!(e.readable(), "{} {}", e.path, e.note);
        let mut out = Vec::new();
        export(&mut input, &e, &mut out, &stop).unwrap();
        assert!(out == wanted, "{}", e.path);
        let i = wanted.len() - 4;
        assert_eq!(
            read_range(&mut input, &e, i as u64, 8, &stop).unwrap(),
            wanted[i..]
        );
    }
}
