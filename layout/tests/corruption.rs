use layout::{Disk, Scheme, inspect_backup, read, scan};
use std::io::Cursor;

#[test]
fn hostile_gpt_sizes_are_bounded_even_with_valid_header_crc() {
    let size = 4 << 20;
    let mut f = Cursor::new(vec![0; size]);
    let mut d = Disk::new(size as u64, 512, Scheme::Gpt).unwrap();
    d.quick(2).unwrap();
    d.save(&mut f).unwrap();
    let original = f.get_ref().clone();
    for (at, val) in [
        (80, u32::MAX),
        (84, 0x80000000),
        (72, 0xfffffff0),
        (40, 0xffffffff),
    ] {
        let head = &mut f.get_mut()[512..1024];
        head[at..at + 4].copy_from_slice(&val.to_le_bytes());
        head[16..20].fill(0);
        let crc = crc32fast::hash(&head[..92]);
        head[16..20].copy_from_slice(&crc.to_le_bytes());
        let d = read(&mut f, size as u64, 512).unwrap();
        assert!(d.using_backup && d.backup_valid);
        d.save(&mut f).unwrap();
        assert!(original == *f.get_ref())
    }
}

#[test]
fn damaged_metadata_never_panics_or_limits_to_wrapped_ranges() {
    // Deterministic corpus of malformed superblocks and boot sectors.
    let mut f = Cursor::new(vec![0u8; 4096 * 24]);
    let size = f.get_ref().len() as u64;
    let mut seed = 0x72db991c368d0507u64;
    for i in 0..256 {
        let v = f.get_mut();
        for word in v[..2048].as_chunks_mut::<8>().0 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            word.copy_from_slice(&seed.to_le_bytes());
        }
        v[510..512].copy_from_slice(&[0x55, 0xaa]);
        match i % 5 {
            0 => v[3..11].copy_from_slice(b"NTFS    "),
            1 => v[3..11].copy_from_slice(b"EXFAT   "),
            2 => v[512..520].copy_from_slice(b"EFI PART"),
            3 => v[1080..1082].copy_from_slice(&[0x53, 0xef]),
            _ => v[..4].copy_from_slice(b"XFSB"),
        }
        let _ = read(&mut f, size, 512);
        let _ = read(&mut f, size, 4096);
        let hits = scan(&mut f, size, 512, 0, 0, 1, |_, _| true).unwrap();
        assert!(hits.iter().all(|p| p.end() < size / 512));
        assert!(inspect_backup(&f.get_ref()[..2048]).is_err())
    }
}

#[test]
fn explicit_table_creation_replaces_a_standalone_volume_signature() {
    let size = 8u64 << 20;
    let mut f = Cursor::new(vec![0; size as usize]);
    let mut source = Disk::new(size, 512, Scheme::Gpt).unwrap();
    source.add(2048, 12_288, "", "test").unwrap();
    source
        .format(&mut f, 1, "FAT", "VOLUME", |_, _| true)
        .unwrap();
    f.get_mut().copy_within(1 << 20..7 << 20, 0);
    let volume = read(&mut f, size, 512).unwrap();
    assert_eq!(volume.scheme, Scheme::Raw);
    assert_eq!(volume.partitions.len(), 1);
    let mut mbr = Disk::new(size, 512, Scheme::Mbr).unwrap();
    mbr.quick(2).unwrap();
    mbr.save(&mut f).unwrap();
    assert_eq!(read(&mut f, size, 512).unwrap().scheme, Scheme::Mbr);
}
