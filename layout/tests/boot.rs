use layout::{Disk, Scheme, read};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};

fn volume(fs: &str, ss: u32) -> (Disk, Cursor<Vec<u8>>) {
    let mib = if fs == "FAT32" { 48 } else { 24 };
    let size = (mib + 2) << 20;
    let unit = 1_048_576 / u64::from(ss);
    let mut d = Disk::new(size, ss, Scheme::Gpt).unwrap();
    d.add(unit, mib * unit, "", "test").unwrap();
    let mut image = Cursor::new(vec![0; size as usize]);
    d.format(&mut image, 1, fs, "BOOT", |_, _| true).unwrap();
    d.save(&mut image).unwrap();
    (read(&mut image, size, ss).unwrap(), image)
}
#[test]
fn detect_shorter_ntfs_on_old_image() {
    let (mut d, mut image) = volume("NTFS", 512);
    let untouched = crc32fast::hash(image.get_ref());
    d.partition_mut(1).unwrap().sectors += 7;
    let status = d.inspect_boot(&mut image, 1).unwrap();
    assert!(status.identical && status.issues.iter().any(|s| s.contains("提前 7")));
    assert!(!status.repairable());
    assert_eq!(untouched, crc32fast::hash(image.get_ref()));
    assert_eq!(status.short_ntfs(d.partition(1).unwrap().sectors), Some(7));
    let pos = (status.backup_lba as usize + 1) * 512;
    image.get_mut()[pos] = 0xb9;
    let after = crc32fast::hash(image.get_ref());
    assert!(d.align_ntfs_backup(&mut image, 1, |_, _| true).is_err());
    assert_eq!(after, crc32fast::hash(image.get_ref()));
    image.get_mut()[pos] = 0;
    let repaired = d.align_ntfs_backup(&mut image, 1, |_, _| true).unwrap();
    assert!(repaired.issues.is_empty() && repaired.identical);
    assert_eq!(repaired.backup_lba, status.backup_lba + 7);
    assert!(d.align_ntfs_backup(&mut image, 1, |_, _| true).is_err());
}

#[test]
fn ntfs_exact_end_and_bitmap() {
    // Include final LBAs immediately before the backup GPT and volume sizes
    // just below and above both cluster and 64-cluster map boundaries.
    let size = 40u64 << 20;
    let mut image = Cursor::new(vec![0; size as usize]);
    for (spc, tail) in [
        (8, 0),
        (8, 1),
        (8, 2),
        (8, 3),
        (8, 4),
        (8, 5),
        (8, 6),
        (8, 7),
        (8, 8),
        (8, 31),
        (8, 511),
        (4, 1),
        (16, 9),
    ] {
        let mut d = Disk::new(size, 512, Scheme::Gpt).unwrap();
        let n = (24u64 << 11) + tail;
        d.add(2048, n, "", "VOL").unwrap();
        let stop = (2048 + n) * 512;
        image.seek(SeekFrom::Start(stop)).unwrap();
        image.write_all(&[0x73; 512]).unwrap();
        d.format_with_cluster(&mut image, 1, "NTFS", "DATA", spc * 512, |_, _| true)
            .unwrap_or_else(|e| panic!("spc={spc} tail={tail} {e}"));
        d.save(&mut image).unwrap();
        let report = d.inspect_boot(&mut image, 1).unwrap();
        assert!(
            report.identical && report.primary_valid && report.backup_valid,
            "{report:?}"
        );
        assert_eq!(report.backup_lba, 2048 + n - 1);
        let bytes = image.get_ref();
        let vbr = &bytes[1 << 20..(1 << 20) + 512];
        assert_eq!(u64::from_le_bytes(vbr[40..48].try_into().unwrap()) + 1, n);
        assert_eq!(&bytes[stop as usize - 512..stop as usize], vbr);
        assert!(
            bytes[stop as usize..stop as usize + 512]
                .iter()
                .all(|b| *b == 0x73)
        );
        let mut file = Cursor::new(vec![9u8; 9697]);
        d.write_file(&mut image, 1, "/payload.bin", &mut file, 9697, |_, _| true)
            .unwrap();
        let again = d.inspect_boot(&mut image, 1).unwrap();
        assert_eq!(again.backup_lba, 2048 + n - 1);
        assert!(again.identical);
    }
}
const CASES: [(&str, u32); 4] = [
    ("FAT32", 512),
    ("exFAT", 512),
    ("exFAT", 4096),
    ("NTFS", 512),
];

#[test]
fn each_copy_can_replace_a_fully_erased_peer() {
    for (fs, ss) in CASES {
        let (mut d, mut image) = volume(fs, ss);
        let boot = d.inspect_boot(&mut image, 1).unwrap();
        assert!(
            boot.primary_valid && boot.backup_valid && boot.identical,
            "fresh {boot:?}"
        );
        assert!(d.repair_boot(&mut image, 1).is_err());
        let signature = crc32fast::hash(image.get_ref());
        for main in [true, false] {
            let pos = if main {
                boot.primary_lba
            } else {
                boot.backup_lba
            } as usize
                * ss as usize;
            let n = boot.sectors as usize * ss as usize;
            image.get_mut()[pos..pos + n].fill(0);
            d = read(&mut image, d.size, ss).unwrap();
            let damaged = d.inspect_boot(&mut image, 1).unwrap();
            assert_eq!(damaged.fs, fs);
            assert!(
                damaged.repairable()
                    && damaged.primary_valid != main
                    && damaged.backup_valid == main,
                "{damaged:?}"
            );
            let p = d.partition(1).unwrap();
            let cat = layout::catalogue_boot(&mut image, d.size, ss, p.start, p.sectors).unwrap();
            assert_eq!(cat.fs, fs);
            assert_eq!(
                cat.used_lba,
                if main {
                    boot.backup_lba
                } else {
                    boot.primary_lba
                }
            );
            let from = cat.used_lba as usize * ss as usize;
            assert_eq!(cat.data, &image.get_ref()[from..from + n]);
            assert!(image.get_ref()[pos..pos + n].iter().all(|byte| *byte == 0));
            let result = d.repair_boot(&mut image, 1).unwrap();
            assert_eq!(result, boot);
            assert_eq!(d.partition(1).unwrap().label, "BOOT");
            assert_eq!(crc32fast::hash(image.get_ref()), signature);
        }
    }
}

fn checksum(region: &mut [u8], ss: usize) {
    let (body, out) = region.split_at_mut(ss * 11);
    let mut sum = 0u32;
    for (i, &b) in body.iter().enumerate() {
        if !matches!(i, 106 | 107 | 112) {
            sum = sum.rotate_right(1).wrapping_add(u32::from(b))
        }
    }
    for word in out.as_chunks_mut::<4>().0 {
        *word = sum.to_le_bytes()
    }
}

#[test]
fn two_valid_but_distinct_heads_never_get_an_automatic_winner() {
    for (fs, ss) in CASES {
        let (mut d, mut image) = volume(fs, ss);
        let boot = d.inspect_boot(&mut image, 1).unwrap();
        let s = ss as usize;
        let backup = boot.backup_lba as usize * s;
        let copy = &mut image.get_mut()[backup..backup + boot.sectors as usize * s];
        copy[match fs {
            "NTFS" => 72,
            "FAT32" => 67,
            _ => 100,
        }] ^= 0x15;
        if fs == "exFAT" {
            checksum(copy, s)
        }
        let before = crc32fast::hash(image.get_ref());
        let report = d.inspect_boot(&mut image, 1).unwrap();
        assert!(
            report.conflict
                && report.primary_valid
                && report.backup_valid
                && !report.repairable()
                && !report.identical,
            "{report:?}"
        );
        assert!(d.repair_boot(&mut image, 1).is_err());
        assert_eq!(before, crc32fast::hash(image.get_ref()))
    }
}

#[test]
fn double_damage_and_untrusted_metadata_are_rejected() {
    // A stale, valid-looking backup must not replace a BPB that opted out.
    {
        let (mut d, mut image) = volume("FAT32", 512);
        let pos = d.partition(1).unwrap().start as usize * 512 + 50;
        image.get_mut()[pos..pos + 2].fill(0);
        let report = d.inspect_boot(&mut image, 1).unwrap();
        assert!(report.conflict && !report.repairable());
        assert!(d.repair_boot(&mut image, 1).is_err());
        assert_eq!(&image.get_ref()[pos..pos + 2], &[0, 0]);
    }
    for (fs, ss) in CASES {
        let (mut d, mut image) = volume(fs, ss);
        let boot = d.inspect_boot(&mut image, 1).unwrap();
        for side in [boot.primary_lba, boot.backup_lba] {
            let start = (side * u64::from(ss)) as usize;
            let copy = &mut image.get_mut()[start..start + boot.sectors as usize * ss as usize];
            match fs {
                "FAT32" => copy[ss as usize + 484] ^= 1,
                "NTFS" => copy[48..56].fill(255),
                _ => copy[ss as usize * 11 + 4] ^= 1,
            }
        }
        let report = d.inspect_boot(&mut image, 1).unwrap();
        assert!(
            !report.primary_valid && !report.backup_valid && !report.repairable(),
            "{report:?}"
        );
        let before = crc32fast::hash(image.get_ref());
        assert!(d.repair_boot(&mut image, 1).is_err());
        assert_eq!(before, crc32fast::hash(image.get_ref()))
    }
}

struct Fault {
    inner: Cursor<Vec<u8>>,
    lo: u64,
}
impl Read for Fault {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let start = self.inner.position();
        if start <= self.lo && self.lo < start + b.len() as u64 {
            return Err(io::Error::other("simulated media error"));
        }
        self.inner.read(b)
    }
}
impl Seek for Fault {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        self.inner.seek(p)
    }
}
impl Write for Fault {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        panic!("write on read error")
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[test]
fn read_failure_is_not_interpreted_as_a_bad_boot_sector() {
    let (mut d, mut image) = volume("NTFS", 512);
    let boot = d.inspect_boot(&mut image, 1).unwrap();
    let mut fault = Fault {
        inner: image,
        lo: boot.backup_lba * 512,
    };
    let error = d.repair_boot(&mut fault, 1).unwrap_err();
    assert_eq!(error.to_string(), "simulated media error");
}
