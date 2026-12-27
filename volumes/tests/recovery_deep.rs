//! Comprehensive synthetic disk-image verification for deep recovery across
//! NTFS (fragmented Data Runs, 0x20 Attribute List, multi-MFT extensions,
//! damaged boot sector remnants, versioned directory reconstruction, orphan
//! grouping, $Bitmap overwrite risk), FAT16/FAT32 (erased LFN checksum
//! inversion & stale-slot filtering, multi-cluster deleted dir, conflict
//! grading), exFAT (inactive 0x05/0x40/0x41 sets, NoFatChain & fragmented FAT
//! chain, Allocation Bitmap risk), and ext4 (inode==0 directory slack,
//! deleted directory inode recovery, extent trees, block bitmap risk).

use std::{io::Cursor, sync::atomic::AtomicBool};
use volumes::*;

fn w16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
fn w32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn w64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn deterministic_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push((x & 0xff) as u8);
    }
    out
}

fn read_all(img: &[u8], entry: &Entry) -> Vec<u8> {
    let stop = AtomicBool::new(false);
    let mut out = Vec::new();
    let n = export(&mut Cursor::new(img), entry, &mut out, &stop).unwrap();
    assert_eq!(n, entry.size);
    out
}

// ============================================================================
// 1. NTFS synthetic volume builder & tests
// ============================================================================

fn encode_ntfs_runs(runs: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev_lcn = 0i64;
    for &(lcn, count) in runs {
        let delta = lcn as i64 - prev_lcn;
        prev_lcn = lcn as i64;
        let len_bytes = if count <= 0xff {
            vec![count as u8]
        } else {
            (count as u16).to_le_bytes().to_vec()
        };
        let off_bytes = if (-128..=127).contains(&delta) {
            vec![delta as i8 as u8]
        } else {
            (delta as i16).to_le_bytes().to_vec()
        };
        let hdr = ((off_bytes.len() as u8) << 4) | (len_bytes.len() as u8);
        out.push(hdr);
        out.extend_from_slice(&len_bytes);
        out.extend_from_slice(&off_bytes);
    }
    out.push(0);
    out
}

fn push_ntfs_resident(rec: &mut [u8], pos: &mut usize, kind: u32, payload: &[u8]) {
    let len = (24 + payload.len()).next_multiple_of(8);
    let a = &mut rec[*pos..*pos + len];
    a.fill(0);
    w32(a, 0, kind);
    w32(a, 4, len as u32);
    a[8] = 0;
    w32(a, 16, payload.len() as u32);
    w16(a, 20, 24);
    a[24..24 + payload.len()].copy_from_slice(payload);
    *pos += len;
}

#[allow(clippy::too_many_arguments)]
fn push_ntfs_nonresident(
    rec: &mut [u8],
    pos: &mut usize,
    kind: u32,
    first_vcn: u64,
    last_vcn: u64,
    allocated: u64,
    size: u64,
    init: u64,
    runs: &[(u64, u64)],
) {
    let encoded = encode_ntfs_runs(runs);
    let len = (64 + encoded.len()).next_multiple_of(8);
    let a = &mut rec[*pos..*pos + len];
    a.fill(0);
    w32(a, 0, kind);
    w32(a, 4, len as u32);
    a[8] = 1;
    w64(a, 16, first_vcn);
    w64(a, 24, last_vcn);
    w16(a, 32, 64);
    w64(a, 40, allocated);
    w64(a, 48, size);
    w64(a, 56, init);
    a[64..64 + encoded.len()].copy_from_slice(&encoded);
    *pos += len;
}

fn ntfs_filename_payload(parent_ref: u64, name: &str) -> Vec<u8> {
    let utf16: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = vec![0u8; 66 + utf16.len()];
    w64(&mut out, 0, parent_ref);
    out[64] = (utf16.len() / 2) as u8;
    out[65] = 3; // Win32 & DOS
    out[66..].copy_from_slice(&utf16);
    out
}

fn ntfs_attr_list_entry(kind: u32, start_vcn: u64, mft_ref: u64) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    w32(&mut e, 0, kind);
    w16(&mut e, 4, 32);
    w64(&mut e, 8, start_vcn);
    w64(&mut e, 16, mft_ref);
    e
}

fn finish_mft_record(
    rec: &mut [u8],
    id: u32,
    seq: u16,
    flags: u16,
    base_ref: u64,
    used_end: usize,
) {
    rec[..4].copy_from_slice(b"FILE");
    w16(rec, 4, 48); // USA offset
    w16(rec, 6, 3); // 1 USN + 2 sectors (1024B)
    w16(rec, 16, seq);
    w16(rec, 18, 1);
    w16(rec, 20, 56); // first attr offset
    w16(rec, 22, flags);
    w32(rec, 28, 1024);
    w64(rec, 32, base_ref);
    w32(rec, 44, id);
    w32(rec, used_end, u32::MAX);
    w32(rec, 24, (used_end + 8) as u32);
    // Apply Update Sequence Array fixups.
    let usn: u16 = 0x1234;
    w16(rec, 48, usn);
    rec[50] = rec[510];
    rec[51] = rec[511];
    rec[52] = rec[1022];
    rec[53] = rec[1023];
    w16(rec, 510, usn);
    w16(rec, 1022, usn);
}

#[test]
fn ntfs_fragmented_attrlist_tree_and_bitmap_risk() {
    const CLUSTER: usize = 4096;
    const CLUSTERS: usize = 256;
    const VOL_LEN: usize = CLUSTER * CLUSTERS;
    const MFT_LCN: u64 = 4;
    const MFT_CLUSTERS: u64 = 16; // 64 records
    const BITMAP_LCN: u64 = 24;

    let mut img = vec![0u8; VOL_LEN];
    // Write NTFS primary and backup boot sector.
    let mut boot = vec![0u8; 512];
    boot[..3].copy_from_slice(&[0xeb, 0x52, 0x90]);
    boot[3..11].copy_from_slice(b"NTFS    ");
    w16(&mut boot, 11, 512);
    boot[13] = (CLUSTER / 512) as u8;
    w64(&mut boot, 40, (VOL_LEN / 512) as u64);
    w64(&mut boot, 48, MFT_LCN);
    w64(&mut boot, 56, MFT_LCN);
    boot[64] = (-10i8) as u8; // 1024B records
    w64(&mut boot, 72, 0x1122_3344_5566_7788);
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);
    img[..512].copy_from_slice(&boot);
    img[VOL_LEN - 512..].copy_from_slice(&boot);

    const MFT_BASE: usize = MFT_LCN as usize * CLUSTER;
    fn mft_rec(img: &mut [u8], id: usize) -> &mut [u8] {
        let off = MFT_BASE + id * 1024;
        &mut img[off..off + 1024]
    }

    // #0 $MFT
    {
        let r = mft_rec(&mut img, 0);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "$MFT"));
        push_ntfs_nonresident(
            r,
            &mut p,
            0x80,
            0,
            MFT_CLUSTERS - 1,
            MFT_CLUSTERS * CLUSTER as u64,
            MFT_CLUSTERS * CLUSTER as u64,
            MFT_CLUSTERS * CLUSTER as u64,
            &[(MFT_LCN, MFT_CLUSTERS)],
        );
        finish_mft_record(r, 0, 1, 1, 0, p);
    }
    // #3 $Volume
    {
        let r = mft_rec(&mut img, 3);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "$Volume"));
        let label: Vec<u8> = "NTFSREC".encode_utf16().flat_map(u16::to_le_bytes).collect();
        push_ntfs_resident(r, &mut p, 0x60, &label);
        finish_mft_record(r, 3, 1, 1, 0, p);
    }
    // #5 Root directory
    {
        let r = mft_rec(&mut img, 5);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "."));
        finish_mft_record(r, 5, 5, 3, 0, p);
    }
    // #6 $Bitmap
    {
        let r = mft_rec(&mut img, 6);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "$Bitmap"));
        push_ntfs_nonresident(
            r,
            &mut p,
            0x80,
            0,
            0,
            CLUSTER as u64,
            (CLUSTERS / 8) as u64,
            (CLUSTERS / 8) as u64,
            &[(BITMAP_LCN, 1)],
        );
        finish_mft_record(r, 6, 1, 1, 0, p);
    }

    // Build $Bitmap: mark boot(0), MFT(4..20), bitmap(24) allocated.
    let bm_off = BITMAP_LCN as usize * CLUSTER;
    let mark_alloc = |img: &mut [u8], lcn: usize| {
        img[bm_off + lcn / 8] |= 1u8 << (lcn % 8);
    };
    mark_alloc(&mut img, 0);
    for c in MFT_LCN as usize..(MFT_LCN + MFT_CLUSTERS) as usize {
        mark_alloc(&mut img, c);
    }
    mark_alloc(&mut img, BITMAP_LCN as usize);

    // Deleted directory tree: #30 "/已删项目" (deleted, seq incremented from 2 -> 3)
    // and child #31 "/已删项目/子目录" (deleted, seq incremented from 4 -> 5).
    {
        let r = mft_rec(&mut img, 30);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "已删项目"));
        finish_mft_record(r, 30, 3, 2, 0, p); // flags=2 (dir, deleted)
    }
    {
        let r = mft_rec(&mut img, 31);
        let mut p = 56;
        let parent_30 = (2u64 << 48) | 30; // references seq=2 before deletion incremented to 3
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(parent_30, "子目录"));
        finish_mft_record(r, 31, 5, 2, 0, p);
    }

    // Deleted fragmented 24 KiB file across 6 discontiguous clusters using 0x20 Attribute List
    // and TWO extension records (#33, #34) attached to base #32 (seq=7, deleted).
    let frag_payload = deterministic_bytes(0xCAFE_BABE, 23_500);
    let frag_lcns = [40usize, 52, 44, 68, 55, 72];
    for (i, &lcn) in frag_lcns.iter().enumerate() {
        let start = i * CLUSTER;
        let end = (start + CLUSTER).min(frag_payload.len());
        img[lcn * CLUSTER..lcn * CLUSTER + (end - start)].copy_from_slice(&frag_payload[start..end]);
    }
    let base_32_ref = (7u64 << 48) | 32;
    {
        let r = mft_rec(&mut img, 32);
        let mut p = 56;
        let mut list = Vec::new();
        list.extend_from_slice(&ntfs_attr_list_entry(0x30, 0, base_32_ref));
        list.extend_from_slice(&ntfs_attr_list_entry(0x80, 0, base_32_ref));
        list.extend_from_slice(&ntfs_attr_list_entry(0x80, 2, (7u64 << 48) | 33));
        list.extend_from_slice(&ntfs_attr_list_entry(0x80, 4, (7u64 << 48) | 34));
        push_ntfs_resident(r, &mut p, 0x20, &list);
        let parent_31 = (4u64 << 48) | 31;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(parent_31, "核心报告.bin"));
        // First 2 VCNs in base record (LCN 40, 52)
        push_ntfs_nonresident(
            r,
            &mut p,
            0x80,
            0,
            1,
            6 * CLUSTER as u64,
            frag_payload.len() as u64,
            frag_payload.len() as u64,
            &[(40, 1), (52, 1)],
        );
        finish_mft_record(r, 32, 7, 0, 0, p);
    }
    {
        let r = mft_rec(&mut img, 33);
        let mut p = 56;
        // Next 2 VCNs (2..=3 -> LCN 44, 68)
        push_ntfs_nonresident(r, &mut p, 0x80, 2, 3, 0, 0, 0, &[(44, 1), (68, 1)]);
        finish_mft_record(r, 33, 7, 0, base_32_ref, p);
    }
    {
        let r = mft_rec(&mut img, 34);
        let mut p = 56;
        // Final 2 VCNs (4..=5 -> LCN 55, 72)
        push_ntfs_nonresident(r, &mut p, 0x80, 4, 5, 0, 0, 0, &[(55, 1), (72, 1)]);
        finish_mft_record(r, 34, 7, 0, base_32_ref, p);
    }

    // Partially overwritten deleted file #35 (5 clusters at 90..95, cluster 92 reallocated -> 20% conflict)
    let partial_payload = deterministic_bytes(0x1111_2222, 5 * CLUSTER);
    img[90 * CLUSTER..95 * CLUSTER].copy_from_slice(&partial_payload);
    mark_alloc(&mut img, 92);
    {
        let r = mft_rec(&mut img, 35);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "partial_hit.bin"));
        push_ntfs_nonresident(
            r,
            &mut p,
            0x80,
            0,
            4,
            5 * CLUSTER as u64,
            partial_payload.len() as u64,
            partial_payload.len() as u64,
            &[(90, 5)],
        );
        finish_mft_record(r, 35, 2, 0, 0, p);
    }

    // Heavily overwritten deleted file #36 (4 clusters at 100..104, 3 reallocated -> 75% HighRisk)
    for c in [100usize, 101, 102] {
        mark_alloc(&mut img, c);
    }
    {
        let r = mft_rec(&mut img, 36);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "overwritten.bin"));
        push_ntfs_nonresident(
            r,
            &mut p,
            0x80,
            0,
            3,
            4 * CLUSTER as u64,
            4 * CLUSTER as u64,
            4 * CLUSTER as u64,
            &[(100, 4)],
        );
        finish_mft_record(r, 36, 2, 0, 0, p);
    }

    // Two orphan deleted files sharing missing parent MFT #88 (grouped into /孤立文件/LostDir_88/)
    let orphan_a = b"orphan file A resident content".to_vec();
    let orphan_b = b"orphan file B resident content".to_vec();
    let missing_parent = (1u64 << 48) | 88;
    {
        let r = mft_rec(&mut img, 37);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(missing_parent, "orphan_a.txt"));
        push_ntfs_resident(r, &mut p, 0x80, &orphan_a);
        finish_mft_record(r, 37, 1, 0, 0, p);
    }
    {
        let r = mft_rec(&mut img, 38);
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(missing_parent, "orphan_b.txt"));
        push_ntfs_resident(r, &mut p, 0x80, &orphan_b);
        finish_mft_record(r, 38, 1, 0, 0, p);
    }

    // Also place a conflicting live directory candidate with the SAME id=30 but seq=9
    // in free space to verify remnant versioned DirIndex does NOT drop id=30 seq=3!
    let extra_rec_off = 150 * CLUSTER;
    {
        let r = &mut img[extra_rec_off..extra_rec_off + 1024];
        let mut p = 56;
        push_ntfs_resident(r, &mut p, 0x30, &ntfs_filename_payload(5, "新重用目录"));
        finish_mft_record(r, 30, 9, 3, 0, p);
    }

    // --- Test A: Standard NTFS scan (conservative default allow_overwritten=false) ---
    let stop = AtomicBool::new(false);
    let opt = ScanOptions {
        include_deleted: true,
        ..Default::default()
    };
    let cat = scan(&mut Cursor::new(&img), 0, VOL_LEN as u64, &opt, &stop).unwrap();
    let frag = cat
        .entries
        .iter()
        .find(|e| e.path == "/已删项目/子目录/核心报告.bin")
        .expect("reconstructed deleted tree + fragmented attr-list file");
    assert!(frag.deleted && frag.readable());
    assert_eq!(frag.fragment_count(), 6);
    assert_eq!(frag.recovery.level, RecoveryLevel::Good);
    assert_eq!(frag.recovery.total_units, 6);
    assert_eq!(frag.recovery.conflicted_units, 0);
    assert_eq!(read_all(&img, frag), frag_payload);

    let partial = cat
        .entries
        .iter()
        .find(|e| e.path == "/partial_hit.bin")
        .unwrap();
    assert_eq!(partial.recovery.level, RecoveryLevel::PartialOverwrite);
    assert_eq!(partial.recovery.total_units, 5);
    assert_eq!(partial.recovery.conflicted_units, 1);
    assert!(!partial.readable());

    let heavy = cat
        .entries
        .iter()
        .find(|e| e.path == "/overwritten.bin")
        .unwrap();
    assert_eq!(heavy.recovery.level, RecoveryLevel::HighRisk);
    assert_eq!(heavy.recovery.conflicted_units, 3);
    assert!(!heavy.readable());

    let oa = cat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/LostDir_88/orphan_a.txt")
        .expect("orphan grouped under LostDir_88");
    let ob = cat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/LostDir_88/orphan_b.txt")
        .expect("second orphan grouped under LostDir_88");
    assert_eq!(oa.recovery.level, RecoveryLevel::Good);
    assert_eq!(read_all(&img, oa), orphan_a);
    assert_eq!(read_all(&img, ob), orphan_b);
    assert!(cat.entries.iter().any(|e| e.is_dir && e.path == "/孤立文件/LostDir_88"));

    let summary = cat.recovery_summary();
    assert!(summary.good >= 3);
    assert_eq!(summary.partial_overwrite, 1);
    assert_eq!(summary.high_risk, 1);

    // --- Test B: allow_overwritten=true salvages unoverwritten bytes of partial_hit.bin ---
    let salvage_opt = ScanOptions {
        include_deleted: true,
        allow_overwritten: true,
        ..Default::default()
    };
    let salvage_cat = scan(&mut Cursor::new(&img), 0, VOL_LEN as u64, &salvage_opt, &stop).unwrap();
    let partial_salvage = salvage_cat
        .entries
        .iter()
        .find(|e| e.path == "/partial_hit.bin")
        .unwrap();
    assert!(partial_salvage.readable());
    assert_eq!(partial_salvage.recovery.level, RecoveryLevel::PartialOverwrite);
    assert_eq!(read_all(&img, partial_salvage), partial_payload);

    // --- Test C: Destroy BOTH primary & backup boot sectors and run scan_ntfs_remnants ---
    // Verify: extension records (#33, #34) merge cleanly, versioned DirIndex resolves
    // /已删项目/子目录/核心报告.bin despite duplicate id=30 seq=9, and auto-discovered $Bitmap
    // still grades partial_hit.bin and overwritten.bin accurately!
    let mut damaged = img.clone();
    damaged[..512].fill(0);
    damaged[VOL_LEN - 512..].fill(0);
    let rem = scan_ntfs_remnants(
        &mut Cursor::new(&damaged),
        0,
        VOL_LEN as u64,
        0, // infer cluster size from $MFT self-description!
        0,
        &opt,
        &stop,
        |_, _| {},
    )
    .unwrap();
    assert_eq!(rem.info.block_size, CLUSTER as u32);
    let rem_frag = rem
        .entries
        .iter()
        .find(|e| e.path == "/已删项目/子目录/核心报告.bin")
        .expect("remnant scan must merge extension records & resolve versioned dir");
    assert_eq!(rem_frag.recovery.level, RecoveryLevel::Good);
    assert_eq!(read_all(&damaged, rem_frag), frag_payload);

    let rem_partial = rem
        .entries
        .iter()
        .find(|e| e.path == "/partial_hit.bin")
        .unwrap();
    assert_eq!(rem_partial.recovery.level, RecoveryLevel::PartialOverwrite);
    assert_eq!(rem_partial.recovery.conflicted_units, 1);
}

// ============================================================================
// 2. FAT16 / FAT32 deleted LFN checksum inversion & conflict grading test
// ============================================================================

fn lfn_checksum(short11: &[u8; 11]) -> u8 {
    short11
        .iter()
        .fold(0u8, |a, &b| a.rotate_right(1).wrapping_add(b))
}

fn make_lfn_slots(name: &str, checksum: u8, erased: bool) -> Vec<[u8; 32]> {
    let mut chars: Vec<u16> = name.encode_utf16().collect();
    chars.push(0);
    while !chars.len().is_multiple_of(13) {
        chars.push(0xffff);
    }
    let chunks: Vec<&[u16]> = chars.chunks(13).collect();
    let mut slots = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate().rev() {
        let mut slot = [0u8; 32];
        slot[0] = if erased {
            0xe5
        } else {
            (idx + 1) as u8 | if idx + 1 == chunks.len() { 0x40 } else { 0 }
        };
        slot[11] = 0x0f;
        slot[13] = checksum;
        let positions = [1usize, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (&pos, &ch) in positions.iter().zip(chunk.iter()) {
            w16(&mut slot, pos, ch);
        }
        slots.push(slot);
    }
    slots
}

#[test]
fn fat16_deleted_lfn_checksum_inversion_and_conflict_grading() {
    // Minimal FAT16: 512B sector, 1 sector/cluster, 5000 clusters (> 4085 -> FAT16)
    const BPS: usize = 512;
    const RESERVED: usize = 1;
    const FAT_SECTORS: usize = 20; // 20*512 = 10240 bytes -> 5120 FAT16 entries
    const ROOT_ENTRIES: usize = 64; // 4 sectors
    const DATA_SECTOR: usize = RESERVED + 2 * FAT_SECTORS + (ROOT_ENTRIES * 32) / BPS;
    const TOTAL_SECTORS: usize = DATA_SECTOR + 4200;
    let mut img = vec![0u8; TOTAL_SECTORS * BPS];

    img[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    img[3..11].copy_from_slice(b"MSDOS5.0");
    w16(&mut img, 11, BPS as u16);
    img[13] = 1;
    w16(&mut img, 14, RESERVED as u16);
    img[16] = 2;
    w16(&mut img, 17, ROOT_ENTRIES as u16);
    w16(&mut img, 19, TOTAL_SECTORS as u16);
    img[21] = 0xf8;
    w16(&mut img, 22, FAT_SECTORS as u16);
    img[38] = 0x29;
    img[43..54].copy_from_slice(b"FAT16REC   ");
    img[54..62].copy_from_slice(b"FAT16   ");
    img[510..512].copy_from_slice(&[0x55, 0xaa]);

    let set_fat16 = |img: &mut [u8], cl: usize, val: u16| {
        for f in 0..2 {
            let off = (RESERVED + f * FAT_SECTORS) * BPS + cl * 2;
            w16(img, off, val);
        }
    };
    set_fat16(&mut img, 0, 0xfff8);
    set_fat16(&mut img, 1, 0xffff);

    let root_off = (RESERVED + 2 * FAT_SECTORS) * BPS;
    let mut slot_pos = root_off;
    let mut push_slot = |img: &mut [u8], s: &[u8; 32]| {
        img[slot_pos..slot_pos + 32].copy_from_slice(s);
        slot_pos += 32;
    };

    // 1) Inject 2 stale erased LFN slots from a completely different earlier file
    for s in make_lfn_slots("stale_unrelated_name.tmp", 0x99, true) {
        push_slot(&mut img, &s);
    }

    // 2) Immediately followed by deleted file "年度财务审计报告2026.xlsx" with real short name "REPORT~1XLS"
    let short_real = *b"REPORT~1XLS";
    let sum = lfn_checksum(&short_real);
    for s in make_lfn_slots("年度财务审计报告2026.xlsx", sum, true) {
        push_slot(&mut img, &s);
    }
    let payload_good = deterministic_bytes(0xFA16_0001, 1400); // 3 clusters (10, 11, 12)
    let cl_off = |c: usize| (DATA_SECTOR + (c - 2)) * BPS;
    img[cl_off(10)..cl_off(10) + payload_good.len()].copy_from_slice(&payload_good);
    let mut short_slot = [0u8; 32];
    short_slot[..11].copy_from_slice(&short_real);
    short_slot[0] = 0xe5; // erased first byte 'R'
    short_slot[11] = 0x20;
    w16(&mut short_slot, 26, 10);
    w32(&mut short_slot, 28, payload_good.len() as u32);
    push_slot(&mut img, &short_slot);

    // 3) Deleted 4-cluster file with 1 cluster (22) reallocated -> PartialOverwrite (25%)
    let payload_part = deterministic_bytes(0xFA16_0002, 4 * BPS);
    img[cl_off(20)..cl_off(20) + payload_part.len()].copy_from_slice(&payload_part);
    set_fat16(&mut img, 22, 0xffff);
    let mut s_part = [0u8; 32];
    s_part[..11].copy_from_slice(b"\xe5ARTIAL BIN");
    s_part[11] = 0x20;
    w16(&mut s_part, 26, 20);
    w32(&mut s_part, 28, payload_part.len() as u32);
    push_slot(&mut img, &s_part);

    // 4) Deleted 4-cluster file with 3 clusters reallocated -> HighRisk (75%)
    for c in [30usize, 31, 32] {
        set_fat16(&mut img, c, 0xffff);
    }
    let mut s_high = [0u8; 32];
    s_high[..11].copy_from_slice(b"\xe5EAVY   BIN");
    s_high[11] = 0x20;
    w16(&mut s_high, 26, 30);
    w32(&mut s_high, 28, (4 * BPS) as u32);
    push_slot(&mut img, &s_high);

    // 5) Deleted 2-cluster subdirectory starting at cluster 40..41 with a deleted file in cluster 41!
    let mut s_dir = [0u8; 32];
    s_dir[..11].copy_from_slice(b"\xe5LDDIR     ");
    s_dir[11] = 0x10;
    w16(&mut s_dir, 26, 40);
    push_slot(&mut img, &s_dir);
    // Fill cluster 40 with 16 dummy erased entries so tail != 0 (triggers multi-cluster dir probe)
    for k in 0..16 {
        let mut dummy = [0u8; 32];
        dummy[..11].copy_from_slice(b"\xe5UM     TXT");
        dummy[11] = 0x20;
        img[cl_off(40) + k * 32..cl_off(40) + (k + 1) * 32].copy_from_slice(&dummy);
    }
    let deep_payload = b"inside second cluster of deleted dir!".to_vec();
    img[cl_off(50)..cl_off(50) + deep_payload.len()].copy_from_slice(&deep_payload);
    let mut s_child = [0u8; 32];
    s_child[..11].copy_from_slice(b"\xe5EEP    TXT");
    s_child[11] = 0x20;
    w16(&mut s_child, 26, 50);
    w32(&mut s_child, 28, deep_payload.len() as u32);
    img[cl_off(41)..cl_off(41) + 32].copy_from_slice(&s_child);

    let stop = AtomicBool::new(false);
    let opt = ScanOptions {
        include_deleted: true,
        ..Default::default()
    };
    let cat = scan(&mut Cursor::new(&img), 0, img.len() as u64, &opt, &stop).unwrap();
    assert_eq!(cat.info.fs, "FAT16");

    let good = cat
        .entries
        .iter()
        .find(|e| e.path == "/年度财务审计报告2026.xlsx")
        .expect("LFN must survive preceding stale LFN slots");
    assert_eq!(good.short_name, "REPORT~1.XLS", "first byte 'R' inverted from LFN checksum");
    assert_eq!(good.recovery.level, RecoveryLevel::Good);
    assert_eq!(read_all(&img, good), payload_good);

    let partial = cat
        .entries
        .iter()
        .find(|e| e.name == "_ARTIAL.BIN")
        .unwrap();
    assert_eq!(partial.recovery.level, RecoveryLevel::PartialOverwrite);
    assert_eq!(partial.recovery.total_units, 4);
    assert_eq!(partial.recovery.conflicted_units, 1);
    assert!(!partial.readable());

    let high = cat
        .entries
        .iter()
        .find(|e| e.name == "_EAVY.BIN")
        .unwrap();
    assert_eq!(high.recovery.level, RecoveryLevel::HighRisk);
    assert_eq!(high.recovery.conflicted_units, 3);

    let child = cat
        .entries
        .iter()
        .find(|e| e.path == "/_LDDIR/_EEP.TXT")
        .expect("deleted file in 2nd cluster of deleted dir");
    assert_eq!(read_all(&img, child), deep_payload);

    // Salvage mode allows reading partial file.
    let salvage_cat = scan(
        &mut Cursor::new(&img),
        0,
        img.len() as u64,
        &ScanOptions {
            include_deleted: true,
            allow_overwritten: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    let p_salvage = salvage_cat
        .entries
        .iter()
        .find(|e| e.name == "_ARTIAL.BIN")
        .unwrap();
    assert!(p_salvage.readable());
    assert_eq!(read_all(&img, p_salvage), payload_part);
}

// ============================================================================
// 3. exFAT inactive directory sets + NoFatChain/FAT chain + Allocation Bitmap
// ============================================================================

fn exfat_name_hash(name: &str) -> u16 {
    let mut h = 0u16;
    for ch in name.to_ascii_uppercase().encode_utf16() {
        for b in ch.to_le_bytes() {
            h = h.rotate_right(1).wrapping_add(b as u16);
        }
    }
    h
}

fn exfat_entry_set(name: &str, start_cluster: u32, size: u64, no_fat: bool, deleted: bool) -> Vec<[u8; 32]> {
    let utf16: Vec<u16> = name.encode_utf16().collect();
    let name_slots = utf16.len().div_ceil(15);
    let mut slots = vec![[0u8; 32]; 2 + name_slots];
    slots[0][0] = 0x85;
    slots[0][1] = (1 + name_slots) as u8;
    w16(&mut slots[0], 4, 0x20); // Archive
    slots[1][0] = 0xc0;
    slots[1][1] = if no_fat { 0x03 } else { 0x01 };
    slots[1][3] = utf16.len() as u8;
    w16(&mut slots[1], 4, exfat_name_hash(name));
    w64(&mut slots[1], 8, size);
    w32(&mut slots[1], 20, start_cluster);
    w64(&mut slots[1], 24, size);
    for (i, chunk) in utf16.chunks(15).enumerate() {
        slots[2 + i][0] = 0xc1;
        for (j, &u) in chunk.iter().enumerate() {
            w16(&mut slots[2 + i], 2 + j * 2, u);
        }
    }
    let mut csum = 0u16;
    for (i, v) in slots.iter().flatten().copied().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        csum = csum.rotate_right(1).wrapping_add(v as u16);
    }
    w16(&mut slots[0], 2, csum);
    if deleted {
        for s in &mut slots {
            s[0] &= 0x7f;
        }
    }
    slots
}

#[test]
fn exfat_inactive_entries_fatchain_and_bitmap_risk() {
    const BPS: usize = 512;
    const CLUSTER: usize = 4096;
    const SPC: usize = CLUSTER / BPS;
    const FAT_OFF_SEC: usize = 24;
    const FAT_LEN_SEC: usize = 8;
    const DATA_OFF_SEC: usize = 32;
    const CLUSTER_COUNT: usize = 64;
    const TOTAL_SECS: usize = DATA_OFF_SEC + CLUSTER_COUNT * SPC;
    let mut img = vec![0u8; TOTAL_SECS * BPS];

    // Primary + Backup exFAT boot regions (12 sectors each)
    let mut boot = vec![0u8; 12 * BPS];
    boot[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
    boot[3..11].copy_from_slice(b"EXFAT   ");
    w64(&mut boot, 72, TOTAL_SECS as u64);
    w32(&mut boot, 80, FAT_OFF_SEC as u32);
    w32(&mut boot, 84, FAT_LEN_SEC as u32);
    w32(&mut boot, 88, DATA_OFF_SEC as u32);
    w32(&mut boot, 92, CLUSTER_COUNT as u32);
    w32(&mut boot, 96, 4); // root cluster = 4
    w32(&mut boot, 100, 0xdead_beef);
    boot[108] = 9; // 512B
    boot[109] = 3; // 8 sectors/cluster = 4096B
    boot[110] = 1; // 1 FAT
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);
    let sum = boot[..11 * BPS]
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(*i, 106 | 107 | 112))
        .fold(0u32, |c, (_, &b)| c.rotate_right(1).wrapping_add(b as u32));
    for chunk in boot[11 * BPS..].chunks_exact_mut(4) {
        chunk.copy_from_slice(&sum.to_le_bytes());
    }
    img[..12 * BPS].copy_from_slice(&boot);
    img[12 * BPS..24 * BPS].copy_from_slice(&boot);

    let set_fat = |img: &mut [u8], c: u32, v: u32| {
        w32(img, FAT_OFF_SEC * BPS + c as usize * 4, v);
    };
    let cl_off = |c: u32| DATA_OFF_SEC * BPS + (c as usize - 2) * CLUSTER;
    set_fat(&mut img, 0, 0xffff_fff8);
    set_fat(&mut img, 1, 0xffff_ffff);
    set_fat(&mut img, 2, 0xffff_ffff); // Bitmap cluster 2
    set_fat(&mut img, 3, 0xffff_ffff); // UpCase cluster 3
    set_fat(&mut img, 4, 0xffff_ffff); // Root dir cluster 4

    // Bitmap in cluster 2: mark clusters 2, 3, 4 allocated (bits 0, 1, 2)
    let bm_base = cl_off(2);
    let mark_bm = |img: &mut [u8], c: u32| {
        let bit = (c - 2) as usize;
        img[bm_base + bit / 8] |= 1u8 << (bit % 8);
    };
    for c in [2, 3, 4] {
        mark_bm(&mut img, c);
    }

    let mut root_pos = cl_off(4);
    let mut push_root = |img: &mut [u8], slot: &[u8; 32]| {
        img[root_pos..root_pos + 32].copy_from_slice(slot);
        root_pos += 32;
    };
    // 0x81 Allocation Bitmap
    let mut s_bm = [0u8; 32];
    s_bm[0] = 0x81;
    w32(&mut s_bm, 20, 2);
    w64(&mut s_bm, 24, (CLUSTER_COUNT / 8) as u64);
    push_root(&mut img, &s_bm);
    // 0x82 UpCase
    let mut s_up = [0u8; 32];
    s_up[0] = 0x82;
    w32(&mut s_up, 20, 3);
    w64(&mut s_up, 24, 256);
    push_root(&mut img, &s_up);

    // 1) Deleted NoFatChain file (contiguous clusters 10..12, all free in bitmap -> Good)
    let contig_data = deterministic_bytes(0xE111, 10_000); // 3 clusters
    img[cl_off(10)..cl_off(10) + contig_data.len()].copy_from_slice(&contig_data);
    for s in exfat_entry_set("deleted_contiguous.bin", 10, contig_data.len() as u64, true, true) {
        push_root(&mut img, &s);
    }

    // 2) Deleted fragmented file with intact FAT chain (20 -> 25 -> 22 -> EOC, all free in bitmap -> Good)
    let frag_data = deterministic_bytes(0xE222, 11_000);
    set_fat(&mut img, 20, 25);
    set_fat(&mut img, 25, 22);
    set_fat(&mut img, 22, 0xffff_ffff);
    img[cl_off(20)..cl_off(20) + CLUSTER].copy_from_slice(&frag_data[..CLUSTER]);
    img[cl_off(25)..cl_off(25) + CLUSTER].copy_from_slice(&frag_data[CLUSTER..2 * CLUSTER]);
    img[cl_off(22)..cl_off(22) + (frag_data.len() - 2 * CLUSTER)]
        .copy_from_slice(&frag_data[2 * CLUSTER..]);
    for s in exfat_entry_set("deleted_fragmented.bin", 20, frag_data.len() as u64, false, true) {
        push_root(&mut img, &s);
    }

    // 3) Deleted NoFatChain file with 1 of 4 clusters marked used in bitmap -> PartialOverwrite
    let part_data = deterministic_bytes(0xE333, 4 * CLUSTER);
    img[cl_off(30)..cl_off(30) + part_data.len()].copy_from_slice(&part_data);
    mark_bm(&mut img, 32);
    for s in exfat_entry_set("partial_exfat.bin", 30, part_data.len() as u64, true, true) {
        push_root(&mut img, &s);
    }

    let stop = AtomicBool::new(false);
    let cat = scan(
        &mut Cursor::new(&img),
        0,
        img.len() as u64,
        &ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    assert_eq!(cat.info.fs, "exFAT");

    let e1 = cat
        .entries
        .iter()
        .find(|e| e.path == "/deleted_contiguous.bin")
        .unwrap();
    assert_eq!(e1.recovery.level, RecoveryLevel::Good);
    assert_eq!(read_all(&img, e1), contig_data);

    let e2 = cat
        .entries
        .iter()
        .find(|e| e.path == "/deleted_fragmented.bin")
        .unwrap();
    assert_eq!(e2.recovery.level, RecoveryLevel::Good);
    assert_eq!(e2.fragment_count(), 3);
    assert_eq!(read_all(&img, e2), frag_data);

    let e3 = cat
        .entries
        .iter()
        .find(|e| e.path == "/partial_exfat.bin")
        .unwrap();
    assert_eq!(e3.recovery.level, RecoveryLevel::PartialOverwrite);
    assert_eq!(e3.recovery.total_units, 4);
    assert_eq!(e3.recovery.conflicted_units, 1);
    assert!(!e3.readable());
}

// ============================================================================
// 4. ext4 directory slack (inode==0), deleted dir inode, extent & bitmap risk
// ============================================================================

fn write_ext4_inode(
    img: &mut [u8],
    inode_table_off: usize,
    id: u32,
    mode: u16,
    links: u16,
    dtime: u32,
    size: u64,
    extents: &[(u32, u16, u64)], // (logical_block, len_blocks, phys_block)
) {
    let off = inode_table_off + (id as usize - 1) * 256;
    let raw = &mut img[off..off + 256];
    raw.fill(0);
    w16(raw, 0, mode);
    w32(raw, 4, size as u32);
    w32(raw, 20, dtime);
    w16(raw, 26, links);
    w32(raw, 32, 0x8_0000); // EXT4_EXTENTS_FL
    w32(raw, 108, (size >> 32) as u32);
    // Extent header at offset 40
    w16(raw, 40, 0xf30a);
    w16(raw, 42, extents.len() as u16);
    w16(raw, 44, 4);
    w16(raw, 46, 0); // depth 0
    for (i, &(logical, len, phys)) in extents.iter().enumerate() {
        let p = 52 + i * 12;
        w32(raw, p, logical);
        w16(raw, p + 4, len);
        w16(raw, p + 6, (phys >> 32) as u16);
        w32(raw, p + 8, phys as u32);
    }
}

fn write_ext4_dirent(buf: &mut [u8], pos: usize, id: u32, rec_len: u16, file_type: u8, name: &str) {
    w32(buf, pos, id);
    w16(buf, pos + 4, rec_len);
    buf[pos + 6] = name.len() as u8;
    buf[pos + 7] = file_type;
    buf[pos + 8..pos + 8 + name.len()].copy_from_slice(name.as_bytes());
}

#[test]
fn ext4_slack_deleted_dir_inode_and_block_bitmap_risk() {
    const BS: usize = 4096;
    const BLOCKS: usize = 128;
    let mut img = vec![0u8; BLOCKS * BS];

    // Superblock at 1024 (block 0)
    let sb = &mut img[1024..2048];
    w32(sb, 0, 64); // s_inodes_count
    w32(sb, 4, BLOCKS as u32); // s_blocks_count
    w32(sb, 20, 0); // s_first_data_block
    w32(sb, 24, 2); // s_log_block_size -> 4096
    w32(sb, 32, BLOCKS as u32); // s_blocks_per_group
    w32(sb, 40, 64); // s_inodes_per_group
    w16(sb, 56, 0xef53);
    w32(sb, 76, 1); // dynamic rev
    w32(sb, 84, 11); // first_ino
    w16(sb, 88, 256); // inode_size
    w32(sb, 96, 0x42); // FILETYPE | EXTENTS
    sb[120..127].copy_from_slice(b"EXT4REC");

    // Group descriptor at block 1
    let gdt = &mut img[BS..BS + 32];
    w32(gdt, 0, 2); // block bitmap = block 2
    w32(gdt, 4, 3); // inode bitmap = block 3
    w32(gdt, 8, 4); // inode table = blocks 4..8 (64*256 = 16384 = 4 blocks)

    let set_bit = |img: &mut [u8], blk: usize, bit: usize| {
        img[blk * BS + bit / 8] |= 1u8 << (bit % 8);
    };
    // Mark metadata + root dir block 10 allocated
    for b in [0, 1, 2, 3, 4, 5, 6, 7, 10] {
        set_bit(&mut img, 2, b);
    }
    for ino in 1..=10 {
        set_bit(&mut img, 3, ino - 1);
    }

    let itab = 4 * BS;
    // Inode 2: root directory at block 10
    write_ext4_inode(&mut img, itab, 2, 0x41ed, 2, 0, BS as u64, &[(0, 1, 10)]);
    // Root directory block: first entry has inode=0 and rec_len=4096, with a
    // deleted entry "slack_secret.bin" (inode 12) hidden in the slack at offset +16!
    {
        let root_blk = &mut img[10 * BS..11 * BS];
        write_ext4_dirent(root_blk, 0, 0, BS as u16, 0, "");
        write_ext4_dirent(root_blk, 16, 12, 32, 1, "slack_secret.bin");
    }

    // Inode 12: deleted file referenced only from inode==0 directory slack (blocks 20, 24)
    let slack_data = deterministic_bytes(0xE4_12, 5500);
    img[20 * BS..20 * BS + BS].copy_from_slice(&slack_data[..BS]);
    img[24 * BS..24 * BS + (slack_data.len() - BS)].copy_from_slice(&slack_data[BS..]);
    write_ext4_inode(
        &mut img,
        itab,
        12,
        0x81a4,
        0,
        1_700_000_000,
        slack_data.len() as u64,
        &[(0, 1, 20), (1, 1, 24)],
    );

    // Inode 15: orphan deleted directory (no pointer from root) holding "in_lost_dir.dat" (inode 16)
    write_ext4_inode(&mut img, itab, 15, 0x41ed, 0, 1_700_000_010, BS as u64, &[(0, 1, 30)]);
    {
        let dir_blk = &mut img[30 * BS..31 * BS];
        write_ext4_dirent(dir_blk, 0, 15, 12, 2, ".");
        write_ext4_dirent(dir_blk, 12, 2, 12, 2, "..");
        write_ext4_dirent(dir_blk, 24, 16, (BS - 24) as u16, 1, "in_lost_dir.dat");
    }
    let lost_dir_data = deterministic_bytes(0xE4_16, 9000); // 3 blocks: 32, 33, 35
    img[32 * BS..32 * BS + 2 * BS].copy_from_slice(&lost_dir_data[..2 * BS]);
    img[35 * BS..35 * BS + (lost_dir_data.len() - 2 * BS)]
        .copy_from_slice(&lost_dir_data[2 * BS..]);
    write_ext4_inode(
        &mut img,
        itab,
        16,
        0x81a4,
        0,
        1_700_000_010,
        lost_dir_data.len() as u64,
        &[(0, 2, 32), (2, 1, 35)],
    );

    // Inode 18: orphan deleted file with 1 of 4 blocks reallocated -> PartialOverwrite (25%)
    let part_ext_data = deterministic_bytes(0xE4_18, 4 * BS);
    img[50 * BS..54 * BS].copy_from_slice(&part_ext_data);
    set_bit(&mut img, 2, 52); // 1 block conflicted
    write_ext4_inode(
        &mut img,
        itab,
        18,
        0x81a4,
        0,
        1_700_000_020,
        part_ext_data.len() as u64,
        &[(0, 4, 50)],
    );

    // Inode 19: orphan deleted file with 3 of 4 blocks reallocated -> HighRisk (75%)
    for b in [60usize, 61, 62] {
        set_bit(&mut img, 2, b);
    }
    write_ext4_inode(
        &mut img,
        itab,
        19,
        0x81a4,
        0,
        1_700_000_030,
        (4 * BS) as u64,
        &[(0, 4, 60)],
    );

    let stop = AtomicBool::new(false);
    let cat = scan(
        &mut Cursor::new(&img),
        0,
        img.len() as u64,
        &ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    assert_eq!(cat.info.fs, "ext4");

    let slack = cat
        .entries
        .iter()
        .find(|e| e.path == "/slack_secret.bin")
        .expect("deleted entry recovered from inode==0 directory slack");
    assert_eq!(slack.recovery.level, RecoveryLevel::Good);
    assert_eq!(slack.fragment_count(), 2);
    assert_eq!(read_all(&img, slack), slack_data);

    let lost_child = cat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/LostDir_15/in_lost_dir.dat")
        .expect("child file reclaimed original filename from deleted directory inode #15");
    assert_eq!(lost_child.recovery.level, RecoveryLevel::Good);
    assert_eq!(read_all(&img, lost_child), lost_dir_data);

    let part = cat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/inode-18")
        .unwrap();
    assert_eq!(part.recovery.level, RecoveryLevel::PartialOverwrite);
    assert_eq!(part.recovery.total_units, 4);
    assert_eq!(part.recovery.conflicted_units, 1);
    assert!(!part.readable());

    let high = cat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/inode-19")
        .unwrap();
    assert_eq!(high.recovery.level, RecoveryLevel::HighRisk);
    assert_eq!(high.recovery.conflicted_units, 3);

    // Salvage mode allows reading partial ext4 file.
    let salvage_cat = scan(
        &mut Cursor::new(&img),
        0,
        img.len() as u64,
        &ScanOptions {
            include_deleted: true,
            allow_overwritten: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    let part_salvage = salvage_cat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/inode-18")
        .unwrap();
    assert!(part_salvage.readable());
    assert_eq!(read_all(&img, part_salvage), part_ext_data);
}

#[test]
fn fat32_high_cluster_lfn_and_ext3_indirect_blocks_recovery() {
    // --- Part A: FAT32 with high-16-bit cluster (> 65535), erased LFN & conflict grading ---
    const BPS: usize = 512;
    const RESERVED: usize = 32;
    const FAT_SECS: usize = 520; // 520*512 / 4 = 66560 FAT32 entries (> 65525 -> FAT32)
    const DATA_SEC: usize = RESERVED + 2 * FAT_SECS;
    const CLUSTERS: usize = 66_000;
    const TOTAL_SECS: usize = DATA_SEC + CLUSTERS;
    let mut fat32 = vec![0u8; TOTAL_SECS * BPS];
    fat32[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    fat32[3..11].copy_from_slice(b"MSDOS5.0");
    w16(&mut fat32, 11, BPS as u16);
    fat32[13] = 1;
    w16(&mut fat32, 14, RESERVED as u16);
    fat32[16] = 2;
    w32(&mut fat32, 32, TOTAL_SECS as u32);
    w32(&mut fat32, 36, FAT_SECS as u32);
    w32(&mut fat32, 44, 2); // root cluster = 2
    fat32[66] = 0x29;
    fat32[71..82].copy_from_slice(b"FAT32REC   ");
    fat32[82..90].copy_from_slice(b"FAT32   ");
    fat32[510..512].copy_from_slice(&[0x55, 0xaa]);

    let set_f32 = |img: &mut [u8], cl: u32, val: u32| {
        for f in 0..2 {
            let off = (RESERVED + f * FAT_SECS) * BPS + cl as usize * 4;
            w32(img, off, val);
        }
    };
    let cl_off = |c: u32| (DATA_SEC + (c as usize - 2)) * BPS;
    set_f32(&mut fat32, 0, 0x0fff_fff8);
    set_f32(&mut fat32, 1, 0x0fff_ffff);
    set_f32(&mut fat32, 2, 0x0fff_ffff); // root dir

    // Deleted file stored at high cluster 0x10100 (65792, exercises high-16-bit cluster field!)
    let hi_cluster: u32 = 0x0001_0100;
    let hi_data = deterministic_bytes(0xFA32_9999, 1200); // 3 clusters
    fat32[cl_off(hi_cluster)..cl_off(hi_cluster) + hi_data.len()].copy_from_slice(&hi_data);

    let short11 = *b"BIGVOL~1BIN";
    let sum = lfn_checksum(&short11);
    let mut rpos = cl_off(2);
    for s in make_lfn_slots("高簇号恢复测试文件.bin", sum, true) {
        fat32[rpos..rpos + 32].copy_from_slice(&s);
        rpos += 32;
    }
    let mut slot = [0u8; 32];
    slot[..11].copy_from_slice(&short11);
    slot[0] = 0xe5;
    slot[11] = 0x20;
    w16(&mut slot, 20, (hi_cluster >> 16) as u16); // high 16 bits
    w16(&mut slot, 26, (hi_cluster & 0xffff) as u16); // low 16 bits
    w32(&mut slot, 28, hi_data.len() as u32);
    fat32[rpos..rpos + 32].copy_from_slice(&slot);

    let stop = AtomicBool::new(false);
    let cat = scan(
        &mut Cursor::new(&fat32),
        0,
        fat32.len() as u64,
        &ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    assert_eq!(cat.info.fs, "FAT32");
    let found = cat
        .entries
        .iter()
        .find(|e| e.path == "/高簇号恢复测试文件.bin")
        .expect("FAT32 high-cluster deleted file with LFN");
    assert_eq!(found.short_name, "BIGVOL~1.BIN");
    assert_eq!(found.recovery.level, RecoveryLevel::Good);
    assert_eq!(read_all(&fat32, found), hi_data);

    // --- Part B: ext3 single-indirect block deleted file recovery & bitmap verification ---
    const BS: usize = 1024;
    const BLOCKS: usize = 128;
    let mut ext3 = vec![0u8; BLOCKS * BS];
    let sb = &mut ext3[1024..2048];
    w32(sb, 0, 32); // inodes
    w32(sb, 4, BLOCKS as u32);
    w32(sb, 20, 1); // first_data_block = 1 for 1024B blocks
    w32(sb, 24, 0); // 1024B blocks
    w32(sb, 32, BLOCKS as u32);
    w32(sb, 40, 32);
    w16(sb, 56, 0xef53);
    w32(sb, 76, 1);
    w32(sb, 84, 11);
    w16(sb, 88, 128);
    w32(sb, 92, 4); // HAS_JOURNAL -> ext3
    w32(sb, 96, 2); // FILETYPE only (classic indirect blocks)
    // Group descriptor at block 2 (offset 2048)
    let gdt = &mut ext3[2 * BS..2 * BS + 32];
    w32(gdt, 0, 3); // block bitmap = block 3
    w32(gdt, 4, 4); // inode bitmap = block 4
    w32(gdt, 8, 5); // inode table = blocks 5..9 (32*128 = 4096B = 4 blocks)
    // Mark metadata + root dir block 10 allocated (bits are relative to first_data_block=1)
    let mark_blk = |img: &mut [u8], blk: usize| {
        let bit = blk - 1;
        img[3 * BS + bit / 8] |= 1u8 << (bit % 8);
    };
    for b in 1..=10 {
        mark_blk(&mut ext3, b);
    }
    for ino in 1..=10usize {
        ext3[4 * BS + (ino - 1) / 8] |= 1u8 << ((ino - 1) % 8);
    }
    // Root inode #2 -> direct block 10
    let itab = 5 * BS;
    let r_off = itab + 128;
    w16(&mut ext3, r_off, 0x41ed);
    w32(&mut ext3, r_off + 4, BS as u32);
    w16(&mut ext3, r_off + 26, 2);
    w32(&mut ext3, r_off + 40, 10);
    write_ext4_dirent(&mut ext3[10 * BS..11 * BS], 0, 2, 12, 2, ".");
    write_ext4_dirent(&mut ext3[10 * BS..11 * BS], 12, 2, (BS - 12) as u16, 2, "..");

    // Deleted inode #12 using 12 direct blocks + 1 single-indirect block (3 extra blocks = 15 KiB)
    let indirect_data = deterministic_bytes(0xE3_12, 15 * BS - 111);
    let data_blocks: [u32; 15] = [
        20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, // 12 direct
        40, 42, 44, // 3 via indirect block #35
    ];
    for (i, &blk) in data_blocks.iter().enumerate() {
        let s = i * BS;
        let e = (s + BS).min(indirect_data.len());
        ext3[blk as usize * BS..blk as usize * BS + (e - s)].copy_from_slice(&indirect_data[s..e]);
    }
    // Write single-indirect pointer block #35
    for (i, &blk) in data_blocks[12..].iter().enumerate() {
        w32(&mut ext3, 35 * BS + i * 4, blk);
    }
    let f_off = itab + 11 * 128;
    w16(&mut ext3, f_off, 0x81a4);
    w32(&mut ext3, f_off + 4, indirect_data.len() as u32);
    w32(&mut ext3, f_off + 20, 1_700_000_050); // dtime != 0, links == 0 -> deleted
    for i in 0..12 {
        w32(&mut ext3, f_off + 40 + i * 4, data_blocks[i]);
    }
    w32(&mut ext3, f_off + 40 + 12 * 4, 35); // i_block[12] = single indirect

    let ecat = scan(
        &mut Cursor::new(&ext3),
        0,
        ext3.len() as u64,
        &ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    assert_eq!(ecat.info.fs, "ext3");
    let rec = ecat
        .entries
        .iter()
        .find(|e| e.path == "/孤立文件/inode-12")
        .expect("ext3 deleted indirect-block file");
    assert_eq!(rec.recovery.level, RecoveryLevel::Good);
    assert_eq!(rec.recovery.total_units, 15);
    assert_eq!(rec.recovery.conflicted_units, 0);
    assert_eq!(read_all(&ext3, rec), indirect_data);
}
