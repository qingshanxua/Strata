//! Corrupt one of two boot areas in a memory copy and restore it. Refuse to
//! touch existing outputs. The original files are only opened for reading.
use layout::{Disk, Scheme, read};
use std::{
    env,
    fs::{File, create_dir},
    io::{self, Cursor, Read, Write},
    path::PathBuf,
};

fn main() -> io::Result<()> {
    let dir = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("Pass directory prepared by verify_boot.sh"))?;
    let out = dir.join("restored");
    create_dir(&out)?;
    for fs in ["FAT32", "exFAT", "NTFS"] {
        let path = dir.join(format!("{fs}.img"));
        if !path.is_file() || path.metadata()?.len() != 64 << 20 {
            return Err(io::Error::other("Expected a 64 MiB regular file"));
        }
        let size = 66 << 20;
        let mut file = Cursor::new(vec![0; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, 64 * 2048, "", "test")?;
        File::open(path)?.read_exact(&mut file.get_mut()[1 << 20..65 << 20])?;
        d.save(&mut file)?;
        d = read(&mut file, size, 512)?;
        let report = d.inspect_boot(&mut file, 1)?;
        println!("before {report:?}");
        assert_eq!(report.fs, fs);
        assert!(report.primary_valid && report.backup_valid && report.identical);
        for (side, lba) in [("main", report.primary_lba), ("backup", report.backup_lba)] {
            let start = lba as usize * 512;
            file.get_mut()[start..start + report.sectors as usize * 512].fill(0);
            d = read(&mut file, size, 512)?;
            let before = d.inspect_boot(&mut file, 1)?;
            assert!(before.repairable());
            let after = d.repair_boot(&mut file, 1)?;
            assert_eq!(after, report);
            let mut restored = File::create_new(out.join(format!("{fs}-{side}.img")))?;
            restored.write_all(&file.get_ref()[1 << 20..65 << 20])?;
            println!("repaired {fs} {side}");
        }
    }
    Ok(())
}
