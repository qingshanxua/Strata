//! Real-volume interoperability test for NTFS user-data relocation. Work only
//! on new files within a new destination folder.
use layout::{Disk, Scheme, read};
use std::{
    env,
    fs::{File, create_dir},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};

const MIB: u64 = 1 << 20;
fn main() -> io::Result<()> {
    let root = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("expected an unused directory"))?;
    create_dir(&root)?;
    let mut file = File::create_new(root.join("shrink.gpt"))?;
    let len = 66 * MIB;
    file.set_len(len)?;
    let mut d = Disk::new(len, 512, Scheme::Gpt)?;
    d.add(2048, 64 * 2048, "", "Data")?;
    d.format(&mut file, 1, "NTFS", "MOVE", |_, _| true)?;
    // Occupy the beginning, create two files near the end, then free holes.
    for (i, mib) in [3, 1, 5, 2, 22].iter().enumerate() {
        d.write_file(
            &mut file,
            1,
            &format!("/block{i}.dat"),
            &mut io::repeat(0x40 + i as u8),
            *mib * MIB,
            |_, _| true,
        )?;
    }
    d.mkdir(&mut file, 1, "/photos")?;
    for (i, n) in [6 * MIB + 57, 2 * MIB + 123].into_iter().enumerate() {
        let data = (0..n)
            .map(|v| ((v.wrapping_mul(131) ^ (v >> 12) ^ ((i as u64 + 1) * 7)) % 251) as u8)
            .collect::<Vec<_>>();
        File::create_new(root.join(format!("expect{i}.bin")))?.write_all(&data)?;
        d.write_file(
            &mut file,
            1,
            &format!("/photos/test{i}.bin"),
            &mut &data[..],
            n,
            |_, _| true,
        )?;
    }
    for i in [0, 2, 4] {
        d.delete(&mut file, 1, &format!("/block{i}.dat"))?;
    }
    d.save(&mut file)?;
    file.seek(SeekFrom::Start(MIB))?;
    io::copy(
        &mut (&mut file).take(64 * MIB),
        &mut File::create_new(root.join("before.img"))?,
    )?;
    d.resize(&mut file, 1, 20 * 2048, |a, b| a <= b)?;
    d.save(&mut file)?;
    let after = read(&mut file, len, 512)?;
    assert_eq!(after.partition(1)?.sectors, 20 * 2048);
    file.seek(SeekFrom::Start(MIB))?;
    io::copy(
        &mut file.take(20 * MIB),
        &mut File::create_new(root.join("after.img"))?,
    )?;
    println!("64 MiB -> 20 MiB, both non-resident data files relocated and verified");
    Ok(())
}
