//! Strata 0.4.0 Priority A verification suite:
//! - Deleted-file recovery + overwrite conflict grading (`RecoveryHealth`) for all five modern
//!   filesystems: Btrfs, XFS v5, HFS+, APFS, and ReFS v3.
//! - Conservative `allocation()` used-block detection for APFS (SpaceManager) and ReFS (Allocators),
//!   including destructive free-region poisoning round-trip tests proving zero live bytes are skipped.
//!
//! 100% isolated in-memory / temp-image tests. Never touches physical disks.
use ferrosys::{
    apfs::{
        format_to as apfs_format_to,
        ondisk::{
            kind as apfs_kind, seal as apfs_seal, verify as apfs_verify, ContainerSuperblock,
            MapKey, MapValue, Node as ApfsNode, ObjectHeader as ApfsObjHdr, ObjectMap,
            VolumeSuperblock,
        },
        FormatOptions as ApfsFormatOptions, NameKind, VolumeName, VolumeRequest,
    },
    btrfs::{
        format_to as btrfs_format_to,
        ondisk::{Header as BtrfsHeader, RootBackup, BACKUP_ROOTS_OFFSET, SUPER_INFO_SIZE},
        FormatOptions as BtrfsFormatOptions, Volume as BtrfsVolume, VolumeLabel,
    },
    Metadata, Timestamp, TreeBuilder,
};
use std::io::Cursor;
use std::sync::atomic::AtomicBool;
use volumes::{allocation, export, scan, RecoveryLevel, ScanOptions};

// ---------------------------------------------------------------------------
// Shared checksum & endianness helpers
// ---------------------------------------------------------------------------

fn le_p16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn le_p32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn le_p64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn be_p16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn be_p32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn be_p64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

fn crc32c_raw(mut seed: u32, data: &[u8]) -> u32 {
    for &byte in data {
        seed ^= byte as u32;
        for _ in 0..8 {
            seed = (seed >> 1) ^ if seed & 1 != 0 { 0x82f6_3b78 } else { 0 };
        }
    }
    seed
}

fn stamp_xfs_crc(buf: &mut [u8], crc_off: usize) {
    buf[crc_off..crc_off + 4].fill(0);
    let c = !crc32c_raw(!0, buf);
    buf[crc_off..crc_off + 4].copy_from_slice(&c.to_le_bytes());
}

fn crc64_nvme(data: &[u8]) -> u64 {
    let mut state = !0u64;
    for &byte in data {
        state ^= byte as u64;
        for _ in 0..8 {
            state = (state >> 1) ^ if state & 1 != 0 { 0x9a6c_9329_ac4b_c9b5 } else { 0 };
        }
    }
    !state
}

/// Poison every byte NOT retained by `alloc` with `0xA5` in a disposable memory copy.
/// Any subsequent scan + full file export proving 100% byte equality guarantees that
/// `allocation()` never skipped a single required metadata or live-file byte.
fn poison_free_regions(raw: &[u8], alloc: &volumes::Allocation) -> Vec<u8> {
    let mut poisoned = vec![0xA5u8; raw.len()];
    for &(start, len) in &alloc.ranges {
        let s = start as usize;
        let e = (start + len) as usize;
        poisoned[s..e].copy_from_slice(&raw[s..e]);
    }
    poisoned
}

// ---------------------------------------------------------------------------
// 1. Btrfs deleted recovery: Layer 1 (backup_roots) + Layer 2 (unoverwritten leaf)
// ---------------------------------------------------------------------------

#[test]
fn btrfs_deleted_recovery_from_backup_roots_and_unoverwritten_leaf() {
    let stamp = Timestamp::from_secs(1_735_000_000);
    let keep_data = b"BTRFS_KEEP_LIVE_FILE_CONTENT_040".repeat(200);
    let gone_regular = b"BTRFS_DELETED_REGULAR_PAYLOAD_040".repeat(600); // ~19.8 KiB
    let gone_inline = b"BTRFS_DELETED_INLINE_TINY_040".to_vec();

    // Format Generation A (before deletion: contains a_keep + z_gone_regular + z_gone_inline).
    // Ordering `a_keep` first ensures identical inode allocation (ino 258) across both formats,
    // matching real Btrfs monotonic objectid allocation.
    let fsid = [0x31u8; 16];
    let tree_before = TreeBuilder::new()
        .directory("/docs", Metadata::new(0o755, stamp))
        .file("/docs/a_keep.txt", keep_data.clone(), Metadata::new(0o644, stamp))
        .file("/docs/z_gone_regular.bin", gone_regular.clone(), Metadata::new(0o644, stamp))
        .file("/docs/z_gone_inline.txt", gone_inline.clone(), Metadata::new(0o644, stamp));
    let len = 128u64 << 20;
    let opts_a = BtrfsFormatOptions::new(fsid, stamp).label(VolumeLabel::new("BTRFS040").unwrap());
    let mut cur_a = Cursor::new(vec![0u8; len as usize]);
    btrfs_format_to(&mut cur_a, tree_before, len, opts_a).unwrap();
    let raw_a = cur_a.into_inner();

    // Inspect Generation A to locate its FS_TREE leaf block and gone_regular's physical data range.
    let mut vol_a = BtrfsVolume::open(Cursor::new(&raw_a)).unwrap();
    let node_size = vol_a.superblock().nodesize as usize;
    let chunks_a = vol_a.chunk_map().clone();
    let fs_root_a = vol_a
        .tree_roots()
        .unwrap()
        .into_iter()
        .find(|r| r.objectid == 5)
        .unwrap();
    assert_eq!(fs_root_a.level, 0, "small test FS_TREE fits in one leaf");
    let ch_meta_a = chunks_a.chunk_at(fs_root_a.bytenr).unwrap();
    let phys_fs_leaf_a = ch_meta_a.copies[0] + (fs_root_a.bytenr - ch_meta_a.logical);
    let old_leaf_bytes = raw_a[phys_fs_leaf_a as usize..phys_fs_leaf_a as usize + node_size].to_vec();

    // Format Generation B (after deletion: only /docs/a_keep.txt exists, same fsid & layout).
    let tree_after = TreeBuilder::new()
        .directory("/docs", Metadata::new(0o755, stamp))
        .file("/docs/a_keep.txt", keep_data.clone(), Metadata::new(0o644, stamp));
    let opts_b = BtrfsFormatOptions::new(fsid, stamp).label(VolumeLabel::new("BTRFS040").unwrap());
    let mut cur_b = Cursor::new(vec![0u8; len as usize]);
    btrfs_format_to(&mut cur_b, tree_after, len, opts_b).unwrap();
    let mut raw_b = cur_b.into_inner();

    // Raise live superblock generation by +2 so old_leaf (at gen_b - 1) is strictly older,
    // and bump the live ROOT_TREE root block header to match `live_gen`.
    let vol_b = BtrfsVolume::open(Cursor::new(&raw_b)).unwrap();
    let chunks_b = vol_b.chunk_map().clone();
    let live_gen = vol_b.superblock().generation + 2;
    let live_root_logical = vol_b.superblock().root;
    let csum_type = vol_b.superblock().checksum_type().unwrap();
    let meta_uuid_b = vol_b.superblock().metadata_id();
    if let Some(rc) = chunks_b.chunk_at(live_root_logical) {
        let within = live_root_logical - rc.logical;
        for &copy_base in &rc.copies {
            let p = (copy_base + within) as usize;
            let sl = &mut raw_b[p..p + node_size];
            let mut rh = BtrfsHeader::read_from(sl).unwrap();
            rh.generation = live_gen;
            rh.write_to(sl);
            csum_type.seal(sl);
        }
    }

    // Place the deleted file's data into an unallocated region inside B's DATA chunk, and
    // place the historical FS_TREE leaf into an unallocated slot inside B's METADATA chunk.
    let data_chunk_b = chunks_b
        .chunks()
        .iter()
        .find(|c| c.flags.contains(ferrosys::btrfs::ondisk::BlockGroupFlags::DATA))
        .unwrap();
    let meta_chunk_b = chunks_b
        .chunks()
        .iter()
        .find(|c| c.flags.contains(ferrosys::btrfs::ondisk::BlockGroupFlags::METADATA))
        .unwrap();

    // Pick offsets near the end of the DATA and METADATA chunks (strictly unused by live gen B).
    let free_data_within = 2u64 << 20;
    let free_data_logical = data_chunk_b.logical + free_data_within;
    let free_data_phys = data_chunk_b.copies[0] + free_data_within;
    raw_b[free_data_phys as usize..free_data_phys as usize + gone_regular.len()]
        .copy_from_slice(&gone_regular);

    let free_meta_within = 1u64 << 20;
    let hist_leaf_logical = meta_chunk_b.logical + free_meta_within;
    let mut hist_leaf = old_leaf_bytes;
    // Update the historical leaf's header fsid, bytenr, generation (< live_gen), and patch
    // gone_regular's EXTENT_DATA disk_bytenr to point at `free_data_logical`.
    let old_data_off = raw_a
        .windows(32)
        .position(|w| w == &gone_regular[..32])
        .unwrap() as u64;
    let data_chunk_a = chunks_a
        .chunks()
        .iter()
        .find(|c| {
            c.copies
                .iter()
                .any(|&p| old_data_off >= p && old_data_off < p + c.length)
        })
        .unwrap();
    let old_data_logical = data_chunk_a.logical + (old_data_off - data_chunk_a.copies[0]);
    let old_bytes_le = old_data_logical.to_le_bytes();
    let new_bytes_le = free_data_logical.to_le_bytes();
    let pos_in_leaf = hist_leaf
        .windows(8)
        .position(|w| w == old_bytes_le)
        .expect("old extent logical bytenr inside leaf");
    hist_leaf[pos_in_leaf..pos_in_leaf + 8].copy_from_slice(&new_bytes_le);

    let mut hdr = BtrfsHeader::read_from(&hist_leaf).unwrap();
    hdr.fsid = meta_uuid_b;
    hdr.bytenr = hist_leaf_logical;
    hdr.generation = live_gen - 1;
    hdr.write_to(&mut hist_leaf);
    csum_type.seal(&mut hist_leaf);

    // Write historical leaf into all copies of METADATA chunk (handles DUP automatically).
    for &copy_base in &meta_chunk_b.copies {
        let p = (copy_base + free_meta_within) as usize;
        raw_b[p..p + node_size].copy_from_slice(&hist_leaf);
    }

    // Update live superblock generation & install backup_roots[0] pointing to hist_leaf_logical.
    let update_sb = |img: &mut [u8], with_backup: bool| {
        for &mirror in &[65536usize, 64 << 20] {
            if mirror + SUPER_INFO_SIZE > img.len() {
                continue;
            }
            let sb = &mut img[mirror..mirror + SUPER_INFO_SIZE];
            if &sb[64..72] != b"_BHRfS_M" {
                continue;
            }
            le_p64(sb, 72, live_gen);
            let mut br = RootBackup::default();
            if with_backup {
                br.fs_root = hist_leaf_logical;
                br.fs_root_gen = live_gen - 1;
                br.fs_root_level = 0;
            }
            br.write_to(&mut sb[BACKUP_ROOTS_OFFSET..BACKUP_ROOTS_OFFSET + RootBackup::SIZE]);
            csum_type.seal(sb);
        }
    };

    // Case 1: Layer 1 (backup_roots populated)
    update_sb(&mut raw_b, true);
    let stop = AtomicBool::new(false);
    let live_only = scan(&mut Cursor::new(&raw_b), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(!live_only.entries.iter().any(|e| e.name == "z_gone_regular.bin"));

    let del_opt = ScanOptions {
        include_deleted: true,
        ..Default::default()
    };
    let cat1 = scan(&mut Cursor::new(&raw_b), 0, len, &del_opt, &stop).unwrap();
    let e_reg = cat1
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/docs/z_gone_regular.bin")
        .expect("Btrfs backup_roots should recover /docs/z_gone_regular.bin");
    assert_eq!(e_reg.recovery.level, RecoveryLevel::Good);
    assert!(e_reg.readable());
    let mut out_reg = Vec::new();
    export(&mut Cursor::new(&raw_b), e_reg, &mut out_reg, &stop).unwrap();
    assert_eq!(out_reg, gone_regular);

    let e_inl = cat1
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/docs/z_gone_inline.txt")
        .expect("Btrfs backup_roots should recover /docs/z_gone_inline.txt");
    assert_eq!(e_inl.recovery.level, RecoveryLevel::Good);
    let mut out_inl = Vec::new();
    export(&mut Cursor::new(&raw_b), e_inl, &mut out_inl, &stop).unwrap();
    assert_eq!(out_inl, gone_inline);

    // Case 2: Clear backup_roots -> Layer 2 (unoverwritten METADATA leaf scan) still recovers!
    update_sb(&mut raw_b, false);
    let cat2 = scan(&mut Cursor::new(&raw_b), 0, len, &del_opt, &stop).unwrap();
    let e_reg2 = cat2
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/docs/z_gone_regular.bin")
        .expect("Btrfs unoverwritten leaf scan should recover /docs/z_gone_regular.bin");
    assert_eq!(e_reg2.recovery.level, RecoveryLevel::Good);
    let mut out_reg2 = Vec::new();
    export(&mut Cursor::new(&raw_b), e_reg2, &mut out_reg2, &stop).unwrap();
    assert_eq!(out_reg2, gone_regular);
}

// ---------------------------------------------------------------------------
// 2. XFS v5 deleted recovery: stale dir entry + AGI inode + XFS_LI_INODE log item
// ---------------------------------------------------------------------------

#[test]
fn xfs_deleted_recovery_stale_dir_agi_log_and_conflict_grading() {
    let block = 4096usize;
    let sector = 512usize;
    let inodesize = 512usize;
    let agblocks = 256u32; // 1 MiB single AG
    let total_bytes = agblocks as usize * block;
    let mut img = vec![0u8; total_bytes];
    let uuid = [0x5Au8; 16];

    // Layout:
    //  blk 0: SB / AGF / AGI / AGFL
    //  blk 1: AB3B bno free btree root (marks blocks 60..256 as FREE; blocks 0..60 allocated)
    //  blk 2: IAB3 inode btree root (1 chunk starting at ino 32, covering inos 32..95 in blks 4..11)
    //  blk 3: Root directory block (XDB3) containing live `keep.txt` (ino 33) + stale free slots for:
    //         - `gone_agi.bin` (ino 34, unlinked inode still keeping its extent in blk 70 [FREE])
    //         - `gone_log.bin` (ino 35, zeroed inode recovered via internal log XFS_LI_INODE -> blk 80 [FREE])
    //         - `overwritten.bin` (ino 36, log XFS_LI_INODE pointing to blk 25 [ALLOCATED -> HighRisk])
    //  blk 4..11: Inode chunk (inos 32..95; ino 32=root dir, 33=keep, 34=gone_agi, 35=gone_log, 36=overwritten)
    //  blk 20: live `keep.txt` data
    //  blk 25: overwritten block (NOT in free btree -> triggers HighRisk conflict!)
    //  blk 30..46: internal journal (logstart=30, logblocks=16)
    //  blk 70..72: `gone_agi.bin` payload (in FREE range 60..256)
    //  blk 80..82: `gone_log.bin` payload (in FREE range 60..256)

    // Superblock (sector 0)
    {
        let sb = &mut img[0..sector];
        sb[0..4].copy_from_slice(b"XFSB");
        be_p32(sb, 4, block as u32);
        be_p64(sb, 8, agblocks as u64);
        sb[32..48].copy_from_slice(&uuid);
        be_p64(sb, 48, 30); // logstart = blk 30
        be_p64(sb, 56, 32); // rootino = 32
        be_p32(sb, 84, agblocks);
        be_p32(sb, 88, 1); // agcount = 1
        be_p32(sb, 96, 16); // logblocks = 16
        be_p16(sb, 100, 5); // v5
        be_p16(sb, 102, sector as u16);
        be_p16(sb, 104, inodesize as u16);
        be_p16(sb, 106, (block / inodesize) as u16);
        sb[108..116].copy_from_slice(b"XFS040\0\0");
        sb[120] = 12; // blocklog
        sb[121] = 9; // sectlog
        sb[122] = 9; // inodelog
        sb[123] = 3; // inopblog (8 inodes/block)
        sb[124] = 8; // agblklog (256 = 2^8)
        be_p64(sb, 144, 196); // fdblocks
        sb[192] = 0; // dirblklog = 0 (4 KiB dir block)
        be_p32(sb, 216, 1); // ftype=1
        stamp_xfs_crc(sb, 224);
    }

    // AGF (sector 1): free blocks [60..256) = 196 blocks
    {
        let agf = &mut img[sector..sector * 2];
        agf[0..4].copy_from_slice(b"XAGF");
        be_p32(agf, 4, 1);
        be_p32(agf, 8, 0);
        be_p32(agf, 12, agblocks);
        be_p32(agf, 16, 1); // bno root = blk 1
        be_p32(agf, 28, 1); // bno level = 1
        be_p32(agf, 52, 196); // freeblks
        agf[64..80].copy_from_slice(&uuid);
        stamp_xfs_crc(agf, 216);
    }

    // AGI (sector 2): IAB3 root = blk 2
    {
        let agi = &mut img[sector * 2..sector * 3];
        agi[0..4].copy_from_slice(b"XAGI");
        be_p32(agi, 4, 1);
        be_p32(agi, 8, 0);
        be_p32(agi, 12, agblocks);
        be_p32(agi, 16, 64); // count
        be_p32(agi, 20, 2); // root = blk 2
        be_p32(agi, 24, 1); // level = 1
        agi[304..320].copy_from_slice(&uuid);
        stamp_xfs_crc(agi, 320);
    }

    // Block 1: AB3B bno free-space leaf [60, 196)
    {
        let bno = &mut img[block..block * 2];
        bno[0..4].copy_from_slice(b"AB3B");
        be_p16(bno, 4, 0);
        be_p16(bno, 6, 1);
        be_p64(bno, 16, (block / 512) as u64);
        bno[32..48].copy_from_slice(&uuid);
        be_p32(bno, 48, 0);
        be_p32(bno, 56, 60);
        be_p32(bno, 60, 196);
        stamp_xfs_crc(bno, 52);
    }

    // Block 2: IAB3 inode btree leaf (chunk startino=32)
    {
        let iab = &mut img[block * 2..block * 3];
        iab[0..4].copy_from_slice(b"IAB3");
        be_p16(iab, 4, 0);
        be_p16(iab, 6, 1);
        be_p64(iab, 16, (block * 2 / 512) as u64);
        iab[32..48].copy_from_slice(&uuid);
        be_p32(iab, 48, 0);
        be_p32(iab, 56, 32); // startino
        be_p32(iab, 60, 62); // freecount
        be_p64(iab, 64, !0x3u64); // free mask
        stamp_xfs_crc(iab, 52);
    }

    // Block 3: XDB3 root directory block containing `.`, `..`, `keep.txt` (33),
    // and three 0xFFFF stale deleted slots: `gone_agi.bin` (34), `gone_log.bin` (35), `overwritten.bin` (36).
    {
        let dir = &mut img[block * 3..block * 4];
        dir[0..4].copy_from_slice(b"XDB3");
        be_p64(dir, 8, (block * 3 / 512) as u64);
        dir[24..40].copy_from_slice(&uuid);
        be_p64(dir, 40, 32); // owner = root ino 32

        let mut pos = 64usize;
        let write_live = |buf: &mut [u8], pos: &mut usize, ino: u64, name: &[u8], ftype: u8| {
            let start = *pos;
            let len = (11 + name.len() + 1).next_multiple_of(8);
            be_p64(buf, start, ino);
            buf[start + 8] = name.len() as u8;
            buf[start + 9..start + 9 + name.len()].copy_from_slice(name);
            buf[start + 9 + name.len()] = ftype;
            be_p16(buf, start + len - 2, start as u16);
            *pos += len;
        };
        let write_stale = |buf: &mut [u8], pos: &mut usize, ino_lo: u32, name: &[u8], ftype: u8| {
            let start = *pos;
            let len = (11 + name.len() + 1).next_multiple_of(8);
            be_p16(buf, start, 0xffff);
            be_p16(buf, start + 2, len as u16);
            be_p32(buf, start + 4, ino_lo);
            buf[start + 8] = name.len() as u8;
            buf[start + 9..start + 9 + name.len()].copy_from_slice(name);
            buf[start + 9 + name.len()] = ftype;
            be_p16(buf, start + len - 2, start as u16);
            *pos += len;
        };
        write_live(dir, &mut pos, 32, b".", 2);
        write_live(dir, &mut pos, 32, b"..", 2);
        write_live(dir, &mut pos, 33, b"keep.txt", 1);
        write_stale(dir, &mut pos, 34, b"gone_agi.bin", 1);
        write_stale(dir, &mut pos, 35, b"gone_log.bin", 1);
        write_stale(dir, &mut pos, 36, b"overwritten.bin", 1);
        // Trailing empty free slot up to leaf tail (8 bytes)
        let tail_start = block - 8;
        let rem = tail_start - pos;
        be_p16(dir, pos, 0xffff);
        be_p16(dir, pos + 2, rem as u16);
        be_p16(dir, tail_start - 2, pos as u16);
        be_p32(dir, block - 8, 0); // leaf_count = 0
        be_p32(dir, block - 4, 0);
        stamp_xfs_crc(dir, 4);
    }

    let make_bmbt = |logical: u64, phys: u64, count: u64| -> [u8; 16] {
        let mut out = [0u8; 16];
        let hi = (logical << 9) | (phys >> 43);
        let lo = ((phys & ((1u64 << 43) - 1)) << 21) | count;
        be_p64(&mut out, 0, hi);
        be_p64(&mut out, 8, lo);
        out
    };
    let ino_slice = |_img: &mut [u8], id: u64| -> usize {
        ((id >> 3) as usize) * block + ((id & 7) as usize) * inodesize
    };

    // Payloads
    let keep_data = b"XFS_KEEP_LIVE_040".repeat(100);
    let gone_agi_data = b"XFS_DELETED_AGI_INODE_SECRET_040".repeat(200); // 6400 B (2 blocks)
    let gone_log_data = b"XFS_DELETED_LOG_TX_SECRET_040".repeat(250); // 7250 B (2 blocks)
    let conflict_data = b"XFS_OVERWRITTEN_CONFLICT_040".repeat(100); // 2800 B (1 block at blk 25)
    img[20 * block..20 * block + keep_data.len()].copy_from_slice(&keep_data);
    img[25 * block..25 * block + conflict_data.len()].copy_from_slice(&conflict_data);
    img[70 * block..70 * block + gone_agi_data.len()].copy_from_slice(&gone_agi_data);
    img[80 * block..80 * block + gone_log_data.len()].copy_from_slice(&gone_log_data);

    // Inode 32: Root directory (format=2 extents -> blk 3)
    {
        let off = ino_slice(&mut img, 32);
        let ino = &mut img[off..off + inodesize];
        ino[0..2].copy_from_slice(b"IN");
        be_p16(ino, 2, 0o040755);
        ino[4] = 3;
        ino[5] = 2; // extents
        be_p32(ino, 16, 2);
        be_p64(ino, 56, block as u64);
        be_p32(ino, 76, 1);
        ino[176..192].copy_from_slice(&make_bmbt(0, 3, 1));
        be_p64(ino, 152, 32);
        ino[160..176].copy_from_slice(&uuid);
        stamp_xfs_crc(ino, 100);
    }

    // Inode 33: Live `/keep.txt` -> blk 20
    {
        let off = ino_slice(&mut img, 33);
        let ino = &mut img[off..off + inodesize];
        ino[0..2].copy_from_slice(b"IN");
        be_p16(ino, 2, 0o100644);
        ino[4] = 3;
        ino[5] = 2;
        be_p32(ino, 16, 1);
        be_p64(ino, 56, keep_data.len() as u64);
        be_p32(ino, 76, 1);
        ino[176..192].copy_from_slice(&make_bmbt(0, 20, 1));
        be_p64(ino, 152, 33);
        ino[160..176].copy_from_slice(&uuid);
        stamp_xfs_crc(ino, 100);
    }

    // Inode 34: Deleted `/gone_agi.bin` (nlink=0, mode=0o100644, still keeping its extent -> blk 70..72)
    {
        let off = ino_slice(&mut img, 34);
        let ino = &mut img[off..off + inodesize];
        ino[0..2].copy_from_slice(b"IN");
        be_p16(ino, 2, 0o100644);
        ino[4] = 3;
        ino[5] = 2;
        be_p32(ino, 16, 0); // nlink=0 (deleted)
        be_p64(ino, 56, gone_agi_data.len() as u64);
        be_p32(ino, 76, 1);
        ino[176..192].copy_from_slice(&make_bmbt(0, 70, 2));
        be_p64(ino, 152, 34);
        ino[160..176].copy_from_slice(&uuid);
        stamp_xfs_crc(ino, 100);
    }

    // Inodes 35 & 36: Zeroed on disk just like Linux `xfs_ifree` (mode=0, nlink=0, size=0, nextents=0)
    for id in [35u64, 36] {
        let off = ino_slice(&mut img, id);
        let ino = &mut img[off..off + inodesize];
        ino[0..2].copy_from_slice(b"IN");
        ino[4] = 3;
        ino[5] = 2;
        be_p64(ino, 152, id);
        ino[160..176].copy_from_slice(&uuid);
        stamp_xfs_crc(ino, 100);
    }

    // Internal journal (blk 30): commit historical XFS_LI_INODE (0x123b) items for ino 35 (blk 80, FREE)
    // and ino 36 (blk 25, ALLOCATED -> HighRisk).
    let write_log_inode = |img: &mut [u8], at: usize, id: u64, size: u64, phys: u64, cnt: u64| {
        // 56-byte little-endian xfs_inode_log_format
        le_p16(img, at, 0x123b);
        le_p16(img, at + 2, 3); // ilf_size
        le_p32(img, at + 4, 0x5); // XFS_ILOG_CORE | XFS_ILOG_DEXT
        le_p16(img, at + 8, 0);
        le_p16(img, at + 10, 16); // ilf_dsize = 16 bytes (1 extent)
        le_p64(img, at + 16, id);
        // +12 bytes xlog_op_header, then 176-byte little-endian xfs_log_dinode
        let core = at + 56 + 12;
        le_p16(img, core, 0x494e);
        le_p16(img, core + 2, 0o100644);
        img[core + 4] = 3;
        img[core + 5] = 2;
        le_p64(img, core + 56, size);
        le_p32(img, core + 76, 1);
        le_p64(img, core + 152, id);
        img[core + 160..core + 176].copy_from_slice(&uuid);
        // +12 bytes xlog_op_header, then 16-byte big-endian bmbt_rec
        let ext = core + 176 + 12;
        img[ext..ext + 16].copy_from_slice(&make_bmbt(0, phys, cnt));
    };
    write_log_inode(&mut img, 30 * block + 512, 35, gone_log_data.len() as u64, 80, 2);
    write_log_inode(&mut img, 30 * block + 1536, 36, conflict_data.len() as u64, 25, 1);

    let stop = AtomicBool::new(false);
    let live = scan(&mut Cursor::new(&img), 0, total_bytes as u64, &ScanOptions::default(), &stop).unwrap();
    assert_eq!(live.entries.len(), 1);
    assert_eq!(live.entries[0].path, "/keep.txt");

    // Deleted recovery with conservative default (allow_overwritten = false)
    let del_opt = ScanOptions {
        include_deleted: true,
        allow_overwritten: false,
        ..Default::default()
    };
    let cat = scan(&mut Cursor::new(&img), 0, total_bytes as u64, &del_opt, &stop).unwrap();

    let e_agi = cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/gone_agi.bin")
        .expect("XFS AGI deleted file with stale dir name");
    assert_eq!(e_agi.recovery.level, RecoveryLevel::Good);
    assert!(e_agi.readable());
    let mut out = Vec::new();
    export(&mut Cursor::new(&img), e_agi, &mut out, &stop).unwrap();
    assert_eq!(out, gone_agi_data);

    let e_log = cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/gone_log.bin")
        .expect("XFS log-recovered deleted file with stale dir name");
    assert_eq!(e_log.recovery.level, RecoveryLevel::Good);
    assert!(e_log.readable());
    out.clear();
    export(&mut Cursor::new(&img), e_log, &mut out, &stop).unwrap();
    assert_eq!(out, gone_log_data);

    let e_ov = cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/overwritten.bin")
        .expect("XFS overwritten deleted file");
    assert_eq!(e_ov.recovery.level, RecoveryLevel::HighRisk);
    assert!(!e_ov.readable(), "conflicted deleted file must not be attached by default");

    // With allow_overwritten = true, conflicted file becomes salvageable.
    let salvage_opt = ScanOptions {
        include_deleted: true,
        allow_overwritten: true,
        ..Default::default()
    };
    let cat2 = scan(&mut Cursor::new(&img), 0, total_bytes as u64, &salvage_opt, &stop).unwrap();
    let e_ov2 = cat2
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/overwritten.bin")
        .unwrap();
    assert_eq!(e_ov2.recovery.level, RecoveryLevel::HighRisk);
    assert!(e_ov2.readable());
    out.clear();
    export(&mut Cursor::new(&img), e_ov2, &mut out, &stop).unwrap();
    assert_eq!(out, conflict_data);
}

// ---------------------------------------------------------------------------
// 3. HFS+ deleted recovery: active leaf slack + freed leaf node + Allocation bitmap risk
// ---------------------------------------------------------------------------

#[test]
fn hfs_deleted_recovery_slack_freed_leaf_and_allocation_risk() {
    let block = 4096usize;
    let total_blocks = 64u32;
    let total_bytes = total_blocks as usize * block;
    let mut img = vec![0u8; total_bytes];

    // Blocks:
    //  0: volume header (at offset 1024)
    //  1: Allocation File (CNID 6, MSB-first bitmap): blocks 0..10 and 20 allocated; 12..19 and 21..62 FREE
    //  2..5: Catalog B-tree (CNID 4, 3 nodes of 4096 B each: node 0=Header, node 1=Active Leaf, node 2=Freed Leaf)
    //  8: live `/sub/keep.txt`
    //  14..16: deleted `/sub/slack_gone.txt` (FREE in Allocation File -> Good)
    //  20..22: deleted `/freed_conflict.bin` (blk 20 USED, blk 21 FREE -> 50% conflict -> HighRisk)

    // Volume Header at 1024
    {
        let vh = &mut img[1024..1536];
        vh[0..2].copy_from_slice(b"H+");
        be_p16(vh, 2, 4);
        be_p32(vh, 4, 0x0100); // kHFSVolumeUnmountedBit (clean)
        be_p32(vh, 32, 1);
        be_p32(vh, 36, 1);
        be_p32(vh, 40, block as u32);
        be_p32(vh, 44, total_blocks);
        be_p32(vh, 48, 52); // free blocks (64 - 12 used: 0..10, 20, 63)
        // Allocation File fork (112..192) -> blk 1, 1 block
        be_p64(vh, 112, block as u64);
        be_p32(vh, 124, 1);
        be_p32(vh, 128, 1);
        be_p32(vh, 132, 1);
        // Catalog File fork (272..352) -> blk 2, 3 blocks (nodes 0, 1, 2)
        be_p64(vh, 272, (3 * block) as u64);
        be_p32(vh, 284, 3);
        be_p32(vh, 288, 2);
        be_p32(vh, 292, 3);
    }
    let alt = total_bytes - 1024;
    let vh_copy = img[1024..1536].to_vec();
    img[alt..alt + 512].copy_from_slice(&vh_copy);

    // Allocation File (blk 1, MSB-first): mark 0..10, 20, 63 as used
    let mark_hfs_bit = |bm: &mut [u8], blk: usize| {
        bm[blk / 8] |= 0x80u8 >> (blk % 8);
    };
    {
        let bm = &mut img[block..block * 2];
        for b in 0..10 {
            mark_hfs_bit(bm, b);
        }
        mark_hfs_bit(bm, 20);
        mark_hfs_bit(bm, 63);
    }

    let keep_data = b"HFS_KEEP_LIVE_040".repeat(40);
    let slack_data = b"HFS_DELETED_SLACK_SECRET_040".repeat(180); // 5040 B -> 2 blocks (14..16)
    let freed_data = b"HFS_DELETED_FREED_CONFLICT_040".repeat(200); // 6000 B -> 2 blocks (20..22)
    img[8 * block..8 * block + keep_data.len()].copy_from_slice(&keep_data);
    img[14 * block..14 * block + slack_data.len()].copy_from_slice(&slack_data);
    img[20 * block..20 * block + freed_data.len()].copy_from_slice(&freed_data);

    let encode_folder_rec = |parent: u32, cnid: u32, name: &str| -> Vec<u8> {
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let key_len = 6 + u16s.len() * 2;
        let mut r = vec![0u8; 2 + key_len + 88];
        be_p16(&mut r, 0, key_len as u16);
        be_p32(&mut r, 2, parent);
        be_p16(&mut r, 6, u16s.len() as u16);
        for (i, &u) in u16s.iter().enumerate() {
            be_p16(&mut r, 8 + i * 2, u);
        }
        let d = &mut r[2 + key_len..];
        be_p16(d, 0, 1); // Folder
        be_p32(d, 8, cnid);
        be_p32(d, 12, 3_800_000_000);
        be_p32(d, 16, 3_800_000_000);
        be_p16(d, 42, 0o040755);
        r
    };
    let encode_file_rec = |parent: u32, cnid: u32, name: &str, size: u64, start_blk: u32, cnt: u32| -> Vec<u8> {
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let key_len = 6 + u16s.len() * 2;
        let mut r = vec![0u8; 2 + key_len + 248];
        be_p16(&mut r, 0, key_len as u16);
        be_p32(&mut r, 2, parent);
        be_p16(&mut r, 6, u16s.len() as u16);
        for (i, &u) in u16s.iter().enumerate() {
            be_p16(&mut r, 8 + i * 2, u);
        }
        let d = &mut r[2 + key_len..];
        be_p16(d, 0, 2); // File
        be_p32(d, 8, cnid);
        be_p32(d, 12, 3_800_000_000);
        be_p32(d, 16, 3_800_000_000);
        be_p16(d, 42, 0o100644);
        be_p64(d, 88, size);
        be_p32(d, 100, cnt);
        be_p32(d, 104, start_blk);
        be_p32(d, 108, cnt);
        r
    };

    // Catalog Node 0: Header Node (blk 2)
    {
        let n0 = &mut img[2 * block..3 * block];
        n0[8] = 1; // kBTHeaderNode
        be_p16(n0, 10, 3);
        be_p32(n0, 20, 3); // leafRecords = 3 (root, /sub, /sub/keep.txt)
        be_p32(n0, 24, 1); // firstLeafNode = 1
        be_p32(n0, 28, 1); // lastLeafNode = 1 (node 2 is unlinked/freed!)
        be_p16(n0, 32, block as u16); // nodeSize = 4096
        be_p32(n0, 36, 3); // totalNodes = 3
    }

    // Catalog Node 1: Active Leaf Node (blk 3) + slack deleted record `/sub/slack_gone.txt`
    {
        let n1 = &mut img[3 * block..4 * block];
        n1[8] = 0xff;
        n1[9] = 1;
        let recs = [
            encode_folder_rec(1, 2, "HFS040"),
            encode_folder_rec(2, 16, "sub"),
            encode_file_rec(16, 17, "keep.txt", keep_data.len() as u64, 8, 1),
        ];
        be_p16(n1, 10, recs.len() as u16);
        let mut cur = 14usize;
        for (i, rec) in recs.iter().enumerate() {
            be_p16(n1, block - 2 * (i + 1), cur as u16);
            n1[cur..cur + rec.len()].copy_from_slice(rec);
            cur += rec.len();
        }
        be_p16(n1, block - 2 * (recs.len() + 1), cur as u16); // free space offset
        // Write deleted file record directly into the unzeroed slack tail right after `cur`.
        let slack_rec = encode_file_rec(16, 20, "slack_gone.txt", slack_data.len() as u64, 14, 2);
        n1[cur + 4..cur + 4 + slack_rec.len()].copy_from_slice(&slack_rec);
    }

    // Catalog Node 2: Freed/Unlinked Leaf Node (blk 4) holding `/freed_conflict.bin` (CNID 21)
    {
        let n2 = &mut img[4 * block..5 * block];
        n2[8] = 0xff;
        n2[9] = 1;
        let rec = encode_file_rec(2, 21, "freed_conflict.bin", freed_data.len() as u64, 20, 2);
        be_p16(n2, 10, 1);
        be_p16(n2, block - 2, 14);
        n2[14..14 + rec.len()].copy_from_slice(&rec);
        be_p16(n2, block - 4, (14 + rec.len()) as u16);
    }

    let stop = AtomicBool::new(false);
    let del_opt = ScanOptions {
        include_deleted: true,
        allow_overwritten: false,
        ..Default::default()
    };
    let cat = scan(&mut Cursor::new(&img), 0, total_bytes as u64, &del_opt, &stop).unwrap();

    let e_slack = cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/sub/slack_gone.txt")
        .expect("HFS+ active leaf slack should recover /sub/slack_gone.txt");
    assert_eq!(e_slack.recovery.level, RecoveryLevel::Good);
    assert!(e_slack.readable());
    let mut out = Vec::new();
    export(&mut Cursor::new(&img), e_slack, &mut out, &stop).unwrap();
    assert_eq!(out, slack_data);

    let e_freed = cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/freed_conflict.bin")
        .expect("HFS+ freed leaf should recover /freed_conflict.bin");
    assert_eq!(e_freed.recovery.level, RecoveryLevel::HighRisk);
    assert_eq!(e_freed.recovery.conflicted_units, 1);
    assert_eq!(e_freed.recovery.total_units, 2);
    assert!(!e_freed.readable());

    // Salvage with allow_overwritten = true
    let cat2 = scan(
        &mut Cursor::new(&img),
        0,
        total_bytes as u64,
        &ScanOptions {
            include_deleted: true,
            allow_overwritten: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    let e_freed2 = cat2
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/freed_conflict.bin")
        .unwrap();
    assert!(e_freed2.readable());
    out.clear();
    export(&mut Cursor::new(&img), e_freed2, &mut out, &stop).unwrap();
    assert_eq!(out, freed_data);
}

// ---------------------------------------------------------------------------
// 4. APFS: SpaceManager allocation() + historical checkpoint deleted recovery
// ---------------------------------------------------------------------------

#[test]
fn apfs_deleted_recovery_historical_checkpoint_and_used_blocks() {
    let stamp = Timestamp::from_secs(1_735_000_000);
    let keep_data = b"APFS_KEEP_LIVE_DATA_040".repeat(300);
    let gone_data = b"APFS_HIST_CHECKPOINT_DELETED_SECRET_040".repeat(400); // ~15.6 KiB
    let len = 64u64 << 20;
    let container_uuid = [0x88u8; 16];
    let vol_uuid = [0x99u8; 16];

    // Image 1 (older checkpoint XID 1): contains both keep.txt and gone_apfs.bin.
    let files_old = TreeBuilder::new()
        .directory("/docs", Metadata::new(0o755, stamp))
        .file("/docs/keep.txt", keep_data.clone(), Metadata::new(0o644, stamp))
        .file("/docs/gone_apfs.bin", gone_data.clone(), Metadata::new(0o644, stamp));
    let req_old = VolumeRequest::new(VolumeName::new("Apfs040").unwrap(), vol_uuid)
        .names(NameKind::CaseKeeping);
    let mut cur_old = Cursor::new(vec![0u8; len as usize]);
    apfs_format_to(
        &mut cur_old,
        files_old,
        len,
        ApfsFormatOptions::new(container_uuid, stamp, req_old),
    )
    .unwrap();
    let raw_old = cur_old.into_inner();

    // Image 2 (newer checkpoint): contains ONLY keep.txt.
    let files_new = TreeBuilder::new()
        .directory("/docs", Metadata::new(0o755, stamp))
        .file("/docs/keep.txt", keep_data.clone(), Metadata::new(0o644, stamp));
    let req_new = VolumeRequest::new(VolumeName::new("Apfs040").unwrap(), vol_uuid)
        .names(NameKind::CaseKeeping);
    let mut cur_new = Cursor::new(vec![0u8; len as usize]);
    apfs_format_to(
        &mut cur_new,
        files_new,
        len,
        ApfsFormatOptions::new(container_uuid, stamp, req_new),
    )
    .unwrap();
    let mut raw_new = cur_new.into_inner();

    // First verify APFS allocation() on the clean formatted image.
    let stop = AtomicBool::new(false);
    let alloc = allocation(&mut Cursor::new(&raw_new), 0, len, 64, &stop).unwrap();
    assert_eq!(alloc.used_bytes + alloc.free_bytes, len);
    assert!(alloc.warnings.is_empty(), "APFS allocation warnings: {:?}", alloc.warnings);
    assert!(
        alloc.free_bytes > len / 2,
        "64 MiB mostly-empty APFS should report >50% free, got {}",
        alloc.free_bytes
    );
    // Poison all free blocks and prove /docs/keep.txt still exports identically!
    let poisoned = poison_free_regions(&raw_new, &alloc);
    let pcat = scan(&mut Cursor::new(&poisoned), 0, len, &ScanOptions::default(), &stop).unwrap();
    let keep = pcat.entries.iter().find(|e| e.path == "/docs/keep.txt").unwrap();
    let mut back = Vec::new();
    export(&mut Cursor::new(&poisoned), keep, &mut back, &stop).unwrap();
    assert_eq!(back, keep_data);

    // Now graft the older checkpoint (from raw_old, with all its objects relocated to a high free
    // block range `[8000..)` and XID = live_xid - 1? Wait: live_xid is 1, so bump raw_new's live
    // checkpoint XID to 2? Even simpler: keep raw_old's objects at `[8000..)` at XID 1, and in
    // raw_new bump every live object's XID? No, bump raw_new's checkpoint descriptor slot 0 to
    // hold the relocated XID=1 historical NXSB while keeping raw_new's live checkpoint intact at XID=2!)
    // Actually `raw_old` has XID = 1, and `raw_new` also has XID = 1; let's inspect raw_new's XID.
    let bs = 4096usize;
    let b0_new = ContainerSuperblock::read_from(&raw_new[0..bs]).unwrap();
    let desc_base = b0_new.checkpoint.desc_base as usize;
    let desc_blocks = b0_new.checkpoint.desc_blocks as usize;
    assert!(desc_blocks >= 4);

    // Find raw_new's live NXSB block in the descriptor area and find raw_old's NXSB.
    let mut live_nxsb_blk = None;
    for i in 0..desc_blocks {
        let blk = desc_base + i;
        let sl = &raw_new[blk * bs..(blk + 1) * bs];
        if apfs_verify(sl) {
            let h = ApfsObjHdr::read_from(sl).unwrap();
            if h.kind() == apfs_kind::CONTAINER_SUPERBLOCK {
                live_nxsb_blk = Some(blk);
            }
        }
    }
    let live_nxsb_blk = live_nxsb_blk.unwrap();
    let live_sb = ContainerSuperblock::read_from(&raw_new[live_nxsb_blk * bs..(live_nxsb_blk + 1) * bs]).unwrap();
    assert!(live_sb.header.xid >= 1);

    // Find a free descriptor slot to place the historical NXSB (at xid = live_sb.header.xid - 1,
    // or if live_xid == 1 we bump every live block in raw_new? Wait: ferrosys sets live_xid = 1;
    // bumping raw_old's historical xid to 0 is invalid, so let's place historical checkpoint at XID 1
    // and bump raw_new's superblock + checkpoint map + spaceman + omap? Better: check live_sb.header.xid!).
    // Actually ferrosys APFS formatter sets xid = 1; to have XID 1 (old) < XID 2 (live) cleanly,
    // we can simply check `live_sb.header.xid` and bump all verified blocks in `raw_new` whose
    // xid == 1 to xid == 2 (re-sealing Fletcher-64 on each bumped block, plus updating Omap MapKeys!).
    let old_xid = live_sb.header.xid;
    let new_xid = old_xid + 1;
    let total_blks = (len as usize) / bs;
    for blk in 0..total_blks {
        let sl = &mut raw_new[blk * bs..(blk + 1) * bs];
        if !apfs_verify(sl) {
            continue;
        }
        let mut h = ApfsObjHdr::read_from(sl).unwrap();
        if h.xid != old_xid {
            continue;
        }
        // Only bump container superblock, checkpoint maps, and SpaceManager/reaper so Container::open_with
        // selects XID = new_xid cleanly while all existing volume trees with xid <= new_xid stay 100% valid!
        if matches!(
            h.kind(),
            apfs_kind::CONTAINER_SUPERBLOCK
                | apfs_kind::CHECKPOINT_MAP
                | apfs_kind::SPACE_MANAGER
                | apfs_kind::REAPER
        ) {
            h.xid = new_xid;
            h.write_to(sl);
            if h.kind() == apfs_kind::CONTAINER_SUPERBLOCK {
                let mut sb = ContainerSuperblock::read_from(sl).unwrap();
                sb.header.xid = new_xid;
                sb.next_xid = sb.next_xid.max(new_xid + 1);
                sb.write_to(sl);
            }
            apfs_seal(sl);
        }
    }

    // Relocate raw_old's blocks [0..600) into an unused high region `[8000..8600)` of `raw_new`
    // (updating physical block references in the historical NXSB, Omaps, VolumeSuperblock, and FileExtents)
    // so that historical XID 1 points exclusively to free blocks in `raw_new`!
    let shift = 8000u64;
    let old_sb_b0 = ContainerSuperblock::read_from(&raw_old[0..bs]).unwrap();
    // Helper: copy block `src_blk` from raw_old to `src_blk + shift` in raw_new, patching its physical oid if physical.
    let copy_reloc = |dst: &mut [u8], src_blk: u64| -> u64 {
        let new_blk = src_blk + shift;
        dst[new_blk as usize * bs..(new_blk as usize + 1) * bs]
            .copy_from_slice(&raw_old[src_blk as usize * bs..(src_blk as usize + 1) * bs]);
        new_blk
    };

    // Relocate container Omap + its physical B-tree root, volume superblock, volume Omap + tree, FS-tree, and file data!
    let old_comap_blk = old_sb_b0.object_map_oid;
    let old_comap = ObjectMap::read_from(&raw_old[old_comap_blk as usize * bs..]).unwrap();
    let new_comap_blk = copy_reloc(&mut raw_new, old_comap_blk);
    let new_comap_tree_blk = copy_reloc(&mut raw_new, old_comap.tree_oid);

    // Patch container Omap header to point at new_comap_tree_blk (oid = new_comap_blk)
    {
        let sl = &mut raw_new[new_comap_blk as usize * bs..(new_comap_blk as usize + 1) * bs];
        let mut om = ObjectMap::read_from(sl).unwrap();
        om.header.oid = new_comap_blk;
        om.tree_oid = new_comap_tree_blk;
        om.write_to(sl);
        apfs_seal(sl);
    }

    // Parse old container omap tree leaf to locate volume superblock block, relocate it and patch the leaf.
    let mut old_vol_blk = 0u64;
    {
        let sl = &mut raw_new[new_comap_tree_blk as usize * bs..(new_comap_tree_blk as usize + 1) * bs];
        let mut h = ApfsObjHdr::read_from(sl).unwrap();
        h.oid = new_comap_tree_blk;
        h.write_to(sl);
        // Locate volume entry value (MapValue) inside this single-node leaf and shift its address by +shift.
        let copy = sl.to_vec();
        let node = ApfsNode::frame(&copy, ferrosys::apfs::ondisk::EntrySizes { key: 16, value: 16 }).unwrap();
        assert!(node.header().is_leaf());
        for i in 0..node.len() {
            let (k, Some(v)) = node.entry(i).unwrap() else { continue };
            let _mk = MapKey::read_from(k).unwrap();
            let mv = MapValue::read_from(v).unwrap();
            old_vol_blk = mv.address;
            // Patch mv.address (+8 inside v) directly in `sl`
            let v_ptr = v.as_ptr() as usize - copy.as_ptr() as usize;
            le_p64(sl, v_ptr + 8, mv.address + shift);
        }
        apfs_seal(sl);
    }
    assert!(old_vol_blk > 0);
    let old_vsb = VolumeSuperblock::read_from(&raw_old[old_vol_blk as usize * bs..]).unwrap();
    let new_vol_blk = copy_reloc(&mut raw_new, old_vol_blk);
    let new_vomap_blk = copy_reloc(&mut raw_new, old_vsb.object_map_oid);
    let old_vomap = ObjectMap::read_from(&raw_old[old_vsb.object_map_oid as usize * bs..]).unwrap();
    let new_vomap_tree_blk = copy_reloc(&mut raw_new, old_vomap.tree_oid);

    // Patch relocated VolumeSuperblock
    {
        let sl = &mut raw_new[new_vol_blk as usize * bs..(new_vol_blk as usize + 1) * bs];
        let mut vsb = VolumeSuperblock::read_from(sl).unwrap();
        vsb.object_map_oid = new_vomap_blk;
        vsb.write_to(sl);
        apfs_seal(sl);
    }
    // Patch relocated Volume Omap
    {
        let sl = &mut raw_new[new_vomap_blk as usize * bs..(new_vomap_blk as usize + 1) * bs];
        let mut om = ObjectMap::read_from(sl).unwrap();
        om.header.oid = new_vomap_blk;
        om.tree_oid = new_vomap_tree_blk;
        om.write_to(sl);
        apfs_seal(sl);
    }
    // Patch relocated Volume Omap tree leaf: shift every mapped FS-tree node block by +shift and copy those nodes!
    let mut relocated_fs_nodes = Vec::new();
    {
        let sl = &mut raw_new[new_vomap_tree_blk as usize * bs..(new_vomap_tree_blk as usize + 1) * bs];
        let mut h = ApfsObjHdr::read_from(sl).unwrap();
        h.oid = new_vomap_tree_blk;
        h.write_to(sl);
        let copy = sl.to_vec();
        let node = ApfsNode::frame(&copy, ferrosys::apfs::ondisk::EntrySizes { key: 16, value: 16 }).unwrap();
        for i in 0..node.len() {
            let (_, Some(v)) = node.entry(i).unwrap() else { continue };
            let mv = MapValue::read_from(v).unwrap();
            let v_ptr = v.as_ptr() as usize - copy.as_ptr() as usize;
            le_p64(sl, v_ptr + 8, mv.address + shift);
            relocated_fs_nodes.push(mv.address);
        }
        apfs_seal(sl);
    }
    // Copy every FS-tree node + shift its FILE_EXTENT physical_block by +shift and copy the payload blocks!
    for src_node_blk in relocated_fs_nodes {
        let dst_node_blk = copy_reloc(&mut raw_new, src_node_blk);
        let copy = raw_new[dst_node_blk as usize * bs..(dst_node_blk as usize + 1) * bs].to_vec();
        let node = ApfsNode::frame(&copy, ferrosys::apfs::ondisk::EntrySizes { key: 0, value: 0 }).unwrap();
        if node.header().is_leaf() {
            for i in 0..node.len() {
                let (k, Some(v)) = node.entry(i).unwrap() else { continue };
                let kh = ferrosys::apfs::ondisk::KeyHeader::read_from(k).unwrap();
                if kh.kind == ferrosys::apfs::ondisk::record_kind::FILE_EXTENT {
                    let fe = ferrosys::apfs::ondisk::FileExtent::read_from(k, v).unwrap();
                    if fe.physical_block != 0 && fe.length > 0 {
                        let nblks = fe.length.div_ceil(bs as u64);
                        for b in 0..nblks {
                            copy_reloc(&mut raw_new, fe.physical_block + b);
                        }
                        let v_ptr = v.as_ptr() as usize - copy.as_ptr() as usize;
                        let dst_sl = &mut raw_new[dst_node_blk as usize * bs..(dst_node_blk as usize + 1) * bs];
                        le_p64(dst_sl, v_ptr + 8, fe.physical_block + shift);
                    }
                }
            }
            apfs_seal(&mut raw_new[dst_node_blk as usize * bs..(dst_node_blk as usize + 1) * bs]);
        }
    }

    // Write the historical ContainerSuperblock (XID = old_xid) into an unused slot of the descriptor ring.
    let hist_slot = (0..desc_blocks)
        .map(|i| desc_base + i)
        .find(|&blk| !apfs_verify(&raw_new[blk * bs..(blk + 1) * bs]))
        .expect("free slot in APFS checkpoint descriptor area");
    {
        let dst = &mut raw_new[hist_slot * bs..(hist_slot + 1) * bs];
        dst.copy_from_slice(&raw_old[0..bs]);
        let mut hsb = ContainerSuperblock::read_from(dst).unwrap();
        hsb.header.xid = old_xid;
        hsb.object_map_oid = new_comap_blk;
        hsb.write_to(dst);
        apfs_seal(dst);
    }

    // Verify default scan sees only /docs/keep.txt, while include_deleted=true recovers /docs/gone_apfs.bin!
    let live_cat = scan(&mut Cursor::new(&raw_new), 0, len, &ScanOptions::default(), &stop).unwrap();
    assert!(live_cat.entries.iter().any(|e| e.path == "/docs/keep.txt"));
    assert!(!live_cat.entries.iter().any(|e| e.path == "/docs/gone_apfs.bin"));

    let del_cat = scan(
        &mut Cursor::new(&raw_new),
        0,
        len,
        &ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    let e_gone = del_cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/docs/gone_apfs.bin")
        .expect("APFS historical checkpoint should recover /docs/gone_apfs.bin");
    assert_eq!(e_gone.recovery.level, RecoveryLevel::Good);
    assert!(e_gone.readable());
    let mut recovered = Vec::new();
    export(&mut Cursor::new(&raw_new), e_gone, &mut recovered, &stop).unwrap();
    assert_eq!(recovered, gone_data);
}

// ---------------------------------------------------------------------------
// 5. ReFS v3.7: Dual-checkpoint deleted recovery + Allocator used-block detection
// ---------------------------------------------------------------------------

#[test]
fn refs_deleted_recovery_historical_checkpoint_and_used_blocks() {
    // Minimal valid 2-container (128 MiB) ReFS v3.7 image with 64 KiB clusters (1024 clusters/container,
    // 2048 total clusters -> 128 MiB, fast in-memory construction).
    // Note: 128 MiB is well inside RAM and tests the exact real ReFS v3.7 64K cluster path!
    let cluster = 65536usize;
    let span = 1024u64; // 64 MiB / 64 KiB
    let total_clusters = 2048u64; // 128 MiB
    let total_bytes = (total_clusters as usize) * cluster;
    let mut img = vec![0u8; total_bytes];
    let stamp = 0xCAFE_BEEFu32;

    // Helper: build a 48-byte ReFS Reference (wide=true -> CRC64-NVMe, pieces=1 since cluster=64K >= 16K).
    let make_ref = |lcn: u64, page: &[u8]| -> [u8; 48] {
        let mut r = [0u8; 48];
        le_p64(&mut r, 0, lcn);
        r[34] = 2; // CRC64-NVMe
        r[35] = 8;
        le_p16(&mut r, 36, 8);
        le_p64(&mut r, 40, crc64_nvme(page));
        r
    };

    // Helper: write a self-checksummed SUPB or CHKP page at `lcn`.
    let seal_self_block = |page: &mut [u8], magic: &[u8; 4], lcn: u64, ptr_off: usize, ref_off: usize| {
        page[0..4].copy_from_slice(magic);
        le_p32(page, 12, stamp);
        le_p64(page, 32, lcn);
        le_p32(page, ptr_off, ref_off as u32);
        le_p32(page, ptr_off + 4, 48);
        page[ref_off..ref_off + 48].fill(0);
        let rf = make_ref(lcn, page);
        page[ref_off..ref_off + 48].copy_from_slice(&rf);
    };

    // Helper: build an Index table inside `buf` starting at `start` (for MSB+ pages: start=80,
    // for inline attribute/run tables: start=0).
    let build_index_rows = |rows: &[(&[u8], &[u8], u16)], compact_runs: bool| -> Vec<u8> {
        let hdr_off = 8usize;
        let data_begin = 32usize;
        let mut body = Vec::new();
        let mut offsets = Vec::with_capacity(rows.len());
        for &(k, v, flags) in rows {
            offsets.push((data_begin + body.len()) as u16);
            if compact_runs {
                body.extend_from_slice(v);
            } else {
                let k_off = 16usize;
                let v_off = k_off + k.len();
                let rec_len = (v_off + v.len()).next_multiple_of(8);
                let mut rec = vec![0u8; rec_len];
                le_p32(&mut rec, 0, rec_len as u32);
                le_p16(&mut rec, 4, k_off as u16);
                le_p16(&mut rec, 6, k.len() as u16);
                le_p16(&mut rec, 8, flags);
                le_p16(&mut rec, 10, v_off as u16);
                le_p16(&mut rec, 12, v.len() as u16);
                rec[k_off..k_off + k.len()].copy_from_slice(k);
                rec[v_off..v_off + v.len()].copy_from_slice(v);
                body.extend_from_slice(&rec);
            }
        }
        let end = data_begin + body.len();
        let list_off = end;
        let total = hdr_off + list_off + rows.len() * 4;
        let mut out = vec![0u8; total];
        le_p16(&mut out, 0, hdr_off as u16);
        let h = &mut out[hdr_off..];
        le_p32(h, 0, data_begin as u32);
        le_p32(h, 4, end as u32);
        h[12] = 0; // level 0
        h[13] = if compact_runs { 4 } else { 0 };
        le_p32(h, 16, list_off as u32);
        le_p32(h, 20, rows.len() as u32);
        h[data_begin..end].copy_from_slice(&body);
        for (i, &off) in offsets.iter().enumerate() {
            le_p16(h, list_off + i * 4, off);
        }
        out
    };

    // Helper: write a complete MSB+ page at physical `phys_lcn` (recording `recorded_blk` in header).
    let write_msb_page = |img: &mut [u8], phys_lcn: u64, recorded_blk: u64, owner: u64, rows: &[(&[u8], &[u8], u16)]| -> [u8; 48] {
        let off = (phys_lcn as usize) * cluster;
        let page = &mut img[off..off + cluster];
        page.fill(0);
        page[0..4].copy_from_slice(b"MSB+");
        le_p32(page, 12, stamp);
        le_p64(page, 32, recorded_blk);
        le_p64(page, 72, owner);
        let ix = build_index_rows(rows, false);
        page[80..80 + ix.len()].copy_from_slice(&ix);
        make_ref(recorded_blk, page)
    };

    // Build file entry value (regular non-resident or inline 0x8000_0001)
    let make_nonresident_file_val = |size: u64, vcn_start: u64, count: u32| -> Vec<u8> {
        let mut run = [0u8; 24];
        le_p64(&mut run, 0, vcn_start);
        le_p16(&mut run, 8, 0x50);
        le_p16(&mut run, 10, 24);
        le_p64(&mut run, 12, 0); // logical cluster 0
        le_p32(&mut run, 20, count);
        let runs_ix = build_index_rows(&[(&[], &run, 0)], true);
        let mut data_attr = vec![0u8; 136 + runs_ix.len()];
        // Place runs_ix starting at offset 136 via header pointer at offset 0 = 136!
        let runs_body = &runs_ix[8..];
        le_p16(&mut data_attr, 0, 136);
        le_p16(&mut data_attr, 4, 40);
        le_p64(&mut data_attr, 52, u64::from(count) * cluster as u64); // allocated
        le_p64(&mut data_attr, 60, size); // size
        le_p64(&mut data_attr, 68, size); // valid
        data_attr[136..136 + runs_body.len()].copy_from_slice(runs_body);

        let mut dkey = [0u8; 16];
        le_p32(&mut dkey, 8, 0x80);
        let attrs_ix = build_index_rows(&[(&dkey, &data_attr, 0)], false);
        let attrs_body = &attrs_ix[8..];
        let mut fval = vec![0u8; 104 + attrs_body.len()];
        le_p16(&mut fval, 0, 104);
        le_p16(&mut fval, 4, 40);
        le_p32(&mut fval, 72, 0x20); // FILE_ATTRIBUTE_ARCHIVE
        le_p64(&mut fval, 88, size);
        fval[104..104 + attrs_body.len()].copy_from_slice(attrs_body);
        fval
    };

    let make_inline_file_val = |payload: &[u8]| -> Vec<u8> {
        let mut data_attr = vec![0u8; 60 + payload.len()];
        le_p32(&mut data_attr, 0, 0);
        le_p32(&mut data_attr, 8, 12);
        le_p32(&mut data_attr, 12, 48);
        le_p64(&mut data_attr, 32, payload.len() as u64);
        le_p64(&mut data_attr, 40, payload.len() as u64);
        data_attr[60..60 + payload.len()].copy_from_slice(payload);

        let mut dkey = [0u8; 16];
        le_p32(&mut dkey, 8, 0x8000_0001);
        le_p16(&mut dkey, 12, 0x80);
        let attrs_ix = build_index_rows(&[(&dkey, &data_attr, 0)], false);
        let attrs_body = &attrs_ix[8..];
        let mut fval = vec![0u8; 104 + attrs_body.len()];
        le_p16(&mut fval, 0, 104);
        le_p16(&mut fval, 4, 40);
        le_p32(&mut fval, 72, 0x20);
        le_p64(&mut fval, 88, payload.len() as u64);
        fval[104..104 + attrs_body.len()].copy_from_slice(attrs_body);
        fval
    };

    let make_dir_key = |name: &str| -> Vec<u8> {
        let u16s: Vec<u16> = name.encode_utf16().collect();
        let mut k = vec![0u8; 4 + u16s.len() * 2];
        le_p16(&mut k, 0, 0x30);
        le_p16(&mut k, 2, 1); // file
        for (i, &u) in u16s.iter().enumerate() {
            le_p16(&mut k, 4 + i * 2, u);
        }
        k
    };

    // FSRS Boot Sector (sector 0)
    {
        let boot = &mut img[0..512];
        boot[3..11].copy_from_slice(b"ReFS\0\0\0\0");
        boot[16..20].copy_from_slice(b"FSRS");
        le_p16(boot, 20, 512);
        le_p64(boot, 24, (total_bytes / 512) as u64);
        le_p32(boot, 32, 512);
        le_p32(boot, 36, (cluster / 512) as u32);
        boot[40] = 3;
        boot[41] = 7; // ReFS 3.7
        le_p64(boot, 56, 0x0400_0400_1234_5678);
        le_p64(boot, 64, 64 << 20);
        let sum = boot
            .iter()
            .enumerate()
            .filter(|(i, _)| !matches!(i, 22 | 23))
            .fold(0u16, |v, (_, &x)| v.rotate_right(1).wrapping_add(x as u16));
        le_p16(boot, 22, sum);
    }

    // Physical cluster allocation map (band 0 -> phys 0..1024, virtual band_id 2 -> vcn base 2*2048 = 4096):
    //  lcn 30: SUPB (pointing to CHKP #11 at lcn 32 and historical CHKP #10 at lcn 33)
    //  lcn 32: Live CHKP (seq=11)
    //  lcn 33: Historical CHKP (seq=10)
    //  lcn 40: Container Table (owner 11)
    //  lcn 41: Container Table Dup (owner 12)
    //  lcn 42: Live Object Table (owner 2)
    //  lcn 43: Historical Object Table (owner 2)
    //  lcn 44: Live Root Dir (owner 0x600) -> `/keep.txt` (lcn 100)
    //  lcn 45: Historical Root Dir (owner 0x600) -> `/keep.txt` (lcn 100) + `/gone_refs.bin` (lcn 200) + `/gone_inline.txt`
    //  lcn 46: Small Allocator (owner 33) covering [0..2048): lcn 0..120 used, lcn 120..2048 FREE!
    //  lcn 47: Empty Med Allocator (owner 32)
    //  lcn 48: Empty Large Allocator (owner 5)
    //  lcn 49: Empty Phys Allocator (owner 34)
    //  lcn 100: `/keep.txt` payload
    //  lcn 200: `/gone_refs.bin` payload (in FREE region -> 0 conflict!)
    let vcn = |phys: u64| -> u64 { 2 * (span * 2) + phys }; // band_id = 2, phys_base = 0

    let keep_data = b"REFS_KEEP_LIVE_040".repeat(200);
    let gone_refs_data = b"REFS_DELETED_CHECKPOINT_SECRET_040".repeat(300);
    let gone_inline_data = b"REFS_DELETED_INLINE_040".to_vec();
    img[100 * cluster..100 * cluster + keep_data.len()].copy_from_slice(&keep_data);
    img[200 * cluster..200 * cluster + gone_refs_data.len()].copy_from_slice(&gone_refs_data);

    // Container Table (band_id=2 -> phys_base=0, len=1024; band_id=3 -> phys_base=1024, len=1024)
    let make_band_row = |bid: u64, base: u64| -> (Vec<u8>, Vec<u8>) {
        let mut k = vec![0u8; 16];
        le_p64(&mut k, 0, bid);
        let mut v = vec![0u8; 160];
        le_p64(&mut v, 0, bid);
        le_p64(&mut v, 144, base);
        le_p64(&mut v, 152, span);
        (k, v)
    };
    let (bk0, bv0) = make_band_row(2, 0);
    let (bk1, bv1) = make_band_row(3, span);
    let ref_ct7 = write_msb_page(&mut img, 40, 40, 11, &[(&bk0, &bv0, 0), (&bk1, &bv1, 0)]);
    let ref_ct8 = write_msb_page(&mut img, 41, 41, 12, &[(&bk0, &bv0, 0), (&bk1, &bv1, 0)]);

    // Root dirs (live lcn 44 vs historical lcn 45)
    let k_keep = make_dir_key("keep.txt");
    let v_keep = make_nonresident_file_val(keep_data.len() as u64, vcn(100), 1);
    let k_gone = make_dir_key("gone_refs.bin");
    let v_gone = make_nonresident_file_val(gone_refs_data.len() as u64, vcn(200), 1);
    let k_inl = make_dir_key("gone_inline.txt");
    let v_inl = make_inline_file_val(&gone_inline_data);

    let ref_live_root = write_msb_page(&mut img, 44, vcn(44), 0x600, &[(&k_keep, &v_keep, 0)]);
    let ref_hist_root = write_msb_page(
        &mut img,
        45,
        vcn(45),
        0x600,
        &[(&k_keep, &v_keep, 0), (&k_gone, &v_gone, 0), (&k_inl, &v_inl, 0)],
    );

    // Object Tables (live lcn 42, hist lcn 43)
    let make_obj_row = |oid: u64, rf: &[u8; 48]| -> (Vec<u8>, Vec<u8>) {
        let mut k = vec![0u8; 16];
        le_p64(&mut k, 8, oid);
        let mut v = vec![0u8; 80];
        v[32..80].copy_from_slice(rf);
        (k, v)
    };
    let (ok_live, ov_live) = make_obj_row(0x600, &ref_live_root);
    let (ok_hist, ov_hist) = make_obj_row(0x600, &ref_hist_root);
    let ref_live_obj = write_msb_page(&mut img, 42, vcn(42), 2, &[(&ok_live, &ov_live, 0)]);
    let ref_hist_obj = write_msb_page(&mut img, 43, vcn(43), 2, &[(&ok_hist, &ov_hist, 0)]);

    // Small Allocator (lcn 46):
    //  Row 0: band 0 [0..1024) with 128-byte bitmap marking ONLY clusters 0..105 as used (lcn 200 is FREE!)
    //  Row 1: band 1 [1024..2048) free span descriptor (v2 lo = 0xffff)
    let mut ak0 = vec![0u8; 16];
    le_p64(&mut ak0, 0, 0);
    le_p64(&mut ak0, 8, span);
    let mut av0 = vec![0u8; 24 + (span as usize / 8)];
    le_p64(&mut av0, 0, 0);
    le_p64(&mut av0, 8, span);
    for c in 0..105usize {
        av0[24 + c / 8] |= 1u8 << (c % 8);
    }
    let mut ak1 = vec![0u8; 16];
    le_p64(&mut ak1, 0, span);
    le_p64(&mut ak1, 8, span);
    let mut av1 = vec![0u8; 24];
    le_p64(&mut av1, 0, span);
    le_p64(&mut av1, 8, span);
    le_p64(&mut av1, 16, 0x0000_0200_0002_ffff); // free span
    let ref_small = write_msb_page(&mut img, 46, vcn(46), 33, &[(&ak0, &av0, 0), (&ak1, &av1, 0)]);
    let ref_med = write_msb_page(&mut img, 47, vcn(47), 32, &[]);
    let ref_large = write_msb_page(&mut img, 48, vcn(48), 5, &[]);
    let ref_phys = write_msb_page(&mut img, 49, 49, 34, &[]);

    // Write both Checkpoints: seq=11 (live, lcn 32) and seq=10 (historical, lcn 33)
    let write_chkp = |img: &mut [u8], lcn: u64, seq: u64, obj_ref: [u8; 48]| {
        let off = (lcn as usize) * cluster;
        let cp = &mut img[off..off + cluster];
        cp.fill(0);
        le_p16(cp, 84, 3);
        le_p16(cp, 86, 7);
        le_p64(cp, 96, seq);
        le_p32(cp, 144, 13); // 13 table pointers
        let mut tables = [[0u8; 48]; 13];
        tables[0] = obj_ref;
        tables[1] = ref_small;
        tables[2] = ref_med;
        tables[6] = ref_large;
        tables[7] = ref_ct7;
        tables[8] = ref_ct8;
        tables[12] = ref_phys;
        // Fill unused table slots with ref_med (valid empty page)
        for idx in [3, 4, 5, 9, 10, 11] {
            tables[idx] = ref_med;
        }
        let table_base = 312usize;
        for (i, t) in tables.iter().enumerate() {
            let ptr = table_base + i * 64;
            le_p32(cp, 148 + i * 4, ptr as u32);
            cp[ptr..ptr + 48].copy_from_slice(t);
        }
        seal_self_block(cp, b"CHKP", lcn, 88, 208);
    };
    write_chkp(&mut img, 32, 11, ref_live_obj);
    write_chkp(&mut img, 33, 10, ref_hist_obj);

    // Superblock at lcn 30 pointing to both checkpoints [32, 33]
    {
        let off = 30 * cluster;
        let sup = &mut img[off..off + cluster];
        le_p32(sup, 112, 192);
        le_p32(sup, 116, 2);
        le_p64(sup, 192, 32);
        le_p64(sup, 200, 33);
        seal_self_block(sup, b"SUPB", 30, 120, 208);
    }

    let stop = AtomicBool::new(false);
    // 1) Live scan sees ONLY /keep.txt
    let live = scan(&mut Cursor::new(&img), 0, total_bytes as u64, &ScanOptions::default(), &stop).unwrap();
    assert_eq!(live.entries.len(), 1);
    assert_eq!(live.entries[0].path, "/keep.txt");
    let mut back = Vec::new();
    export(&mut Cursor::new(&img), &live.entries[0], &mut back, &stop).unwrap();
    assert_eq!(back, keep_data);

    // 2) Deleted scan recovers /gone_refs.bin (Good) and /gone_inline.txt (Good resident) from CHKP #10!
    let del_cat = scan(
        &mut Cursor::new(&img),
        0,
        total_bytes as u64,
        &ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    let e_gone = del_cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/gone_refs.bin")
        .expect("ReFS historical CHKP #10 should recover /gone_refs.bin");
    assert_eq!(e_gone.recovery.level, RecoveryLevel::Good);
    assert!(e_gone.readable());
    back.clear();
    export(&mut Cursor::new(&img), e_gone, &mut back, &stop).unwrap();
    assert_eq!(back, gone_refs_data);

    let e_inl = del_cat
        .entries
        .iter()
        .find(|e| e.deleted && e.path == "/gone_inline.txt")
        .expect("ReFS historical CHKP #10 should recover /gone_inline.txt");
    assert_eq!(e_inl.recovery.level, RecoveryLevel::Good);
    back.clear();
    export(&mut Cursor::new(&img), e_inl, &mut back, &stop).unwrap();
    assert_eq!(back, gone_inline_data);

    // 3) ReFS allocation() skips >80% free space and poisoning all free ranges keeps /keep.txt 100% intact!
    let alloc = allocation(&mut Cursor::new(&img), 0, total_bytes as u64, 64, &stop).unwrap();
    assert_eq!(alloc.used_bytes + alloc.free_bytes, total_bytes as u64);
    assert!(alloc.warnings.is_empty(), "ReFS allocation warnings: {:?}", alloc.warnings);
    assert!(
        alloc.free_bytes > (total_bytes as u64) * 8 / 10,
        "128 MiB mostly-empty ReFS should report >80% free, got {}",
        alloc.free_bytes
    );
    let poisoned = poison_free_regions(&img, &alloc);
    let pcat = scan(&mut Cursor::new(&poisoned), 0, total_bytes as u64, &ScanOptions::default(), &stop).unwrap();
    assert_eq!(pcat.entries.len(), 1);
    back.clear();
    export(&mut Cursor::new(&poisoned), &pcat.entries[0], &mut back, &stop).unwrap();
    assert_eq!(back, keep_data);
}

// ---------------------------------------------------------------------------
// 6. Real external APFS & Windows ReFS v3.4/3.7/3.14 fixtures: allocation() +
//    destructive free-region poisoning verification
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires VOLUMES_FIXTURES real APFS and ReFS images"]
fn real_fixtures_apfs_and_refs_allocation_and_poison_roundtrip() {
    let root = std::path::PathBuf::from(std::env::var_os("VOLUMES_FIXTURES").unwrap());
    let stop = AtomicBool::new(false);
    let targets = [
        root.join("media/empty.apfs"),
        root.join("media/known.apfs"),
        root.join("media/known128.apfs"),
        root.join("refs/v3.4-4096-4096/tree.img"),
        root.join("refs/v3.7-4096-512/tree.img"),
        root.join("refs/v3.14-4096-512/tree.img"),
        root.join("refs/v3.14-65536-4096/tree.img"),
        root.join("refs/advanced/tree.img"),
    ];
    for path in targets {
        let raw = std::fs::read(&path).unwrap_or_else(|e| panic!("read {:?}: {e}", path));
        let len = raw.len() as u64;
        let orig_cat = scan(&mut Cursor::new(&raw), 0, len, &ScanOptions::default(), &stop).unwrap();
        let alloc = allocation(&mut Cursor::new(&raw), 0, len, 64, &stop).unwrap();
        assert!(
            alloc.warnings.is_empty(),
            "{:?} unexpected allocation warnings: {:?}",
            path,
            alloc.warnings
        );
        assert_eq!(alloc.used_bytes + alloc.free_bytes, len, "{:?}", path);
        assert!(
            alloc.free_bytes > len / 2,
            "{:?} expected >50% free, used={} free={}",
            path,
            alloc.used_bytes,
            alloc.free_bytes
        );
        // Poison every single byte marked free with 0xA5 and prove 100% file survival!
        let poisoned = poison_free_regions(&raw, &alloc);
        let pcat = scan(&mut Cursor::new(&poisoned), 0, len, &ScanOptions::default(), &stop).unwrap();
        assert_eq!(pcat.entries.len(), orig_cat.entries.len(), "{:?}", path);
        for (oe, pe) in orig_cat.entries.iter().zip(pcat.entries.iter()) {
            assert_eq!(oe.path, pe.path, "{:?}", path);
            if !oe.is_dir && oe.readable() {
                let mut a = Vec::new();
                let mut b = Vec::new();
                export(&mut Cursor::new(&raw), oe, &mut a, &stop).unwrap();
                export(&mut Cursor::new(&poisoned), pe, &mut b, &stop).unwrap();
                assert_eq!(a, b, "{:?} {} corrupted after free-region poison!", path, oe.path);
            }
        }
        println!(
            "PASS {:?}: fs={} free={:.1}% files={}",
            path.file_name().unwrap(),
            alloc.fs,
            alloc.free_bytes as f64 * 100.0 / len as f64,
            orig_cat.entries.len()
        );
    }
}

// ---------------------------------------------------------------------------
// 7. Real Linux kernel mkfs.btrfs / mkfs.xfs + mount + rm + umount SHA-256 test
// ---------------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (dst, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

#[test]
#[ignore = "requires STRATA_REAL_DELETED_DIR generated by real Linux kernel mount+rm"]
fn real_kernel_btrfs_and_xfs_deleted_sha256() {
    let dir = std::path::PathBuf::from(std::env::var_os("STRATA_REAL_DELETED_DIR").unwrap());
    let manifest = std::fs::read_to_string(dir.join("manifest.txt")).unwrap();
    let stop = AtomicBool::new(false);
    let del_opt = ScanOptions {
        include_deleted: true,
        allow_overwritten: false,
        ..Default::default()
    };

    for (fs_tag, img_name) in [("btrfs", "real_btrfs_del.img"), ("xfs", "real_xfs_del.img")] {
        let img_path = dir.join(img_name);
        let mut f = std::fs::File::open(&img_path).unwrap();
        let len = f.metadata().unwrap().len();
        let live_cat = scan(&mut f, 0, len, &ScanOptions::default(), &stop).unwrap();
        let del_cat = scan(&mut f, 0, len, &del_opt, &stop).unwrap();
        let del_entries: Vec<_> = del_cat.entries.iter().filter(|e| e.deleted).collect();
        println!(
            "[{fs_tag}] live={} deleted={} warnings={:?}",
            live_cat.entries.len(),
            del_entries.len(),
            del_cat.warnings
        );
        for e in &del_entries {
            println!(
                "  deleted: path={} size={} level={:?} readable={} note={}",
                e.path,
                e.size,
                e.recovery.level,
                e.readable(),
                e.note
            );
        }

        let mut checked = 0usize;
        for line in manifest.lines() {
            let parts: Vec<&str> = line.split('|').collect();
            if parts.len() != 4 || parts[0] != fs_tag {
                continue;
            }
            let expected_path = parts[1];
            let expected_sha = parts[2];
            let expected_size: u64 = parts[3].parse().unwrap();
            let entry = del_entries
                .iter()
                .find(|e| e.path == expected_path || e.name == expected_path.rsplit('/').next().unwrap())
                .unwrap_or_else(|| panic!("[{fs_tag}] missing deleted file {expected_path}"));
            assert_eq!(entry.size, expected_size, "[{fs_tag}] size mismatch for {}", entry.path);
            assert!(entry.readable(), "[{fs_tag}] deleted file {} not readable (level={:?})", entry.path, entry.recovery.level);
            let mut out = Vec::new();
            export(&mut f, entry, &mut out, &stop).unwrap();
            assert_eq!(sha256_hex(&out), expected_sha, "[{fs_tag}] SHA-256 mismatch for {}", entry.path);
            println!("  PASS [{fs_tag}] {} ({} B) SHA-256={} EXACT MATCH!", entry.path, expected_size, expected_sha);
            checked += 1;
        }
        assert!(checked > 0, "[{fs_tag}] no manifest entries checked");
    }
}
