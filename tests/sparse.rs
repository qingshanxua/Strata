//! Work only on new staging files in a private temporary directory.
use layout::Scheme;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::windows::fs::MetadataExt,
};
use strata::{edit::create_raw, flow::Meter};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;

#[test]
fn sparse_rejects_full_wipe_and_collisions() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("新.img");
    let m = &Meter::default();
    for fs in ["ext2", "ext3", "ext4", "Btrfs", "unknown"] {
        assert!(create_raw(&file, 64 << 20, 512, (Scheme::Gpt, 1, fs), true, m).is_err());
        assert!(!file.exists());
    }
    assert!(create_raw(&file, 64 << 20, 512, (Scheme::Gpt, 0, ""), true, m).is_err());
    fs::write(&file, b"original")?;
    assert!(create_raw(&file, 64 << 20, 512, (Scheme::Gpt, 1, ""), true, m).is_err());
    assert_eq!(fs::read(&file)?, b"original");
    assert_eq!(fs::read_dir(root.path())?.count(), 1);
    Ok(())
}
#[test]
#[ignore = "requires a local temporary volume supporting Windows sparse files"]
fn large_single_gpt_512_and_4kn() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    for (ss, len) in [(512, 3u64 << 40), (4096, 9u64 << 40)] {
        let file = root.path().join(format!("sparse-{ss}.img"));
        create_raw(
            &file,
            len,
            ss,
            (Scheme::Gpt, 1, ""),
            true,
            &Meter::default(),
        )?;
        let mut fd = File::open(&file)?;
        let info = fd.metadata()?;
        assert_eq!(info.len(), len);
        assert_ne!(info.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE, 0);
        let disk = layout::read(&mut fd, len, ss)?;
        assert!(disk.primary_valid && disk.backup_valid && disk.issues.is_empty());
        assert_eq!(disk.partitions.len(), 1);
        let p = &disk.partitions[0];
        assert!(p.sectors * u64::from(ss) > 2u64 << 40);
        if ss == 512 {
            assert!(p.sectors > u64::from(u32::MAX));
        }
        assert_eq!(p.start * u64::from(ss), 1 << 20);
        assert_eq!(p.start + p.sectors - 1, disk.last_usable);
        let mut buf = [1u8; 4096];
        fd.seek(SeekFrom::Start(2u64 << 40))?;
        fd.read_exact(&mut buf)?;
        assert!(buf.iter().all(|v| *v == 0));
        fd.seek(SeekFrom::Start(len - u64::from(ss)))?;
        fd.read_exact(&mut buf[..8])?;
        assert_eq!(&buf[..8], b"EFI PART");
        println!("large GPT {ss}: {} sectors", p.sectors);
    }
    Ok(())
}

/// Independent in-memory block stream for geometries beyond a host volume's
/// maximum file length. Only the bytes written by the partitioner are stored.
#[test]
fn twenty_tib_4kn_memory_stream() -> anyhow::Result<()> {
    use std::{
        collections::BTreeMap,
        io::{self, Write},
    };
    const SIZE: u64 = 20 << 40;
    #[derive(Default)]
    struct Blocks {
        at: u64,
        bytes: BTreeMap<u64, u8>,
    }
    impl Seek for Blocks {
        fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
            let at = match offset {
                SeekFrom::Start(v) => Some(v),
                SeekFrom::Current(v) => self.at.checked_add_signed(v),
                SeekFrom::End(v) => SIZE.checked_add_signed(v),
            }
            .filter(|a| *a <= SIZE)
            .ok_or(io::ErrorKind::InvalidInput)?;
            self.at = at;
            Ok(at)
        }
    }
    impl Read for Blocks {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            let n = b.len().min((SIZE - self.at) as usize);
            let end = self.at + n as u64;
            b[..n].fill(0);
            for (&k, &v) in self.bytes.range(self.at..end) {
                b[(k - self.at) as usize] = v
            }
            self.at = end;
            Ok(n)
        }
    }
    impl Write for Blocks {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            assert!(self.bytes.len() + b.len() <= 1 << 20);
            assert!(self.at + b.len() as u64 <= SIZE);
            for &v in b {
                self.bytes.insert(self.at, v);
                self.at += 1
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut stream = Blocks::default();
    let mut d = layout::Disk::new(SIZE, 4096, Scheme::Gpt)?;
    d.quick(1)?;
    d.save(&mut stream)?;
    let readback = layout::read(&mut stream, SIZE, 4096)?;
    assert!(readback.primary_valid && readback.backup_valid && readback.issues.is_empty());
    assert_eq!(readback.partitions.len(), 1);
    let p = &readback.partitions[0];
    assert!(p.sectors > u64::from(u32::MAX));
    assert_eq!(p.start, 256);
    assert_eq!(p.start + p.sectors, SIZE / 4096 - 5);
    assert_eq!(p.start + p.sectors - 1, d.last_usable);
    Ok(())
}
