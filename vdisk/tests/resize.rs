use std::io::{self, Read, Seek, SeekFrom, Write};
use tempfile::tempfile;
use vdisk::{convert, resize, Disk, Format};

const M: usize = 1 << 20;

fn source(bytes: &[u8], sector: u32) -> Disk {
    let mut src = tempfile().unwrap();
    src.write_all(bytes).unwrap();
    Disk::raw_sector(src, sector).unwrap()
}

fn check(mut image: Disk, old: &[u8], new_len: usize) {
    assert_eq!(image.len(), new_len as u64);
    let mut compare = vec![0u8; 32731];
    for part in old.chunks(compare.len()) {
        image.read_exact(&mut compare[..part.len()]).unwrap();
        assert!(part == &compare[..part.len()]);
    }
    let mut extra = 0;
    loop {
        let n = image.read(&mut compare).unwrap();
        if n == 0 {
            break;
        }
        assert!(compare[..n].iter().all(|&v| v == 0));
        extra += n;
    }
    assert_eq!(extra, new_len - old.len());
}

#[test]
fn expansion_keeps_all_bytes_and_zeros_only_the_tail() {
    let mut original = vec![0x72; 2 * M + 512];
    original[0] = 0x31;
    original[M..2 * M].fill(0);
    original[2 * M + 511] = 0x2a;
    let mut src = source(&original, 512);
    for kind in Format::OUTPUTS {
        let mut out = tempfile().unwrap();
        let target = 3 * M + 4096;
        let mut done = vec![];
        src.seek(SeekFrom::End(0)).unwrap();
        resize(
            &mut src,
            &mut out,
            kind,
            "disk.vmdk",
            target as u64,
            |n, t| {
                assert_eq!(t, target as u64);
                done.push(n);
                true
            },
        )
        .unwrap();
        assert!(done.windows(2).all(|p| p[0] <= p[1]));
        assert_eq!(done.first(), Some(&0));
        assert_eq!(done.last(), Some(&(target as u64)));
        check(Disk::from_file(out).unwrap(), &original, target);
    }
    src.rewind().unwrap();
    let mut actual = Vec::new();
    src.read_to_end(&mut actual).unwrap();
    assert!(original == actual);
}

#[test]
fn sparse_rewrite_recovers_allocated_zero_blocks() {
    let mut tmp = tempfile().unwrap();
    let mut source = source(&vec![0x58; 6 * M], 512);
    convert(
        &mut source,
        (6 * M) as u64,
        &mut tmp,
        Format::Vdi,
        |_, _| true,
    )
    .unwrap();
    // Make two whole VDI blocks allocated but logically zero (test image only).
    let n = tmp.metadata().unwrap().len();
    tmp.seek(SeekFrom::End(-((2 * M) as i64))).unwrap();
    tmp.write_all(&vec![0; 2 * M]).unwrap();
    let mut src = Disk::from_file(tmp).unwrap();
    let mut out = tempfile().unwrap();
    resize(
        &mut src,
        &mut out,
        Format::Vdi,
        "small.vdi",
        (6 * M) as u64,
        |_, _| true,
    )
    .unwrap();
    assert_eq!(out.metadata().unwrap().len() + 2 * M as u64, n);
    check(Disk::from_file(out).unwrap(), &vec![0x58; 4 * M], 6 * M);
}

#[test]
fn growth_preserves_4kn_and_avoids_visiting_a_large_zero_tail() {
    let bytes = vec![0xbc; 4096];
    let mut disk = source(&bytes, 4096);
    let mut out = tempfile().unwrap();
    let len = 1u64 << 40;
    let mut calls = 0;
    resize(
        &mut disk,
        &mut out,
        Format::Vhdx,
        "big.vhdx",
        len,
        |_, _| {
            calls += 1;
            calls <= 3
        },
    )
    .unwrap();
    assert!(out.metadata().unwrap().len() < 12 * M as u64);
    let mut big = Disk::from_file(out).unwrap();
    assert_eq!(big.sector_size(), 4096);
    assert_eq!(big.len(), len);
    let mut buf = [0; 4096];
    big.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[..], bytes.as_slice());
    for start in [4096, (1 << 35) - 6, len - 4096] {
        big.seek(SeekFrom::Start(start)).unwrap();
        big.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [0; 4096]);
    }
    let mut out = tempfile().unwrap();
    assert!(resize(
        &mut disk,
        &mut out,
        Format::Vdi,
        "invalid.vdi",
        len,
        |_, _| true
    )
    .is_err());
    assert_eq!(out.metadata().unwrap().len(), 0);
}

#[test]
fn shrink_and_nonempty_destinations_are_rejected_and_cancellation_propagates() {
    let mut disk = source(&vec![5; M], 512);
    let mut out = tempfile().unwrap();
    assert!(resize(
        &mut disk,
        &mut out,
        Format::Vhdx,
        "bad.vhdx",
        512,
        |_, _| true
    )
    .is_err());
    assert_eq!(out.metadata().unwrap().len(), 0);
    out.write_all(b"important").unwrap();
    assert!(resize(
        &mut disk,
        &mut out,
        Format::Vhdx,
        "old.vhdx",
        M as u64,
        |_, _| true
    )
    .is_err());
    out.rewind().unwrap();
    let mut result = String::new();
    out.read_to_string(&mut result).unwrap();
    assert_eq!(result, "important");
    let mut temp = tempfile().unwrap();
    let err = resize(
        &mut disk,
        &mut temp,
        Format::Qcow2,
        "cancel.qcow2",
        2 * M as u64,
        |n, _| n == 0,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn compressed_and_uncompressed_clusters_and_damaged_deflate() {
    let mut bytes = vec![0x93; M + 512];
    bytes[16384..(M / 2)].fill(0);
    let mut state = 37u32;
    for b in &mut bytes[655360..655360 + 16384] {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (state >> 24) as u8;
    }
    let mut disk = source(&bytes, 512);
    let mut out = tempfile().unwrap();
    vdisk::compress_qcow2(&mut disk, &mut out, |_, _| true).unwrap();
    assert!(out.metadata().unwrap().len() < 128 * 1024);
    let view = Disk::from_file(out.try_clone().unwrap()).unwrap();
    check(view, &bytes, bytes.len());
    let field = |file: &mut std::fs::File, offset: u64| {
        let mut raw = [0; 8];
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.read_exact(&mut raw).unwrap();
        u64::from_be_bytes(raw)
    };
    let l1 = field(&mut out, 40);
    let l2 = field(&mut out, l1) & !(1 << 63);
    let compressed = field(&mut out, l2);
    assert_eq!(compressed >> 62, 1);
    let plain = field(&mut out, l2 + 8 * (655360 / 4096));
    assert_eq!(plain >> 62, 2);
    out.seek(SeekFrom::Start(compressed & ((1 << 58) - 1)))
        .unwrap();
    out.write_all(&[0xff; 8]).unwrap();
    let mut damaged = Disk::from_file(out).unwrap();
    assert!(damaged.read_exact(&mut [0; 1]).is_err());
    let mut temp = tempfile().unwrap();
    let err = vdisk::compress_qcow2(&mut disk, &mut temp, |n, _| n == 0).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
}
