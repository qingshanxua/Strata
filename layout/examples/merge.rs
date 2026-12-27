//! Controlled partition-merge fixtures. No existing data is opened.
use layout::{Disk, Scheme, read};
use std::{
    env,
    fs::{File, create_dir},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};
const MIB: u64 = 1 << 20;

fn main() -> io::Result<()> {
    let out = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("Pass a fresh output directory"))?;
    create_dir(&out)?;
    for (left, right, mib, ss) in [
        ("FAT16", "FAT16", 16, 512),
        ("FAT32", "exFAT", 48, 512),
        ("exFAT", "FAT16", 16, 512),
        ("exFAT", "exFAT", 32, 4096),
        ("NTFS", "NTFS", 32, 512),
    ] {
        let stem = format!("{left}-{right}-{ss}");
        let mut file = File::create_new(out.join(format!("{stem}.gpt")))?;
        let mut stage = File::create_new(out.join(format!("{stem}.tmp")))?;
        let size = (2 * mib + 2) * MIB;
        file.set_len(size)?;
        let unit = MIB / u64::from(ss);
        let mut d = Disk::new(size, ss, Scheme::Gpt)?;
        d.add(unit, mib * unit, "", "Keep")?;
        d.add((mib + 1) * unit, mib * unit, "", "Import")?;
        d.format(&mut file, 1, left, "KEEP", |_, _| true)?;
        d.format(&mut file, 2, right, "IMPORT", |_, _| true)?;
        d.write_file(
            &mut file,
            1,
            "/TEXT.TXT",
            &mut &b"Left tree\n"[..],
            10,
            |_, _| true,
        )?;
        d.write_file(
            &mut file,
            2,
            "/TEXT.TXT",
            &mut &b"Right tree\n"[..],
            11,
            |_, _| true,
        )?;
        d.mkdir(&mut file, 2, "/DIR")?;
        d.mkdir(&mut file, 2, "/DIR/EMPTY")?;
        d.write_file(
            &mut file,
            2,
            "/DIR/SAMPLE.BIN",
            &mut io::repeat(0x58),
            2 * MIB + 123,
            |_, _| true,
        )?;
        d.save(&mut file)?;
        d.merge_with_scratch(&mut file, 1, 2, "ARCHIVE", &mut stage, |i, n| i <= n)?;
        d.save(&mut file)?;
        file.sync_all()?;
        let after = read(&mut file, size, ss)?;
        assert!(after.primary_valid && after.backup_valid);
        assert_eq!(after.partitions.len(), 1);
        assert_eq!(after.partition(1)?.label, "KEEP");
        assert_eq!(after.partition(1)?.sectors, 2 * mib * unit);
        file.seek(SeekFrom::Start(MIB))?;
        let mut volume = File::create_new(out.join(format!("{stem}.img")))?;
        io::copy(&mut file.take(2 * mib * MIB), &mut volume)?;
        println!("{stem} OK");
    }
    Ok(())
}
