//! Minimal standalone FILE records on a volume with no boot sector.
use std::{io::Cursor, sync::atomic::AtomicBool};
use volumes::*;

fn u16le(b: &mut [u8], p: usize, v: u16) {
    b[p..p + 2].copy_from_slice(&v.to_le_bytes());
}
fn u32le(b: &mut [u8], p: usize, v: u32) {
    b[p..p + 4].copy_from_slice(&v.to_le_bytes());
}
fn u64le(b: &mut [u8], p: usize, v: u64) {
    b[p..p + 8].copy_from_slice(&v.to_le_bytes());
}
fn resident(b: &mut [u8], kind: u32, payload: &[u8]) -> usize {
    let len = (24 + payload.len()).next_multiple_of(8);
    u32le(b, 0, kind);
    u32le(b, 4, len as u32);
    u32le(b, 16, payload.len() as u32);
    u16le(b, 20, 24);
    b[24..24 + payload.len()].copy_from_slice(payload);
    len
}
fn record(mode: u8) -> Vec<u8> {
    let mut image = vec![0; 16384];
    let b = &mut image[512..1536];
    b[..4].copy_from_slice(b"FILE");
    u16le(b, 4, 48);
    u16le(b, 6, 3);
    u16le(b, 16, 4);
    u16le(b, 20, 56);
    u32le(b, 28, 1024);
    u32le(b, 44, 42);
    u16le(b, 48, 0x5678);
    u16le(b, 510, 0x5678);
    u16le(b, 1022, 0x5678);
    let name = "测试文件.txt";
    let encoded: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut title = vec![0; 66];
    u64le(&mut title, 0, 5);
    title[64] = (encoded.len() / 2) as u8;
    title[65] = 1;
    title.extend(encoded);
    let mut p = 56;
    p += resident(&mut b[p..], 0x30, &title);
    if mode == 0 {
        p += resident(&mut b[p..], 0x80, b"resident content");
    } else {
        let a = &mut b[p..];
        u32le(a, 0, 0x80);
        u32le(a, 4, 80);
        a[8] = 1;
        u16le(a, 32, 72);
        if mode == 1 {
            u64le(a, 24, 1);
            u64le(a, 40, 1024);
            u64le(a, 48, 600);
            u64le(a, 56, 600);
            a[72..79].copy_from_slice(&[0x11, 1, 8, 0x11, 1, 2, 0]);
        } else {
            u16le(a, 12, 1);
            u16le(a, 34, 4);
            u64le(a, 24, 15);
            u64le(a, 40, 8192);
            u64le(a, 48, 9);
            u64le(a, 56, 9);
            u64le(a, 64, 512);
            a[72..78].copy_from_slice(&[0x11, 1, 8, 0x01, 15, 0]);
        }
        p += 80;
    }
    u32le(b, p, u32::MAX);
    u32le(b, 24, (p + 8) as u32);
    image[4096..4608].fill(b'A');
    image[5120..5632].fill(b'B');
    if mode == 2 {
        image[4096..4104].copy_from_slice(&[5, 0xb0, 8, b'a', b'b', b'c', 3, 0x20]);
    }
    image
}
fn find(bytes: &[u8], cluster: u32, record: u32) -> Catalog {
    let opt = ScanOptions {
        include_deleted: true,
        ..Default::default()
    };
    scan_ntfs_remnants(
        &mut Cursor::new(bytes),
        0,
        bytes.len() as u64,
        cluster,
        record,
        &opt,
        &AtomicBool::new(false),
        |_, _| {},
    )
    .unwrap()
}

#[test]
fn resident_without_geometry() {
    let mut v = record(0);
    let c = find(&v, 0, 0);
    assert_eq!(c.entries.len(), 1);
    let e = &c.entries[0];
    assert_eq!(e.path, "/测试文件.txt");
    assert!(e.deleted);
    assert_eq!(e.metadata_offset, Some(512));
    let stop = AtomicBool::new(false);
    assert_eq!(
        preview(&mut Cursor::new(&v), e, 100, &stop).unwrap(),
        b"resident content"
    );
    assert!(find(&v, 0, 4096).entries.is_empty());
    v[512 + 510] ^= 1;
    assert!(find(&v, 0, 1024).entries.is_empty());
}
#[test]
fn nonresident_with_unknown_or_wrong_geometry() {
    let v = record(1);
    assert!(!find(&v, 0, 0).entries[0].readable());
    assert!(!find(&v, 4096, 0).entries[0].readable());
    let c = find(&v, 512, 0);
    let e = &c.entries[0];
    assert_eq!(e.fragment_count(), 2);
    let data = read_range(&mut Cursor::new(&v), e, 507, 10, &AtomicBool::new(false)).unwrap();
    assert_eq!(data, b"AAAAABBBBB");
}
#[test]
fn compressed_run_with_sparse_tail() {
    let v = record(2);
    let c = find(&v, 512, 0);
    let e = &c.entries[0];
    let data = preview(&mut Cursor::new(&v), e, 40, &AtomicBool::new(false)).unwrap();
    assert_eq!(data, b"abcabcabc");
    assert_eq!(
        read_range(&mut Cursor::new(&v), e, 2, 5, &AtomicBool::new(false)).unwrap(),
        b"cabca"
    );
}
#[test]
fn record_crosses_search_chunk() {
    let v = record(0);
    let mut image = vec![0u8; (4 << 20) - 512];
    image.extend_from_slice(&v[512..1536]);
    let c = find(&image, 0, 0);
    assert_eq!(c.entries.len(), 1);
    assert_eq!(c.entries[0].metadata_offset, Some((4 << 20) - 512));
}
