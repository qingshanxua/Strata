//! Generate disposable interoperability fixtures under a fresh directory.
//! No input path is opened for writing; existing output directories are rejected.
use layout::{Disk, Scheme, read, scan};
use std::{
    env,
    fs::{File, create_dir},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

const MIB: u64 = 1 << 20;
const TEXT: &[u8] = b"Strata independent volume verification\n";

fn main() -> io::Result<()> {
    let dir = PathBuf::from(
        env::args_os()
            .nth(1)
            .ok_or_else(|| io::Error::other("Pass a fresh output directory"))?,
    );
    create_dir(&dir)?;
    for (fs, size, ss) in [
        ("FAT12", 1, 512),
        ("FAT16", 16, 512),
        ("FAT32", 48, 512),
        ("FAT16", 32, 4096),
        ("exFAT", 32, 512),
        ("exFAT", 32, 4096),
        ("NTFS", 32, 512),
        ("ext2", 32, 512),
        ("ext3", 32, 512),
        ("ext4", 32, 512),
        ("Btrfs", 128, 512),
    ] {
        let bytes = (size + 4) * MIB;
        let s = u64::from(ss);
        let mut d = Disk::new(bytes, ss, Scheme::Gpt)?;
        let mut file = File::create_new(dir.join(format!("{fs}-{ss}.gpt")))?;
        file.set_len(bytes)?;
        d.add(MIB / s, size * MIB / s, "", "测试")?;
        d.format(&mut file, 1, fs, "STRATA", |_, _| true)?;
        if matches!(fs, "FAT12" | "FAT16" | "FAT32" | "NTFS" | "exFAT") {
            d.mkdir(&mut file, 1, "/CHECK")?;
            d.write_file(
                &mut file,
                1,
                "/CHECK/SOURCE.TXT",
                &mut &TEXT[..],
                TEXT.len() as u64,
                |_, _| true,
            )?;
            d.rename(&mut file, 1, "/CHECK/SOURCE.TXT", "/CHECK/RESULT.TXT")?;
            d.set_label(&mut file, 1, "STRATA")?;
            let serial = if fs == "NTFS" {
                0x13579BDF2468ACE1
            } else {
                0x2468ACE1
            };
            d.set_serial(&mut file, 1, serial)?;
        }
        if matches!(fs, "FAT16" | "FAT32") {
            d.resize(&mut file, 1, (size + 1) * MIB / s, |_, _| true)?;
        }
        d.move_partition(&mut file, 1, 2 * MIB / s, |_, _| true)?;
        d.save(&mut file)?;
        file.sync_all()?;
        let after = read(&mut file, bytes, ss)?;
        assert!(after.primary_valid && after.backup_valid);
        let p = after.partition(1)?;
        assert_eq!(p.fs, fs);
        assert_eq!(p.label, "STRATA");
        let hits = scan(&mut file, bytes, ss, 0, 0, MIB / s, |_, _| true)?;
        assert!(hits.iter().any(|h| h.start == p.start && h.fs == fs));
        file.seek(SeekFrom::Start(p.start * s))?;
        let mut vol = File::create_new(dir.join(format!("{fs}-{ss}.img")))?;
        io::copy(&mut file.take(p.sectors * s), &mut vol)?;
        println!("{fs} {ss} {} {}", p.start, p.sectors);
    }
    let bytes = 24 * MIB;
    let mut file = File::create_new(dir.join("logical.mbr"))?;
    file.set_len(bytes)?;
    let mut d = Disk::new(bytes, 512, Scheme::Mbr)?;
    d.quick(7)?;
    d.set_active(1, true)?;
    d.save(&mut file)?;
    assert_eq!(read(&mut file, bytes, 512)?.partitions.len(), 7);
    Ok(())
}
