use std::{
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    sync::atomic::{AtomicBool, Ordering},
};
use volumes::*;

const START: u64 = 123;
const LEN: u64 = 128 * 512;
const FAT: usize = 512;
const ROOT: usize = 3 * 512;
const DATA: usize = 4 * 512;

/// Fail a test if even a single read targets neighbouring partitions.
struct Fence {
    inner: Cursor<Vec<u8>>,
}
impl Read for Fence {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let p = self.inner.position();
        assert!(p >= START && p + buf.len() as u64 <= START + LEN);
        self.inner.read(buf)
    }
}
impl Seek for Fence {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        let at = self.inner.seek(p)?;
        assert!((START..=START + LEN).contains(&at));
        Ok(at)
    }
}
impl Fence {
    fn partition(&mut self) -> &mut [u8] {
        &mut self.inner.get_mut()[START as usize..][..LEN as usize]
    }
}

fn cluster(b: &mut [u8], id: usize, value: u16) {
    for start in [FAT, 2 * FAT] {
        let i = start + id * 3 / 2;
        let raw = u16::from_le_bytes([b[i], b[i + 1]]);
        let packed = if id.is_multiple_of(2) {
            (raw & 0xf000) | (value & 0xfff)
        } else {
            (raw & 15) | (value << 4)
        };
        b[i..i + 2].copy_from_slice(&packed.to_le_bytes());
    }
}
fn slot(b: &mut [u8], off: usize, name: &[u8; 11], cluster: u16, size: u32, dir: bool) {
    b[off..off + 11].copy_from_slice(name);
    b[off + 11] = if dir { 16 } else { 32 };
    b[off + 26..off + 28].copy_from_slice(&cluster.to_le_bytes());
    b[off + 28..off + 32].copy_from_slice(&size.to_le_bytes());
}
fn image() -> Fence {
    let mut f = Fence {
        inner: Cursor::new(vec![0xaa; START as usize + LEN as usize + 77]),
    };
    let v = f.partition();
    v.fill(0);
    v[..3].copy_from_slice(&[0xeb, 60, 0x90]);
    v[3..11].copy_from_slice(b"MSDOS5.0");
    v[11..13].copy_from_slice(&512u16.to_le_bytes());
    v[13] = 1;
    v[14] = 1;
    v[16] = 2;
    v[17] = 16;
    v[19] = 128;
    v[21] = 0xf8;
    v[22] = 1;
    v[38] = 0x29;
    v[43..54].copy_from_slice(b"VOLTEST    ");
    v[54..62].copy_from_slice(b"FAT12   ");
    v[510..512].copy_from_slice(&[0x55, 0xaa]);
    cluster(v, 0, 0xff8);
    cluster(v, 1, 0xfff);
    cluster(v, 2, 5);
    cluster(v, 5, 0xfff);
    cluster(v, 6, 0xfff);
    cluster(v, 7, 0xfff);
    slot(v, ROOT, b"DATA    BIN", 2, 600, false);
    slot(v, ROOT + 32, b"\xe5OST    TXT", 3, 14, false);
    slot(v, ROOT + 64, b"EMPTY   DAT", 0, 0, false);
    slot(v, ROOT + 96, b"DIR        ", 6, 0, true);
    slot(v, DATA + 4 * 512, b"SUB     TXT", 7, 4, false);
    v[DATA..DATA + 512].fill(0x41);
    v[DATA + 512..DATA + 526].copy_from_slice(b"deleted sample");
    v[DATA + 3 * 512..DATA + 4 * 512].fill(0x42);
    v[DATA + 5 * 512..DATA + 5 * 512 + 4].copy_from_slice(b"file");
    f
}
fn full() -> ScanOptions {
    ScanOptions {
        include_deleted: true,
        ..Default::default()
    }
}

#[test]
fn fragmented_regular_and_deleted() {
    let mut r = image();
    let original = r.inner.get_ref().clone();
    let stop = AtomicBool::new(false);
    let c = scan(&mut r, START, LEN, &full(), &stop).unwrap();
    assert!(!c.truncated);
    assert_eq!(c.info.label, "VOLTEST");
    assert_eq!(c.entries.len(), 5);
    let e = &c.entries[0];
    assert_eq!(e.path, "/DATA.BIN");
    assert_eq!(e.metadata_offset, Some(START + ROOT as u64));
    assert_eq!(e.offset, Some(START + DATA as u64));
    assert_eq!(e.fragment_count(), 2);
    assert_eq!(read_range(&mut r, e, 508, 8, &stop).unwrap(), b"AAAABBBB");
    assert_eq!(read_range(&mut r, e, 599, 30, &stop).unwrap(), b"B");
    assert!(read_range(&mut r, e, u64::MAX, 30, &stop)
        .unwrap()
        .is_empty());
    assert!(c.entries[1].deleted);
    assert_eq!(
        preview(&mut r, &c.entries[1], 32, &stop).unwrap(),
        b"deleted sample"
    );
    assert!(preview(&mut r, &c.entries[2], 32, &stop)
        .unwrap()
        .is_empty());
    assert!(preview(&mut r, &c.entries[3], 32, &stop).is_err());
    assert_eq!(c.entries[4].path, "/DIR/SUB.TXT");
    assert_eq!(preview(&mut r, &c.entries[4], 32, &stop).unwrap(), b"file");
    let mut file = Vec::new();
    let mut status = vec![];
    assert_eq!(
        export_with_progress(&mut r, e, &mut file, &stop, |n, t| status.push((n, t))).unwrap(),
        600
    );
    assert_eq!(status, [(0, 600), (600, 600)]);
    assert_eq!(file, [vec![b'A'; 512], vec![b'B'; 88]].concat());
    let plan = allocation(&mut r, START, LEN, 17, &stop).unwrap();
    assert!(plan.retains(START, DATA as u64 + 512));
    assert!(!plan.retains(START + DATA as u64 + 512, 1));
    assert_eq!(plan.used_bytes, 8 * 512);
    assert_eq!(r.inner.get_ref(), &original);
}

#[test]
fn invalid_mirror_or_reallocated_data() {
    let mut r = image();
    let stop = AtomicBool::new(false);
    cluster(r.partition(), 3, 0xfff);
    let c = scan(&mut r, START, LEN, &full(), &stop).unwrap();
    assert!(!c.entries[1].readable());
    assert!(preview(&mut r, &c.entries[1], 16, &stop).is_err());
    r.partition()[FAT * 2 + 4] ^= 0x10;
    assert!(allocation(&mut r, START, LEN, 12, &stop).is_err());
}

#[test]
fn truncated_and_invalid_offsets() {
    let mut r = image();
    let stop = AtomicBool::new(false);
    assert!(inspect(&mut r, START, LEN - 1).is_err());
    assert!(scan(&mut r, u64::MAX - 1, 2048, &full(), &stop).is_err());
    assert!(allocation(&mut r, START, LEN, 0, &stop).is_err());
    cluster(r.partition(), 2, 0xff7);
    let c = scan(&mut r, START, LEN, &full(), &stop).unwrap();
    assert!(c.truncated);
    assert!(!c.entries[0].readable());
    cluster(r.partition(), 2, 2);
    let c = scan(&mut r, START, LEN, &full(), &stop).unwrap();
    assert!(c.truncated);
    assert!(!c.entries[0].readable());
}

#[test]
fn cancellation_and_resource_caps() {
    let mut r = image();
    let stop = AtomicBool::new(false);
    let opt = ScanOptions {
        max_entries: 1,
        ..full()
    };
    let c = scan(&mut r, START, LEN, &opt, &stop).unwrap();
    assert!(c.truncated && c.entries.len() == 1);
    let mut out = Vec::new();
    let err = export_with_progress(&mut r, &c.entries[0], &mut out, &stop, |_, _| {
        stop.store(true, Ordering::Relaxed)
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert!(out.is_empty());
    assert_eq!(
        scan(&mut r, START, LEN, &opt, &stop).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    stop.store(false, Ordering::Relaxed);
    let err = allocation_with_progress(&mut r, START, LEN, 25, &stop, |_, _| {
        stop.store(true, Ordering::Relaxed)
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    stop.store(false, Ordering::Relaxed);
    let opt = ScanOptions {
        max_metadata_bytes: 512,
        ..full()
    };
    assert!(scan(&mut r, START, LEN, &opt, &stop).is_err());
    let opt = ScanOptions {
        max_depth: 0,
        ..full()
    };
    assert!(scan(&mut r, START, LEN, &opt, &stop).unwrap().truncated);
}

#[test]
fn stream_write_errors_propagate() {
    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("full"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut r = image();
    let stop = AtomicBool::new(false);
    let c = scan(&mut r, START, LEN, &full(), &stop).unwrap();
    assert_eq!(
        export(&mut r, &c.entries[0], &mut Full, &stop)
            .unwrap_err()
            .to_string(),
        "full"
    );
}

#[test]
fn corrupt_slots_never_leave_partition() {
    let mut r = image();
    let stop = AtomicBool::new(false);
    let opt = ScanOptions {
        max_metadata_bytes: 1 << 20,
        max_entries: 50,
        max_fragments: 10,
        ..full()
    };
    for i in (0..128).chain(512..530).chain(ROOT..ROOT + 128) {
        let byte = r.partition()[i];
        for b in [0, 1, 0xff, 0x80, 0xe5] {
            r.partition()[i] = b;
            if let Ok(c) = scan(&mut r, START, LEN, &opt, &stop) {
                for e in c.entries.iter().filter(|e| e.readable()) {
                    let _ = preview(&mut r, e, 1024, &stop);
                }
            }
            let _ = allocation(&mut r, START, LEN, 23, &stop);
        }
        r.partition()[i] = byte;
    }
}

#[test]
fn file_ranges_require_exclusive_clusters() {
    let mut r = image();
    let stop = AtomicBool::new(false);
    let regular = ScanOptions::default();
    let ok = scan(&mut r, START, LEN, &regular, &stop).unwrap();
    let segments = ok.fat_file_ranges("/DATA.BIN").unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments.iter().map(|s| s.len).sum::<u64>(), 1024);
    assert!(ok.fat_file_ranges("/DIR").is_err());
    assert!(ok.fat_file_ranges("/missing").is_err());
    // Cross-link the payload with a directory cluster.
    slot(r.partition(), ROOT, b"DATA    BIN", 6, 29, false);
    let bad = scan(&mut r, START, LEN, &regular, &stop).unwrap();
    assert!(bad.fat_file_ranges("/DATA.BIN").is_err());
    slot(r.partition(), ROOT, b"DATA    BIN", 2, 600, false);
    slot(r.partition(), ROOT + 128, b"DATA    BIN", 0, 0, false);
    let ambiguous = scan(&mut r, START, LEN, &regular, &stop).unwrap();
    assert!(ambiguous.fat_file_ranges("/DATA.BIN").is_err());
    slot(r.partition(), ROOT + 128, b"SECOND  TXT", 5, 20, false);
    let alias = scan(&mut r, START, LEN, &regular, &stop).unwrap();
    assert!(alias.fat_file_ranges("/DATA.BIN").is_err());
}
