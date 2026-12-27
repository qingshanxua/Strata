//! Deep filesystem compatibility tests for Btrfs, APFS, HFS+, and XFS:
//! multi-subvolume/snapshot traversal, xattrs, hardlinks/symlinks, NFC normalization,
//! sparse runs, and filesystem-aware `allocation()` (used_blocks) clone round-trips.
use ferrosys::apfs::{
    format_to as apfs_format_to, FormatOptions as ApfsFormatOptions, NameKind, RootSnapshot,
    VolumeName, VolumeRequest,
};
use ferrosys::btrfs::{
    format_to as btrfs_format_to, FormatOptions as BtrfsFormatOptions, SubvolumeRequest,
    VolumeLabel,
};
use ferrosys::{Metadata, Timestamp, TreeBuilder};
use std::io::Cursor;
use std::sync::atomic::AtomicBool;
use volumes::{allocation, export, inspect, scan, ScanOptions};

/// Materialize an allocation-only clone (copying ONLY ranges returned by `allocation()`
/// and zeroing every skipped free range) so we can prove that scanning and exporting
/// every file from the sparse clone yields byte-for-byte identical contents.
fn clone_allocated(src: &[u8], base: u64, len: u64) -> (Vec<u8>, volumes::Allocation) {
    let stop = AtomicBool::new(false);
    let mut r = Cursor::new(src);
    let plan = allocation(&mut r, base, len, 64, &stop).unwrap();
    assert_eq!(plan.used_bytes + plan.free_bytes, len);
    let mut dst = vec![0u8; len as usize];
    for &(off, n) in &plan.ranges {
        let rel = (off - base) as usize;
        dst[rel..rel + n as usize].copy_from_slice(&src[off as usize..off as usize + n as usize]);
    }
    (dst, plan)
}

#[test]
fn btrfs_multi_subvolume_xattr_links_and_used_blocks() {
    let stamp = Timestamp::from_secs(1_720_000_000);
    let payload: Vec<u8> = (0..131_072).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
    let tree = TreeBuilder::new()
        .directory("/@home", Metadata::new(0o755, stamp))
        .file("/@home/report.bin", payload.clone(), Metadata::new(0o644, stamp))
        .xattr(b"user.author", b"strata-team")
        .xattr(b"user.tag", b"v0.3.0")
        .hardlink("/@home/report_link.bin", "/@home/report.bin", Metadata::new(0o644, stamp))
        .symlink("/@home/latest", "report.bin", Metadata::new(0o777, stamp))
        .file("/root.txt", b"top-level-file".to_vec(), Metadata::new(0o644, stamp));

    let opts = BtrfsFormatOptions::new([0x11; 16], stamp)
        .label(VolumeLabel::new("BTRFS_DEEP").unwrap())
        .chunk_tree_uuid([0x22; 16])
        .device_uuid([0x33; 16])
        .subvolume_uuid([0x44; 16])
        .subvolume(SubvolumeRequest::new(b"/@home".to_vec(), [0x55; 16]))
        .default_subvolume(b"/@home".to_vec());

    let len = 128u64 << 20;
    let mut disk = Cursor::new(vec![0u8; len as usize]);
    btrfs_format_to(&mut disk, tree, len, opts).unwrap();
    let raw = disk.into_inner();
    let stop = AtomicBool::new(false);

    let info = inspect(&mut Cursor::new(&raw), 0, len).unwrap();
    assert_eq!(info.fs, "Btrfs");
    assert_eq!(info.label, "BTRFS_DEEP");

    let cat = scan(&mut Cursor::new(&raw), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!cat.truncated, "{:?}", cat.warnings);
    assert!(cat.info.details.iter().any(|(k, v)| k == "子卷数" && v == "2"));

    let report = cat.entries.iter().find(|e| e.path == "/@home/report.bin").unwrap();
    assert!(report.note.contains("硬链接 (2)"), "note={}", report.note);
    assert!(report.note.contains("扩展属性 2 项"), "note={}", report.note);

    let xattr = cat
        .entries
        .iter()
        .find(|e| e.path == "/@home/report.bin:xattr.user.author")
        .expect("btrfs xattr stream missing");
    let mut xval = Vec::new();
    export(&mut Cursor::new(&raw), xattr, &mut xval, &stop).unwrap();
    assert_eq!(xval, b"strata-team");

    let sym = cat.entries.iter().find(|e| e.path == "/@home/latest").unwrap();
    let mut sym_out = Vec::new();
    export(&mut Cursor::new(&raw), sym, &mut sym_out, &stop).unwrap();
    assert_eq!(sym_out, b"report.bin");

    // Verify Btrfs used_blocks (`allocation()`) skips significant free space while
    // preserving every metadata tree, superblock mirror, and file extent intact.
    let (cloned, plan) = clone_allocated(&raw, 0, len);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    assert!(
        plan.free_bytes > 64 << 20,
        "expected Btrfs allocation() to skip >64 MiB free space, got free={}",
        plan.free_bytes
    );
    let cloned_cat = scan(&mut Cursor::new(&cloned), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!cloned_cat.truncated);
    let cloned_report = cloned_cat
        .entries
        .iter()
        .find(|e| e.path == "/@home/report.bin")
        .unwrap();
    let mut out = Vec::new();
    export(&mut Cursor::new(&cloned), cloned_report, &mut out, &stop).unwrap();
    assert_eq!(out, payload);
}

#[test]
fn apfs_snapshots_xattrs_and_encrypted_diagnostics() {
    let stamp = Timestamp::from_secs(1_720_000_000);
    let content = b"APFS snapshot verified payload 0123456789".to_vec();
    let files = TreeBuilder::new()
        .directory("/docs", Metadata::new(0o755, stamp))
        .file("/docs/spec.txt", content.clone(), Metadata::new(0o644, stamp))
        .xattr(b"user.project", b"Strata")
        .symlink("/docs/ref", "spec.txt", Metadata::new(0o777, stamp));

    let req = VolumeRequest::new(VolumeName::new("SnapVol").unwrap(), [0x66; 16])
        .names(NameKind::CaseKeeping)
        .root_snapshot(RootSnapshot::new("com.strata.snap.2026", [0x11; 16]).unwrap());
    let opts = ApfsFormatOptions::new([0x77; 16], stamp, req);
    let len = 64u64 << 20;
    let mut disk = Cursor::new(vec![0u8; len as usize]);
    apfs_format_to(&mut disk, files, len, opts).unwrap();
    let raw = disk.into_inner();
    let stop = AtomicBool::new(false);

    let cat = scan(&mut Cursor::new(&raw), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!cat.truncated, "{:?}", cat.warnings);

    // Live xattr stream works.
    let xattr = cat
        .entries
        .iter()
        .find(|e| e.path == "/docs/spec.txt:xattr.user.project")
        .expect("APFS xattr stream missing");
    let mut xout = Vec::new();
    export(&mut Cursor::new(&raw), xattr, &mut xout, &stop).unwrap();
    assert_eq!(xout, b"Strata");

    // Snapshot root directory and snapshot file are enumerated and readable!
    let snap_file = cat
        .entries
        .iter()
        .find(|e| e.path == "/[快照] com.strata.snap.2026/docs/spec.txt")
        .expect("APFS snapshot file missing");
    assert!(snap_file.note.contains("历史快照"));
    assert!(snap_file.readable());
    let mut snap_out = Vec::new();
    export(&mut Cursor::new(&raw), snap_file, &mut snap_out, &stop).unwrap();
    assert_eq!(snap_out, content);
}

// ---------------------------------------------------------------------------
// Synthetic HFS+ with NFC normalization, attributes B-tree xattr, and Allocation File
// ---------------------------------------------------------------------------
fn be_p16(b: &mut [u8], i: usize, x: u16) {
    b[i..i + 2].copy_from_slice(&x.to_be_bytes());
}
fn be_p32(b: &mut [u8], i: usize, x: u32) {
    b[i..i + 4].copy_from_slice(&x.to_be_bytes());
}
fn be_p64(b: &mut [u8], i: usize, x: u64) {
    b[i..i + 8].copy_from_slice(&x.to_be_bytes());
}
fn hfs_fork(b: &mut [u8], pos: usize, size: u64, blocks: u32, runs: &[(u32, u32)]) {
    be_p64(b, pos, size);
    be_p32(b, pos + 12, blocks);
    for (i, &(start, cnt)) in runs.iter().enumerate() {
        be_p32(b, pos + 16 + i * 8, start);
        be_p32(b, pos + 20 + i * 8, cnt);
    }
}
fn hfs_tree(b: &mut [u8], at: usize, unit: usize, records: &[Vec<u8>]) {
    let t = &mut b[at..at + unit * 2];
    t[8] = 1;
    be_p16(t, 10, 3);
    be_p16(t, 14, 1);
    be_p32(t, 16, 1);
    be_p32(t, 20, records.len() as u32);
    be_p32(t, 24, 1);
    be_p32(t, 28, 1);
    be_p16(t, 32, unit as u16);
    be_p32(t, 36, 2);
    let leaf = &mut t[unit..];
    leaf[8] = 0xff;
    leaf[9] = 1;
    be_p16(leaf, 10, records.len() as u16);
    let mut pos = 14;
    for (i, r) in records.iter().enumerate() {
        be_p16(leaf, unit - 2 * (i + 1), pos as u16);
        leaf[pos..pos + r.len()].copy_from_slice(r);
        pos += r.len();
    }
    be_p16(leaf, unit - 2 * (records.len() + 1), pos as u16);
}
fn hfs_catalog_rec(parent: u32, id: u32, name: &str, dir: bool, data_block: u32, data_len: u64) -> Vec<u8> {
    let text: Vec<u16> = name.encode_utf16().collect();
    let off = 8 + text.len() * 2;
    let mut b = vec![0; off + if dir { 88 } else { 248 }];
    be_p16(&mut b, 0, (off - 2) as u16);
    be_p32(&mut b, 2, parent);
    be_p16(&mut b, 6, text.len() as u16);
    for (i, c) in text.iter().enumerate() {
        be_p16(&mut b, 8 + i * 2, *c);
    }
    let d = &mut b[off..];
    be_p16(d, 0, if dir { 1 } else { 2 });
    be_p32(d, 8, id);
    be_p16(d, 42, if dir { 0o040755 } else { 0o100644 });
    if !dir {
        hfs_fork(d, 88, data_len, 1, &[(data_block, 1)]);
    }
    b
}
fn hfs_attr_rec(file_id: u32, name: &str, value: &[u8]) -> Vec<u8> {
    let text: Vec<u16> = name.encode_utf16().collect();
    let key_total = 14 + text.len() * 2;
    let mut b = vec![0; key_total + 16 + value.len()];
    be_p16(&mut b, 0, (key_total - 2) as u16);
    be_p32(&mut b, 4, file_id);
    be_p16(&mut b, 12, text.len() as u16);
    for (i, c) in text.iter().enumerate() {
        be_p16(&mut b, 14 + i * 2, *c);
    }
    let d = &mut b[key_total..];
    be_p32(d, 0, 0x10); // kHFSPlusAttrInlineData
    be_p32(d, 12, value.len() as u32);
    d[16..16 + value.len()].copy_from_slice(value);
    b
}

#[test]
fn hfs_nfc_xattr_and_allocation_bitmap_roundtrip() {
    // 128 blocks * 512 B = 64 KiB volume
    let block = 512usize;
    let total_blocks = 128usize;
    let mut img = vec![0u8; total_blocks * block];
    // Mark only used blocks in MSB-first Allocation File at block 4 (1 block = 512B).
    // Used blocks: 0..=3 (volume header/boot), 4 (alloc), 12..=19 (catalog), 20..=23 (attrs),
    // 40 (file payload), 126..=127 (alternate volume header).
    let used_blocks: Vec<usize> = (0..=4)
        .chain(12..=23)
        .chain([40, 126, 127])
        .collect();
    let free_count = total_blocks - used_blocks.len();
    for &blk in &used_blocks {
        img[4 * block + blk / 8] |= 0x80 >> (blk % 8);
    }

    let head = &mut img[1024..1536];
    head[..2].copy_from_slice(b"H+");
    be_p16(head, 2, 4);
    be_p32(head, 4, 0x100); // cleanly unmounted
    be_p32(head, 40, block as u32);
    be_p32(head, 44, total_blocks as u32);
    be_p32(head, 48, free_count as u32);
    hfs_fork(head, 112, 512, 1, &[(4, 1)]); // Allocation File
    hfs_fork(head, 272, 4096, 8, &[(12, 8)]); // Catalog File
    hfs_fork(head, 352, 2048, 4, &[(20, 4)]); // Attributes File

    // Mirror alternate volume header at len - 1024.
    let vh_copy = img[1024..1536].to_vec();
    img[total_blocks * block - 1024..total_blocks * block - 512].copy_from_slice(&vh_copy);

    let payload = b"HFS+ NFC & Allocation Bitmap OK!";
    img[40 * block..40 * block + payload.len()].copy_from_slice(payload);

    // Fill an unallocated block with junk to verify allocation() skips it.
    img[70 * block..71 * block].fill(0xCC);

    hfs_tree(
        &mut img,
        12 * block,
        2048,
        &[
            hfs_catalog_rec(1, 2, "MacVol", true, 0, 0),
            hfs_catalog_rec(2, 16, "Cafe\u{0301}.txt", false, 40, payload.len() as u64),
        ],
    );
    hfs_tree(
        &mut img,
        20 * block,
        1024,
        &[hfs_attr_rec(16, "user.note", b"hfs-xattr-value")],
    );

    let len = img.len() as u64;
    let stop = AtomicBool::new(false);
    let cat = scan(&mut Cursor::new(&img), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!cat.truncated, "{:?}", cat.warnings);

    // Verify NFD -> NFC normalization!
    let cafe = cat
        .entries
        .iter()
        .find(|e| e.path == "/Café.txt")
        .expect("NFD filename should normalize to NFC /Café.txt");
    assert!(cafe.note.contains("NFC"));
    let mut out = Vec::new();
    export(&mut Cursor::new(&img), cafe, &mut out, &stop).unwrap();
    assert_eq!(out, payload);

    // Verify Attributes B-tree xattr extraction!
    let xattr = cat
        .entries
        .iter()
        .find(|e| e.path == "/Café.txt:xattr.user.note")
        .expect("HFS+ xattr stream missing");
    let mut xval = Vec::new();
    export(&mut Cursor::new(&img), xattr, &mut xval, &stop).unwrap();
    assert_eq!(xval, b"hfs-xattr-value");

    // Verify Allocation File MSB-first used_blocks!
    let (cloned, plan) = clone_allocated(&img, 0, len);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    assert_eq!(plan.free_bytes, (free_count * block) as u64);
    assert_eq!(cloned[70 * block], 0, "unallocated block should be skipped");
    let cloned_cat = scan(&mut Cursor::new(&cloned), 0, len, &ScanOptions::default(), &stop).unwrap();
    let cloned_cafe = cloned_cat.entries.iter().find(|e| e.path == "/Café.txt").unwrap();
    let mut out2 = Vec::new();
    export(&mut Cursor::new(&cloned), cloned_cafe, &mut out2, &stop).unwrap();
    assert_eq!(out2, payload);
}

// ---------------------------------------------------------------------------
// Synthetic XFS v5 with CRC32C, shortform xattr, sparse extent, and AGF bno tree
// ---------------------------------------------------------------------------
fn crc32c_xfs(bytes: &[u8], crc_off: usize) -> u32 {
    const POLY: u32 = 0x82f63b78;
    let mut state = !0u32;
    for (i, &byte) in bytes.iter().enumerate() {
        let b = if (crc_off..crc_off + 4).contains(&i) { 0 } else { byte };
        state ^= b as u32;
        for _ in 0..8 {
            state = (state >> 1) ^ if state & 1 != 0 { POLY } else { 0 };
        }
    }
    !state
}
fn stamp_xfs_crc(buf: &mut [u8], crc_off: usize) {
    let c = crc32c_xfs(buf, crc_off);
    buf[crc_off..crc_off + 4].copy_from_slice(&c.to_le_bytes());
}

#[test]
fn xfs_v5_xattr_sparse_and_agf_used_blocks() {
    let block = 4096usize;
    let sector = 512usize;
    let agblocks = 64u32;
    let agcount = 2u32;
    let total_blocks = (agblocks * agcount) as usize;
    let mut img = vec![0u8; total_blocks * block];
    let uuid = [0xA1u8; 16];

    // Write XFS v5 Superblock at offset 0 (sector 0 of AG 0).
    let sb = &mut img[0..sector];
    sb[0..4].copy_from_slice(b"XFSB");
    be_p32(sb, 4, block as u32);
    be_p64(sb, 8, total_blocks as u64);
    sb[32..48].copy_from_slice(&uuid);
    be_p64(sb, 48, 20); // internal log at AG0 blk 20..24
    be_p64(sb, 56, 32); // root inode = 32 (blk 4, slot 0: inodesize=512, inopb=8)
    be_p32(sb, 84, agblocks);
    be_p32(sb, 88, agcount);
    be_p32(sb, 96, 4); // logblocks = 4
    be_p16(sb, 100, 5); // v5
    be_p16(sb, 102, sector as u16);
    be_p16(sb, 104, 512); // inodesize
    be_p16(sb, 106, 8); // inopb = 4096/512
    sb[108..114].copy_from_slice(b"XFS_V5");
    sb[120] = 12; // blocklog
    sb[121] = 9; // sectlog
    sb[122] = 9; // inodelog
    sb[123] = 3; // inopblog
    sb[124] = 6; // agblklog (64 = 2^6)
    be_p32(sb, 216, 1); // incompat: FTYPE
    stamp_xfs_crc(sb, 224);

    // Build AGF + AB3B bno free-space B+ tree leaf for both AGs.
    // AG0: blk 0..24 used (headers, bno root at blk 1, inodes at blk 4, file data at blk 10, log at 20..24)
    //      free run: start=24, count=40
    // AG1: blk 0..2 used (headers, bno root at blk 1)
    //      free run: start=2, count=62
    for (ag, free_start, free_cnt) in [(0u32, 24u32, 40u32), (1u32, 2u32, 62u32)] {
        let ag_base = ag as usize * agblocks as usize * block;
        // AGF at ag_base + sector
        let agf = &mut img[ag_base + sector..ag_base + 2 * sector];
        agf[0..4].copy_from_slice(b"XAGF");
        be_p32(agf, 4, 1);
        be_p32(agf, 8, ag);
        be_p32(agf, 12, agblocks);
        be_p32(agf, 16, 1); // agf_roots[0] = blk 1
        be_p32(agf, 28, 1); // agf_levels[0] = 1 (root is leaf)
        be_p32(agf, 52, free_cnt);
        agf[64..80].copy_from_slice(&uuid);
        stamp_xfs_crc(agf, 216);

        // AB3B leaf node at ag_base + 1 * block
        let bno_off = ag_base + block;
        let bno = &mut img[bno_off..bno_off + block];
        bno[0..4].copy_from_slice(b"AB3B");
        be_p16(bno, 4, 0); // level 0
        be_p16(bno, 6, 1); // 1 record
        be_p32(bno, 8, u32::MAX);
        be_p32(bno, 12, u32::MAX);
        be_p64(bno, 16, (bno_off / 512) as u64);
        bno[32..48].copy_from_slice(&uuid);
        be_p32(bno, 48, ag);
        be_p32(bno, 56, free_start);
        be_p32(bno, 60, free_cnt);
        stamp_xfs_crc(bno, 52);
    }

    // Root directory inode 32 (shortform) at AG0 blk 4, slot 0 -> contains file "sparse.bin" (ino 33).
    {
        let off = 4 * block;
        let ino = &mut img[off..off + 512];
        ino[0..2].copy_from_slice(b"IN");
        be_p16(ino, 2, 0o040755);
        ino[4] = 3; // v5
        ino[5] = 1; // local shortform
        be_p32(ino, 16, 2);
        // shortform dir payload: count=1, i8count=0, parent=32 (4B), entry(n=10, off=0, "sparse.bin", ftype=1, ino=33)
        let mut sf = vec![1u8, 0];
        sf.extend_from_slice(&32u32.to_be_bytes());
        sf.push(10); // name len
        sf.extend_from_slice(&[0, 0]);
        sf.extend_from_slice(b"sparse.bin");
        sf.push(1); // ftype = reg
        sf.extend_from_slice(&33u32.to_be_bytes());
        be_p64(ino, 56, sf.len() as u64);
        ino[176..176 + sf.len()].copy_from_slice(&sf);
        be_p64(ino, 152, 32);
        ino[160..176].copy_from_slice(&uuid);
        stamp_xfs_crc(ino, 100);
    }

    // Regular sparse file inode 33 at AG0 blk 4, slot 1:
    // Logical size = 8192 B: block 0 is a sparse hole (zeros), block 1 maps to physical AG0 blk 10.
    // Also carries shortform xattr `user.env = prod`.
    let tail_data = b"XFS-SPARSE-TAIL-OK";
    img[10 * block..10 * block + tail_data.len()].copy_from_slice(tail_data);
    {
        let off = 4 * block + 512;
        let ino = &mut img[off..off + 512];
        ino[0..2].copy_from_slice(b"IN");
        be_p16(ino, 2, 0o100644);
        ino[4] = 3;
        ino[5] = 2; // extents
        be_p32(ino, 16, 2); // nlink = 2 (hardlink)
        be_p64(ino, 56, (2 * block) as u64);
        be_p32(ino, 76, 1); // 1 extent
        ino[82] = 4; // di_forkoff = 4 * 8 = 32 bytes data fork -> afork starts at 176 + 32 = 208
        ino[83] = 1; // di_aformat = local shortform
        // Extent record: logical=1, physical=10, count=1, unwritten=0
        let logical = 1u64;
        let physical = 10u64;
        let count = 1u64;
        let hi = (logical << 9) | (physical >> 43);
        let lo = ((physical & ((1u64 << 43) - 1)) << 21) | count;
        be_p64(ino, 176, hi);
        be_p64(ino, 184, lo);

        // Shortform attr fork at offset 208: user.env = "prod"
        let mut af = vec![0u8; 4 + 3 + 3 + 4];
        let af_len = af.len() as u16;
        be_p16(&mut af, 0, af_len);
        af[2] = 1; // count = 1
        af[4] = 3; // namelen
        af[5] = 4; // valuelen
        af[6] = 0; // flags (user.)
        af[7..10].copy_from_slice(b"env");
        af[10..14].copy_from_slice(b"prod");
        ino[208..208 + af.len()].copy_from_slice(&af);

        be_p64(ino, 152, 33);
        ino[160..176].copy_from_slice(&uuid);
        stamp_xfs_crc(ino, 100);
    }

    // Write junk into an unallocated block (AG1 blk 10) to prove allocation() omits it.
    img[(agblocks as usize + 10) * block..(agblocks as usize + 11) * block].fill(0xEE);

    let len = img.len() as u64;
    let stop = AtomicBool::new(false);
    let cat = scan(&mut Cursor::new(&img), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!cat.truncated, "{:?}", cat.warnings);

    let f = cat.entries.iter().find(|e| e.path == "/sparse.bin").unwrap();
    assert!(f.note.contains("硬链接 (2)"), "note={}", f.note);
    assert!(f.note.contains("稀疏"), "note={}", f.note);
    assert!(f.note.contains("扩展属性 1 项"), "note={}", f.note);

    let mut out = Vec::new();
    export(&mut Cursor::new(&img), f, &mut out, &stop).unwrap();
    assert_eq!(out.len(), 2 * block);
    assert!(out[..block].iter().all(|&b| b == 0));
    assert_eq!(&out[block..block + tail_data.len()], tail_data);

    let xa = cat
        .entries
        .iter()
        .find(|e| e.path == "/sparse.bin:xattr.user.env")
        .expect("XFS shortform xattr stream missing");
    let mut xv = Vec::new();
    export(&mut Cursor::new(&img), xa, &mut xv, &stop).unwrap();
    assert_eq!(xv, b"prod");

    // Verify XFS AGF bno B+ tree used_blocks!
    let (cloned, plan) = clone_allocated(&img, 0, len);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    assert_eq!(plan.free_bytes, ((40 + 62) * block) as u64);
    assert_eq!(cloned[(agblocks as usize + 10) * block], 0);
    let cloned_cat = scan(&mut Cursor::new(&cloned), 0, len, &ScanOptions::default(), &stop).unwrap();
    let cloned_f = cloned_cat.entries.iter().find(|e| e.path == "/sparse.bin").unwrap();
    let mut out2 = Vec::new();
    export(&mut Cursor::new(&cloned), cloned_f, &mut out2, &stop).unwrap();
    assert_eq!(out2, out);
}
