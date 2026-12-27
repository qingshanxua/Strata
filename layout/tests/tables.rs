use layout::*;
use std::io::Cursor;

const S: u32 = 512;
const SIZE: u64 = 12 << 20;

fn image() -> Cursor<Vec<u8>> {
    Cursor::new(vec![0; SIZE as usize])
}

#[test]
fn gpt_repair_both_copies_and_header_crcs() {
    for ss in [512, 4096] {
        let mut f = image();
        let mut d = Disk::new(SIZE, ss, Scheme::Gpt).unwrap();
        let s = ss as usize;
        let idx = d.add(2048, 512, "ESP", "引导区").unwrap();
        d.partition_mut(idx).unwrap().attrs = 0x8000_0000_0000_0001;
        d.add(2560, 256, "", "数据🦀").unwrap();
        d.save(&mut f).unwrap();
        assert_eq!(&f.get_ref()[s..s + 8], b"EFI PART");
        assert_eq!(
            &f.get_ref()[SIZE as usize - s..SIZE as usize - s + 8],
            b"EFI PART"
        );
        let key = d.disk_id.clone();
        let standard = f.get_ref().clone();
        for at in [
            s,
            s + 16,
            s * 2 + 56,
            SIZE as usize - s + 16,
            SIZE as usize - s - 24,
        ] {
            f.get_mut()[at] ^= 0x40;
            let v = read(&mut f, SIZE, ss).unwrap();
            assert_eq!(v.scheme, Scheme::Gpt);
            assert_eq!(v.disk_id, key);
            assert_ne!(v.primary_valid, v.backup_valid);
            assert_eq!(v.using_backup, at < SIZE as usize / 2);
            assert!(!v.issues.is_empty());
            assert_eq!(v.partitions, d.partitions);
            v.save(&mut f).unwrap();
            assert!(f.get_ref().as_slice() == standard.as_slice());
        }
        f.get_mut()[s + 16] ^= 1;
        f.get_mut()[SIZE as usize - s + 16] ^= 1;
        let lost = read(&mut f, SIZE, ss).unwrap();
        assert!(lost.read_only && lost.scheme == Scheme::Raw);
        assert!(lost.save(&mut f).is_err());
    }
}

#[test]
fn metadata_archive_restore_and_vbr_choice() {
    for scheme in [Scheme::Gpt, Scheme::Mbr] {
        let mut f = image();
        let mut d = Disk::new(SIZE, S, scheme).unwrap();
        d.quick(6).unwrap();
        d.save(&mut f).unwrap();
        let start = (d.partitions[1].start * S as u64) as usize;
        f.get_mut()[start..start + 1024].fill(0x44);
        let archive = backup(&mut f, SIZE, S, true).unwrap();
        assert_eq!(inspect_backup(&archive).unwrap().partitions.len(), 6);
        let mut corrupt = archive.clone();
        corrupt[42] ^= 1;
        let mut other = image();
        assert!(restore(&mut other, SIZE, S, &corrupt, true).is_err());
        assert!(restore(&mut other, SIZE - 512, S, &archive, true).is_err());
        assert!(other.get_ref().iter().all(|&x| x == 0));
        let v = restore(&mut other, SIZE, S, &archive, false).unwrap();
        assert_eq!(v.disk_id, d.disk_id);
        assert_eq!(other.get_ref()[start], 0);
        restore(&mut other, SIZE, S, &archive, true).unwrap();
        assert_eq!(other.get_ref()[start], 0x44);
        assert_eq!(other.get_ref()[start + 512], 0);
        let mut forged = archive.clone();
        let at = 32 + 8 + S as usize;
        forged[at..at + 8].copy_from_slice(&991u64.to_le_bytes());
        let trailer = forged.len() - 4;
        let crc = crc32fast::hash(&forged[..trailer]);
        forged[trailer..].copy_from_slice(&crc.to_le_bytes());
        assert!(inspect_backup(&forged).is_err());
    }
}

#[test]
fn mbr_ebr_chain_cycle_and_hidden_flags() {
    let mut f = image();
    let mut d = Disk::new(SIZE, S, Scheme::Mbr).unwrap();
    d.add(2048, 512, "07", "").unwrap();
    d.add_logical(4096, 512, "0C").unwrap();
    d.add_logical(6144, 512, "83").unwrap();
    d.set_active(1, true).unwrap();
    d.partition_mut(5).unwrap().set_hidden(true).unwrap();
    d.save(&mut f).unwrap();
    let v = read(&mut f, SIZE, S).unwrap();
    assert_eq!(v.partitions, d.partitions);
    assert!(v.partition(5).unwrap().hidden());
    assert!(v.partition(1).unwrap().active);
    assert_eq!(v.partition(6).unwrap().kind_name(), "Linux 文件系统");
    assert!(v.issues.is_empty(), "{:?}", v.issues);
    let link = (4096 - 1) * S as usize + 446 + 16 + 8;
    f.get_mut()[link..link + 4].fill(0);
    let v = read(&mut f, SIZE, S).unwrap();
    assert!(v.issues.iter().any(|s| s.contains("循环")));
    assert!(v.read_only);
    assert!(v.save(&mut f).is_err());
}

#[test]
fn mbr_gpt_roundtrip_honors_lba_and_stale_backup() {
    for ss in [512, 4096] {
        let mut f = image();
        let mut d = Disk::new(SIZE, ss, Scheme::Mbr).unwrap();
        d.add(128, 128, "17", "").unwrap();
        d.add(512, 256, "83", "").unwrap();
        d.set_active(1, true).unwrap();
        d.save(&mut f).unwrap();
        d.convert(Scheme::Gpt).unwrap();
        d.save(&mut f).unwrap();
        let mut d = read(&mut f, SIZE, ss).unwrap();
        assert_eq!(d.scheme, Scheme::Gpt);
        assert_eq!(d.partition(1).unwrap().attrs, 4 | HIDDEN);
        d.convert(Scheme::Mbr).unwrap();
        d.save(&mut f).unwrap();
        let d = read(&mut f, SIZE, ss).unwrap();
        assert_eq!(d.scheme, Scheme::Mbr);
        assert_eq!(d.partition(1).unwrap().kind, "17");
        assert_eq!(d.partition(2).unwrap().start, 512);
        assert!(d.partition(1).unwrap().active);
        assert_ne!(&f.get_ref()[ss as usize..ss as usize + 8], b"EFI PART")
    }
}

#[test]
fn plan_conflicts_are_rejected_before_writing() {
    let mut d = Disk::new(SIZE, S, Scheme::Gpt).unwrap();
    d.add(2048, 1024, "", "A").unwrap();
    let old = d.partitions.clone();
    for (start, len) in [
        (2048, 1024),
        (0, 1),
        (2047, 2),
        (2048, 0),
        (3072, u64::MAX),
        (u64::MAX, 9),
    ] {
        assert!(d.add(start, len, "", "B").is_err());
        assert_eq!(d.partitions, old);
    }
    assert!(d.add(4096, 512, "", &"😎".repeat(19)).is_err());
    assert!(d.add(4096, 512, "bad guid", "").is_err());
    d.add(4096, 512, "", "B").unwrap();
    d.partitions[1].id = d.partitions[0].id.clone();
    let mut f = image();
    assert!(d.save(&mut f).is_err());
    assert!(f.get_ref().iter().all(|&x| x == 0));
    d.remove(2).unwrap();
    assert!(d.validate().is_ok());
    assert!(Disk::new(SIZE, 0, Scheme::Gpt).is_err());
    assert!(Disk::new(512, 512, Scheme::Gpt).is_err());
}

#[test]
fn overlapping_extents_move_both_directions_and_cancel() {
    let mut d = Disk::new(SIZE, S, Scheme::Gpt).unwrap();
    d.add(2048, 12288, "", "").unwrap();
    d.add(16384, 1024, "", "").unwrap();
    let mut f = image();
    let data: Vec<_> = (0usize..12288 * 512)
        .map(|i| ((i + i / 521) % 251) as u8)
        .collect();
    f.get_mut()[1 << 20..7 << 20].copy_from_slice(&data);
    d.save(&mut f).unwrap();
    assert!(d.move_partition(&mut f, 1, 4096, |_, _| false).is_err());
    assert_eq!(d.partition(1).unwrap().start, 2048);
    assert!(d.move_partition(&mut f, 1, 6000, |_, _| true).is_err());
    for target in [4096u64, 2048] {
        d.move_partition(&mut f, 1, target, |_, _| true).unwrap();
        d.save(&mut f).unwrap();
        d = read(&mut f, SIZE, S).unwrap();
        let base = target as usize * 512;
        assert!(f.get_ref()[base..base + data.len()] == data);
        assert_eq!(d.partition(1).unwrap().start, target)
    }
}

#[test]
fn raw_and_truncated_are_explicit() {
    let mut f = image();
    let d = read(&mut f, SIZE, S).unwrap();
    assert_eq!(d.scheme, Scheme::Raw);
    let d = read(&mut f, SIZE - 1, S).unwrap();
    assert!(d.read_only);
    assert!(read(&mut f, 0, S).is_err());
    assert!(scan(&mut f, SIZE, S, 0, 0, 0, |_, _| true).is_err());
    assert!(scan(&mut f, SIZE, S, 0, 0, 1, |a, _| a < 100).is_err());
}
