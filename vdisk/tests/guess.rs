//! Independent on-disk layouts, shuffled before order and stripe estimation.
use std::io::{Seek, Write};
use tempfile::tempfile;
use vdisk::{
    guess_raid, Disk,
    RaidLevel::{self, *},
};

const PREFIX: usize = 512;
const CHUNK: usize = 4096;
const ROWS: usize = 128;

fn disk(bytes: &[u8]) -> Disk {
    let mut f = tempfile().unwrap();
    f.write_all(bytes).unwrap();
    Disk::raw(f).unwrap()
}
fn put(b: &mut [u8], pos: usize, s: &[u8]) {
    b[pos..pos + s.len()].copy_from_slice(s)
}
fn w16(b: &mut [u8], pos: usize, v: u16) {
    put(b, pos, &v.to_le_bytes())
}
fn w32(b: &mut [u8], pos: usize, v: u32) {
    put(b, pos, &v.to_le_bytes())
}
fn w64(b: &mut [u8], pos: usize, v: u64) {
    put(b, pos, &v.to_le_bytes())
}

fn ntfs_fixture(n: usize) -> Vec<u8> {
    let mut v = vec![0; n];
    let mut rnd = 0x84321635u32;
    for b in &mut v {
        rnd = rnd.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (rnd >> 24) as u8;
    }
    let mut boot = [0; 512];
    put(&mut boot, 0, b"\xeb\x52\x90NTFS    ");
    w16(&mut boot, 11, 512);
    boot[13] = 1;
    w64(&mut boot, 40, (n / 512 - 1) as u64);
    w64(&mut boot, 48, 8);
    w64(&mut boot, 56, 1001);
    boot[64] = 246;
    put(&mut boot, 510, b"\x55\xaa");
    put(&mut v, 0, &boot);
    put(&mut v, n - 512, &boot);
    for i in 0..400 {
        let mut row = [0; 1024];
        put(&mut row, 0, b"FILE");
        w16(&mut row, 4, 48);
        w16(&mut row, 6, 3);
        w16(&mut row, 20, 56);
        w32(&mut row, 28, 1024);
        w32(&mut row, 44, i as u32);
        for j in [48, 510, 1022] {
            w16(&mut row, j, (i + 1) as u16)
        }
        put(&mut v, 4096 + i * 1024, &row);
        if i < 4 {
            put(&mut v, 1001 * 512 + i * 1024, &row)
        }
    }
    v
}
fn gpt_fixture(n: usize) -> Vec<u8> {
    let mut v = vec![0; n];
    let end = (n / 512 - 1) as u64;
    put(&mut v, 510, b"\x55\xaa");
    v[450] = 0xee;
    w32(&mut v, 454, 1);
    w32(&mut v, 458, end as u32);
    let mut table = vec![0; 128 * 128];
    for i in 0..128 {
        let row = &mut table[i * 128..(i + 1) * 128];
        row[0] = 0x42;
        row[16] = i as u8;
        w64(row, 32, 40 + i as u64 * 4);
        w64(row, 40, 42 + i as u64 * 4);
    }
    for (self_lba, other_lba, start) in [(1, end, 2), (end, 1, end - 32)] {
        let mut h = [0; 512];
        put(&mut h, 0, b"EFI PART");
        w32(&mut h, 8, 0x10000);
        w32(&mut h, 12, 92);
        w64(&mut h, 24, self_lba);
        w64(&mut h, 32, other_lba);
        w64(&mut h, 40, 34);
        w64(&mut h, 48, end - 33);
        h[56] = 1;
        w64(&mut h, 72, start);
        w32(&mut h, 80, 128);
        w32(&mut h, 84, 128);
        w32(&mut h, 88, crc32fast::hash(&table));
        let crc = crc32fast::hash(&h[..92]);
        w32(&mut h, 16, crc);
        put(&mut v, self_lba as usize * 512, &h);
        put(&mut v, start as usize * 512, &table);
    }
    v
}

fn twice(v: u8) -> u8 {
    (v << 1) ^ if v > 127 { 0x1d } else { 0 }
}
fn make(level: RaidLevel, gpt: bool) -> (Vec<Option<Disk>>, Vec<usize>) {
    let rows: &[&[usize]] = match level {
        Raid0 => &[&[0, 1, 2]],
        Raid5LeftSymmetric => &[&[0, 1, 2, 3], &[3, 0, 1, 2], &[2, 3, 0, 1], &[1, 2, 3, 0]],
        Raid5RightAsymmetric => &[&[1, 2, 3, 0], &[0, 2, 3, 1], &[0, 1, 3, 2], &[0, 1, 2, 3]],
        Raid6LeftSymmetric => &[
            &[1, 2, 3, 4, 0],
            &[0, 1, 2, 3, 4],
            &[4, 0, 1, 2, 3],
            &[3, 4, 0, 1, 2],
            &[2, 3, 4, 0, 1],
        ],
        Raid10 => &[&[0, 2, 1, 3]],
        _ => unreachable!(),
    };
    let n = rows[0].len();
    let cols = if level == Raid10 { 2 } else { 3 };
    let len = ROWS * cols * CHUNK;
    let v = if gpt {
        gpt_fixture(len)
    } else {
        ntfs_fixture(len)
    };
    let mut files = vec![vec![0x94; PREFIX]; n];
    for row in 0..ROWS {
        let order = rows[row / 2 % rows.len()];
        let payload = &v[row * CHUNK * cols..(row + 1) * CHUNK * cols];
        for (i, data) in payload.chunks_exact(CHUNK).enumerate() {
            files[order[i]].extend(data);
            if level == Raid10 {
                files[order[i + 2]].extend(data)
            }
        }
        if n > 3 && level != Raid10 {
            for j in 0..CHUNK {
                let (x, y, z) = (payload[j], payload[CHUNK + j], payload[CHUNK * 2 + j]);
                files[order[3]].push(x ^ y ^ z);
                if n == 5 {
                    files[order[4]].push(x ^ twice(y ^ twice(z)))
                }
            }
        }
    }
    let wanted = match n {
        3 => vec![2, 0, 1],
        4 => vec![1, 3, 0, 2],
        5 => vec![3, 0, 4, 2, 1],
        _ => unreachable!(),
    };
    let mut selected: Vec<_> = (0..n).map(|_| None).collect();
    for (i, m) in files.into_iter().enumerate() {
        selected[wanted[i]] = Some(disk(&m))
    }
    (selected, wanted)
}

#[test]
fn shuffled_disks_locate_ntfs_by_mft_records_and_guards() {
    for kind in [
        Raid0,
        Raid5LeftSymmetric,
        Raid5RightAsymmetric,
        Raid6LeftSymmetric,
        Raid10,
    ] {
        let (mut disks, wanted) = make(kind, false);
        let mut last = (0, 0);
        let hits = guess_raid(&mut disks, kind, 512, 2, |n, t| {
            assert!(n >= last.0 && n <= t);
            last = (n, t);
            true
        })
        .unwrap();
        let best = hits.first().unwrap();
        println!("{kind}: {best:?}");
        assert!(hits.len() <= 12);
        assert_eq!(last, (best.tested as u64, best.tested as u64));
        assert_eq!(best.order, wanted);
        assert_eq!(best.stripe_bytes, 4096);
        assert_eq!(best.tied, 1);
        assert!(best.evidence.contains("MFT"));
        assert!(disks
            .iter_mut()
            .flatten()
            .all(|d| d.stream_position().unwrap() == 0));
    }
}
#[test]
fn shuffled_disks_locate_gpt_by_matching_primary_and_backup_crcs() {
    let (mut disks, wanted) = make(Raid0, true);
    let hits = guess_raid(&mut disks, Raid0, 512, 2, |_, _| true).unwrap();
    let best = &hits[0];
    assert_eq!(best.order, wanted);
    assert_eq!(best.stripe_bytes, 4096);
    assert!(best.evidence.contains("GPT 双表"));
}
#[test]
fn blank_missing_and_ambiguous_members_are_not_confident_matches() {
    let mut disks = vec![Some(disk(&vec![0; 65536])), Some(disk(&vec![0; 65536]))];
    assert!(guess_raid(&mut disks, Raid0, 0, 1, |_, _| true)
        .unwrap()
        .is_empty());
    let mut payload = ntfs_fixture(1 << 20);
    payload[512..].fill(0);
    disks[0] = Some(disk(&payload));
    disks[1] = Some(disk(&vec![0; 1 << 20]));
    let hits = guess_raid(&mut disks, Raid0, 0, 1, |_, _| true).unwrap();
    assert!(hits[0].tied > 1);
    let err = guess_raid(&mut disks, Raid0, 0, 1, |done, _| done == 0).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    disks[0] = None;
    assert!(guess_raid(&mut disks, Raid0, 0, 1, |_, _| true).is_err());
}

fn stripe_two(v: &[u8]) -> Vec<Option<Disk>> {
    let mut halves = [Vec::new(), Vec::new()];
    for (i, chunk) in v.chunks(CHUNK).enumerate() {
        halves[i % 2].extend_from_slice(chunk)
    }
    halves.into_iter().map(|b| Some(disk(&b))).collect()
}
fn detects(v: &[u8], needle: &str) {
    let result = guess_raid(&mut stripe_two(v), Raid0, 0, 1, |_, _| true).unwrap();
    assert!(
        result.iter().any(|x| x.evidence.contains(needle)),
        "{needle}: {result:?}"
    );
}

#[test]
fn additional_filesystem_sample_evidence() {
    let mut data = vec![0; 1 << 20];
    let mut boot = [0; 512];
    put(&mut boot, 510, b"\x55\xaa");
    w16(&mut boot, 11, 512);
    boot[13] = 1;
    w16(&mut boot, 14, 32);
    boot[16] = 2;
    w32(&mut boot, 36, 16);
    w16(&mut boot, 48, 1);
    w16(&mut boot, 50, 6);
    put(&mut boot, 82, b"FAT32   ");
    put(&mut data, 0, &boot);
    put(&mut data, 6 * 512, &boot);
    put(&mut data, 512, b"RRaA");
    put(&mut data, 512 + 484, b"rrAa");
    put(&mut data, 512 + 510, b"\x55\xaa");
    for f in [32, 48] {
        put(&mut data, f * 512, b"\xf8\xff\xff\x0f")
    }
    detects(&data, "FAT 双表");

    data.fill(0);
    put(&mut data, 3, b"EXFAT   ");
    w64(&mut data, 72, 2048);
    data[108] = 9;
    data[109] = 3;
    data[110] = 1;
    put(&mut data, 510, b"\x55\xaa");
    let mut crc = 0u32;
    for (i, &b) in data[..11 * 512].iter().enumerate() {
        if i != 106 && i != 107 && i != 112 {
            crc = crc.rotate_right(1).wrapping_add(u32::from(b))
        }
    }
    for i in (11 * 512..12 * 512).step_by(4) {
        w32(&mut data, i, crc)
    }
    data.copy_within(..12 * 512, 12 * 512);
    detects(&data, "exFAT 主引导区校验和");

    data.fill(0);
    let mut block = [0; 512];
    put(&mut block, 0, b"XFSB");
    put(&mut block, 4, &4096u32.to_be_bytes());
    put(&mut block, 8, &256u64.to_be_bytes());
    put(&mut block, 84, &64u32.to_be_bytes());
    put(&mut block, 88, &4u32.to_be_bytes());
    block[32] = 1;
    for ag in 0..4 {
        put(&mut data, ag * 64 * 4096, &block)
    }
    detects(&data, "XFS 分配组");

    data.fill(0);
    block.fill(0);
    w16(&mut block, 56, 0xef53);
    w32(&mut block, 4, 1024);
    w32(&mut block, 20, 1);
    w32(&mut block, 32, 128);
    block[104] = 1;
    for index in [0, 1, 3, 5, 7] {
        w16(&mut block, 90, index as u16);
        put(&mut data, (1 + index * 128) * 1024, &block);
    }
    detects(&data, "ext 备份超级块");

    data.fill(0);
    w64(&mut data, 65536 + 48, 65536);
    data[65536 + 32] = 1;
    put(&mut data, 65536 + 64, b"_BHRfS_M");
    detects(&data, "Btrfs 超级块");

    data.fill(0);
    put(&mut data, 512, b"LABELONE");
    w64(&mut data, 520, 1);
    put(&mut data, 512 + 24, b"LVM2 001");
    let mut crc = crc32fast::Hasher::new_with_initial(!0xf597a6cf);
    crc.update(&data[532..1024]);
    w32(&mut data, 528, !crc.finalize());
    detects(&data, "LVM2 标签 CRC");
}
