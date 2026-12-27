//! Optional Windows-style GPT with real formatted FAT32 and NTFS test volumes.
//! This is a reduced test layout without an installed operating system.
use std::{
    fs::File,
    io::{self, Read},
    path::PathBuf,
};
use vdisk::{convert_with_sector, Disk, Format};

#[test]
#[ignore = "requires optional generated GPT/ESP/MSR/NTFS fixture"]
fn system_layout_export() -> io::Result<()> {
    let test = PathBuf::from(
        std::env::var_os("VDISK_SYSTEM_FIXTURE").expect("specify generated test folder"),
    );
    let source = test.join("system.raw");
    let target = test.join("system.vhdx");
    let mut raw = Disk::open(&source)?;
    let n = raw.len();
    assert_eq!(raw.format(), Format::Raw);
    assert_eq!(n, 512 << 20);
    let mut out = File::create_new(&target)?;
    convert_with_sector(
        &mut raw,
        n,
        &mut out,
        Format::Vhdx,
        "system.vhdx",
        512,
        |_, _| true,
    )?;
    println!("VHDX {} bytes, guest {} bytes", out.metadata()?.len(), n);
    drop(out);
    let mut view = Disk::open(target)?;
    assert_eq!(view.format(), Format::Vhdx);
    assert_eq!(view.len(), n);
    assert_eq!(view.sector_size(), 512);
    let mut a = vec![0; 1 << 20];
    let mut b = vec![0; 1 << 20];
    let mut reference = File::open(source)?;
    for i in 0..512 {
        reference.read_exact(&mut a)?;
        view.read_exact(&mut b)?;
        assert!(a == b, "VHDX mismatch in MiB {i}");
    }
    Ok(())
}
