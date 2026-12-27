//! A compact HFS+ catalog with separate resource data and a ninth physical
//! data extent. Artificial records exercise paths rarely present on hybrids.
use std::{io::Cursor, sync::atomic::AtomicBool};
use volumes::{export, scan, ScanOptions};
fn p16(b: &mut [u8], i: usize, x: u16) {
    b[i..i + 2].copy_from_slice(&x.to_be_bytes());
}
fn p32(b: &mut [u8], i: usize, x: u32) {
    b[i..i + 4].copy_from_slice(&x.to_be_bytes());
}
fn p64(b: &mut [u8], i: usize, x: u64) {
    b[i..i + 8].copy_from_slice(&x.to_be_bytes());
}

fn fork(b: &mut [u8], pos: usize, n: u64, blocks: u32, runs: &[(u32, u32)]) {
    p64(b, pos, n);
    p32(b, pos + 12, blocks);
    for (i, &(a, len)) in runs.iter().enumerate() {
        p32(b, pos + 16 + i * 8, a);
        p32(b, pos + 20 + i * 8, len);
    }
}
fn tree(b: &mut [u8], at: usize, unit: usize, records: &[Vec<u8>]) {
    let t = &mut b[at..at + unit * 2];
    t[8] = 1;
    p16(t, 10, 3);
    p16(t, 14, 1);
    p32(t, 16, 1);
    p32(t, 20, records.len() as u32);
    p32(t, 24, 1);
    p32(t, 28, 1);
    p16(t, 32, unit as u16);
    p32(t, 36, 2);
    let leaf = &mut t[unit..];
    leaf[8] = 0xff;
    leaf[9] = 1;
    p16(leaf, 10, records.len() as u16);
    let mut pos = 14;
    for (i, r) in records.iter().enumerate() {
        p16(leaf, unit - 2 * (i + 1), pos as u16);
        leaf[pos..pos + r.len()].copy_from_slice(r);
        pos += r.len();
    }
    p16(leaf, unit - 2 * (records.len() + 1), pos as u16);
}
fn catalog(parent: u32, id: u32, name: &str, dir: bool) -> Vec<u8> {
    let text: Vec<u16> = name.encode_utf16().collect();
    let off = 8 + text.len() * 2;
    let mut b = vec![0; off + if dir { 88 } else { 248 }];
    p16(&mut b, 0, (off - 2) as u16);
    p32(&mut b, 2, parent);
    p16(&mut b, 6, text.len() as u16);
    for (i, c) in text.iter().enumerate() {
        p16(&mut b, 8 + i * 2, *c);
    }
    let d = &mut b[off..];
    p16(d, 0, if dir { 1 } else { 2 });
    p32(d, 8, id);
    p32(d, 12, 2_082_844_800 + 1_700_000_000);
    p32(d, 16, 2_082_844_800 + 1_700_000_001);
    p16(d, 42, if dir { 0o040755 } else { 0o100640 });
    if !dir {
        let runs: Vec<_> = (0..8).map(|i| (32 + 2 * i, 1)).collect();
        fork(d, 88, 4200, 9, &runs);
        fork(d, 168, 7, 1, &[(50, 1)]);
    }
    b
}
fn image(hfsx: bool, wrapper: bool) -> Vec<u8> {
    let mut data = vec![0; 64 * 512];
    let head = &mut data[1024..1536];
    head[..2].copy_from_slice(if hfsx { b"HX" } else { b"H+" });
    p16(head, 2, if hfsx { 5 } else { 4 });
    p32(head, 4, 0x100);
    p32(head, 40, 512);
    p32(head, 44, 64);
    fork(head, 192, 2048, 4, &[(6, 4)]);
    fork(head, 272, 4096, 8, &[(12, 8)]);
    let mut extra = vec![0; 76];
    p16(&mut extra, 0, 10);
    p32(&mut extra, 4, 17);
    p32(&mut extra, 8, 8);
    p32(&mut extra, 12, 48);
    p32(&mut extra, 16, 1);
    tree(&mut data, 6 * 512, 1024, &[extra]);
    tree(
        &mut data,
        12 * 512,
        2048,
        &[
            catalog(1, 2, "盘序", true),
            catalog(2, 16, "资料", true),
            catalog(16, 17, "A.txt", false),
        ],
    );
    for i in 0..9 {
        let at = (32 + 2 * i) * 512;
        data[at..at + 512].fill(i as u8);
    }
    data[50 * 512..50 * 512 + 7].copy_from_slice(b"RSRC-OK");
    if wrapper {
        let mut out = vec![0; 2048];
        let m = &mut out[1024..];
        m[..2].copy_from_slice(b"BD");
        p32(m, 20, 512);
        p16(m, 28, 4);
        m[124..126].copy_from_slice(b"H+");
        p16(m, 128, 64);
        out.extend_from_slice(&data);
        out
    } else {
        data
    }
}
#[test]
fn fragmented_hfs_data_and_resource_forks() {
    for (x, w) in [(false, false), (true, false), (false, true)] {
        let bytes = image(x, w);
        let len = bytes.len() as u64;
        let mut disk = Cursor::new(bytes);
        let stop = AtomicBool::new(false);
        let c = scan(&mut disk, 0, len, &ScanOptions::default(), &stop).unwrap();
        assert!(!c.truncated, "{:?}", c.warnings);
        assert_eq!(c.info.fs, if x { "HFSX" } else { "HFS+" });
        assert_eq!(c.info.label, "盘序");
        assert_eq!(c.entries.len(), 3);
        for e in &c.entries[1..] {
            let mut out = Vec::new();
            export(&mut disk, e, &mut out, &stop).unwrap();
            assert_eq!(e.created, "2023-11-14 22:13:20 UTC");
            assert_eq!(e.attributes, "-rw-r----- (0640)");
            match e.path.as_str() {
                "/资料/A.txt" => {
                    assert_eq!(e.fragment_count(), 9);
                    assert_eq!(out, (0..4200).map(|i| (i / 512) as u8).collect::<Vec<_>>());
                }
                "/资料/A.txt:rsrc" => assert_eq!(out, b"RSRC-OK"),
                _ => panic!("{}", e.path),
            }
        }
        let opt = ScanOptions {
            include_streams: false,
            ..Default::default()
        };
        assert_eq!(
            scan(&mut disk, 0, len, &opt, &stop).unwrap().entries.len(),
            2
        );
    }
}

#[test]
fn reject_bad_hfs_extents_and_links() {
    let mut data = image(false, false);
    let len = data.len() as u64;
    let stop = AtomicBool::new(false);
    p32(&mut data, 6 * 512 + 1024 + 14 + 12, 99);
    let c = scan(
        &mut Cursor::new(&data),
        0,
        len,
        &ScanOptions::default(),
        &stop,
    )
    .unwrap();
    assert!(c.truncated && !c.entries[1].readable());
    p32(&mut data, 12 * 512 + 2048, 1);
    assert!(scan(
        &mut Cursor::new(&data),
        0,
        len,
        &ScanOptions::default(),
        &stop
    )
    .is_err());
}
