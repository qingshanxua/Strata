use std::io::{Read, Seek, SeekFrom, Write};
use tempfile::tempfile;
use vdisk::{
    raid, raid_delayed, rebuild_member, rebuild_member_delayed, Disk,
    RaidLevel::{self, *},
};

fn disk(bytes: &[u8]) -> Disk {
    let mut f = tempfile().unwrap();
    f.write_all(bytes).unwrap();
    Disk::raw(f).unwrap()
}
fn members(values: &[Vec<u8>], missing: &[usize]) -> Vec<Option<Disk>> {
    values
        .iter()
        .enumerate()
        .map(|(i, v)| (!missing.contains(&i)).then(|| disk(v)))
        .collect()
}
fn compare(mut d: Disk, data: &[u8]) {
    assert_eq!(d.len(), data.len() as u64);
    let mut got = Vec::new();
    d.read_to_end(&mut got).unwrap();
    assert_eq!(data, got);
    for pos in [0, 3, 511, 1023, 1388, data.len() - 517, data.len() - 1] {
        let end = (pos + 1501).min(data.len());
        let mut buf = vec![0; end - pos];
        d.seek(SeekFrom::Start(pos as u64)).unwrap();
        d.read_exact(&mut buf).unwrap();
        assert_eq!(&data[pos..end], &buf);
    }
}
const STRIPE: usize = 1024;
const SKIP: usize = 512;
fn row_payload(index: usize) -> Vec<u8> {
    (0..STRIPE)
        .map(|i| ((i * 97 ^ index * 113 ^ i / 13 ^ index * (i % 7)) & 255) as u8)
        .collect()
}
fn twice(byte: u8) -> u8 {
    let v = (byte as u16) << 1;
    (if v >= 256 { v ^ 0x11d } else { v }) as u8
}
fn parity_fixture(level: RaidLevel, delay: usize) -> (Vec<Vec<u8>>, Vec<u8>) {
    // Explicit on-disk row patterns, independent of reader addressing functions.
    // Each row lists slots for D0, D1, D2, P, optionally Q.
    let pattern: &[&[usize]] = match level {
        Raid5LeftSymmetric => &[&[0, 1, 2, 3], &[3, 0, 1, 2], &[2, 3, 0, 1], &[1, 2, 3, 0]],
        Raid5RightSymmetric => &[&[1, 2, 3, 0], &[2, 3, 0, 1], &[3, 0, 1, 2], &[0, 1, 2, 3]],
        Raid5LeftAsymmetric => &[&[0, 1, 2, 3], &[0, 1, 3, 2], &[0, 2, 3, 1], &[1, 2, 3, 0]],
        Raid5RightAsymmetric => &[&[1, 2, 3, 0], &[0, 2, 3, 1], &[0, 1, 3, 2], &[0, 1, 2, 3]],
        Raid6LeftSymmetric => &[
            &[1, 2, 3, 4, 0],
            &[0, 1, 2, 3, 4],
            &[4, 0, 1, 2, 3],
            &[3, 4, 0, 1, 2],
            &[2, 3, 4, 0, 1],
        ],
        _ => unreachable!(),
    };
    let mut raw = Vec::new();
    let mut parts = vec![vec![0xdd; SKIP]; pattern.len()];
    for row in 0..pattern.len() * delay * 2 {
        let order = pattern[row / delay % pattern.len()];
        let stripes = [
            row_payload(row * 3),
            row_payload(row * 3 + 1),
            row_payload(row * 3 + 2),
        ];
        for (i, v) in stripes.iter().enumerate() {
            raw.extend(v);
            parts[order[i]].extend(v);
        }
        for offset in 0..STRIPE {
            let [a, b, c] = stripes.each_ref().map(|v| v[offset]);
            parts[order[3]].push(a ^ b ^ c);
            if order.len() == 5 {
                parts[order[4]].push(a ^ twice(b ^ twice(c)))
            }
        }
    }
    (parts, raw)
}
#[test]
fn all_raid5_geometries_and_degraded_reads() {
    for level in [
        Raid5LeftSymmetric,
        Raid5RightSymmetric,
        Raid5LeftAsymmetric,
        Raid5RightAsymmetric,
    ] {
        for delay in [1, 3] {
            let (parts, raw) = parity_fixture(level, delay);
            for missing in 0..parts.len() {
                compare(
                    raid_delayed(members(&parts, &[missing]), level, 1024, 512, delay as u32)
                        .unwrap(),
                    &raw,
                );
                let d = rebuild_member_delayed(
                    members(&parts, &[missing]),
                    level,
                    1024,
                    512,
                    delay as u32,
                    missing,
                )
                .unwrap();
                compare(d, &parts[missing][SKIP..])
            }
        }
    }
}
#[test]
fn raid6_rebuilds_all_two_failure_pairs_including_p_and_q() {
    let level = Raid6LeftSymmetric;
    let (parts, raw) = parity_fixture(level, 1);
    for i in 0..parts.len() {
        for j in 0..parts.len() {
            compare(
                raid(members(&parts, &[i, j]), level, 1024, 512).unwrap(),
                &raw,
            );
            let rebuilt = rebuild_member(members(&parts, &[i, j]), level, 1024, 512, i).unwrap();
            compare(rebuilt, &parts[i][SKIP..]);
        }
    }
}
#[test]
fn concatenate_stripe_and_mirror() {
    let (a, b, c, d) = (
        row_payload(25),
        row_payload(8),
        row_payload(1),
        row_payload(0),
    );
    let one = [a.clone(), b.clone()].concat();
    let two = [c.clone(), d.clone()].concat();
    let data = [a.clone(), c.clone(), b.clone(), d.clone()].concat();
    let pair = [one.clone(), two.clone()];
    compare(raid(members(&pair, &[]), Raid0, 1024, 0).unwrap(), &data);
    compare(
        raid(members(&[one.clone(), d.clone()], &[]), Linear, 0, 0).unwrap(),
        &[one.clone(), d].concat(),
    );
    compare(raid(members(&pair, &[0]), Raid1, 0, 0).unwrap(), &two);
    compare(
        rebuild_member(members(&pair, &[1]), Raid1, 0, 0, 1).unwrap(),
        &one,
    );
    let four = [one.clone(), one, two.clone(), two];
    for (i, j) in [(0, 2), (0, 3), (1, 2), (1, 3)] {
        compare(
            raid(members(&four, &[i, j]), Raid10, 1024, 0).unwrap(),
            &data,
        );
        compare(
            rebuild_member(members(&four, &[i, j]), Raid10, 1024, 0, i).unwrap(),
            &four[i],
        )
    }
}
#[test]
fn reject_bad_geometry_and_extra_failures() {
    let (parts, _) = parity_fixture(Raid5LeftSymmetric, 1);
    assert!(raid(members(&parts, &[0, 1]), Raid5LeftSymmetric, 1024, 512).is_err());
    assert!(raid(members(&parts, &[0, 1, 3]), Raid6LeftSymmetric, 1024, 512).is_err());
    assert!(raid(members(&parts, &[0, 1]), Raid10, 1024, 512).is_err());
    assert!(raid(members(&parts, &[1]), Raid0, 1024, 512).is_err());
    assert!(raid(members(&parts, &[]), Raid0, 0, 512).is_err());
    assert!(raid(members(&parts, &[]), Raid0, 1024, u64::MAX).is_err());
    assert!(raid_delayed(members(&parts, &[]), Raid5LeftSymmetric, 1024, 512, 0).is_err());
    assert!(rebuild_member(members(&parts, &[]), Raid5LeftSymmetric, 1024, 512, 3).is_err());
}

#[test]
fn parity_scan_reports_exact_offsets_and_keeps_reading_after_errors() {
    for level in [
        Raid5LeftSymmetric,
        Raid5RightSymmetric,
        Raid5LeftAsymmetric,
        Raid5RightAsymmetric,
        Raid6LeftSymmetric,
    ] {
        let (mut parts, _) = parity_fixture(level, 3);
        let rows = (parts[0].len() - SKIP) / STRIPE;
        let mut disks = members(&parts, &[]);
        let mut progress = vec![];
        let ok = vdisk::verify_raid(&mut disks, level, 1024, 512, 3, |n, t| {
            progress.push((n, t));
            true
        })
        .unwrap();
        assert_eq!(ok.rows, rows as u64);
        assert_eq!(ok.checked_bytes, (rows * STRIPE * parts.len()) as u64);
        assert_eq!(ok.mismatched_rows, 0);
        assert_eq!(ok.first_mismatch, None);
        assert_eq!(progress[0], (0, ok.checked_bytes));
        assert_eq!(progress.last(), Some(&(ok.checked_bytes, ok.checked_bytes)));
        assert!(disks
            .iter_mut()
            .flatten()
            .all(|d| d.stream_position().unwrap() == 0));
        assert!(
            vdisk::verify_raid(&mut members(&parts, &[1]), level, 1024, 512, 3, |_, _| true)
                .is_err()
        );
        // Includes the Q column in the first row of the RAID 6 fixture.
        parts[0][SKIP + 13] ^= 1;
        parts[1][SKIP + 16] ^= 2;
        parts[3][SKIP + STRIPE * 4 + 5] ^= 4;
        parts[1][SKIP + STRIPE * 7 + 9] ^= 8;
        let bad = vdisk::verify_raid(&mut members(&parts, &[]), level, 1024, 512, 3, |_, _| true)
            .unwrap();
        assert_eq!(bad.mismatched_rows, 3);
        assert_eq!(bad.first_mismatch, Some((SKIP + 13) as u64));
        assert_eq!(bad.checked_bytes, ok.checked_bytes);
    }
}

#[test]
fn independent_raid6_q_and_mirror_checks() {
    let (mut parts, _) = parity_fixture(Raid6LeftSymmetric, 1);
    // Matching flips in two data columns preserve P but violate Q.
    parts[1][SKIP + 101] ^= 2;
    parts[2][SKIP + 101] ^= 2;
    let check = vdisk::verify_raid(
        &mut members(&parts, &[]),
        Raid6LeftSymmetric,
        1024,
        512,
        1,
        |_, _| true,
    )
    .unwrap();
    assert_eq!(check.mismatched_rows, 1);
    assert_eq!(check.first_mismatch, Some((SKIP + 101) as u64));
    let mut mirror = vec![vec![44; SKIP + 1048576 + 1024]; 4];
    for level in [Raid1, Raid10] {
        let mut disks = members(&mirror, &[]);
        let interrupted =
            vdisk::verify_raid(&mut disks, level, 1024, 512, 1, |n, _| n == 0).unwrap_err();
        assert_eq!(interrupted.kind(), std::io::ErrorKind::Interrupted);
        let check = vdisk::verify_raid(&mut disks, level, 1024, 512, 1, |_, _| true).unwrap();
        assert_eq!(check.mismatched_rows, 0);
        mirror[3][SKIP + 9] ^= 1;
        mirror[1][SKIP + 14] ^= 1;
        mirror[1][SKIP + 1048576 + 15] ^= 1;
        let check =
            vdisk::verify_raid(&mut members(&mirror, &[]), level, 1024, 512, 1, |_, _| true)
                .unwrap();
        assert_eq!(check.mismatched_rows, 2);
        assert_eq!(check.first_mismatch, Some((SKIP + 9) as u64));
        for image in &mut mirror {
            image.fill(44)
        }
    }
    for level in [Linear, Raid0] {
        assert!(
            vdisk::verify_raid(&mut members(&mirror, &[]), level, 1024, 512, 1, |_, _| true)
                .is_err()
        );
    }
}
