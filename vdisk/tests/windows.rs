//! Independent fixtures made by Windows CreateVirtualDisk in tests/make_windows.py.
//! The fixture paths are chosen by the test. The same filenames in child metadata
//! are deliberately ignored by Disk::with_parent.
use std::{
    fs::{self, File},
    io::{self, Read},
    path::PathBuf,
};
use vdisk::{Disk, Format};

#[test]
#[ignore = "requires optional native Windows VHD/VHDX fixtures"]
fn windows_fixed_and_differencing() -> io::Result<()> {
    let dir =
        PathBuf::from(std::env::var_os("VDISK_QEMU_LAB").expect("specify the QEMU fixture folder"));
    let bytes = fs::read(dir.join("fixture.raw"))?;
    let base = dir.join("windows-test");
    let mut fixed = Disk::open(base.join("fixed.vhdx"))?;
    assert_eq!(fixed.format(), Format::Vhdx);
    assert_eq!(fixed.len(), 8 << 20);
    let mut data = vec![0; 8 << 20];
    fixed.read_exact(&mut data)?;
    assert!(data.iter().all(|&v| v == 0));
    for (suffix, sector, kind) in [
        ("vhd", 512, Format::VhdDynamic),
        ("vhdx", 512, Format::Vhdx),
        ("4k.vhdx", 4096, Format::Vhdx),
    ] {
        let path = base.join(format!("child.{suffix}"));
        let parent = Disk::open(base.join(format!("base.{suffix}")))?;
        assert!(Disk::open(&path).is_err());
        let mut disk = Disk::with_parent(File::open(path)?, parent)?;
        let len = bytes.len() / sector * sector;
        assert_eq!(disk.len(), len as u64);
        assert_eq!(disk.sector_size(), sector as u32);
        assert_eq!(disk.format(), kind);
        println!("{} {}", disk.description(), disk.len());
        for chunk in bytes[..len].chunks(data.len()) {
            disk.read_exact(&mut data[..chunk.len()])?;
            assert!(chunk == &data[..chunk.len()]);
        }
    }
    Ok(())
}
