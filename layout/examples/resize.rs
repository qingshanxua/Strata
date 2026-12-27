//! Test a standalone NTFS/exFAT image produced by independent tools.
//! Inputs are read-only, each output file must be new.
use layout::{Disk, Scheme, read};
use std::{
    env,
    fs::{File, create_dir},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};
fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1).map(PathBuf::from);
    let input = args
        .next()
        .ok_or_else(|| io::Error::other("Pass a standalone 64 MiB image"))?;
    let output = args
        .next()
        .ok_or_else(|| io::Error::other("Pass a new output folder"))?;
    if !input.is_file() || input.metadata()?.len() != 64 << 20 {
        return Err(io::Error::other("Expected a 64 MiB regular file"));
    }
    create_dir(&output)?;
    let mut src = File::open(input)?;
    let mut rw = File::create_new(output.join("resize.gpt"))?;
    let size = 168u64 << 20;
    rw.set_len(size)?;
    let mut d = Disk::new(size, 512, Scheme::Gpt)?;
    d.add(2048, 64 * 2048, "", "test")?;
    rw.seek(SeekFrom::Start(1 << 20))?;
    io::copy(&mut src, &mut rw)?;
    d.save(&mut rw)?;
    d = read(&mut rw, size, 512)?;
    let fs = d.partition(1)?.fs.clone();
    println!("{:?}", d.partition(1)?);
    for target in [160, 40, 16, 32] {
        d.resize(&mut rw, 1, target * 2048, |a, b| a <= b)?;
        d.save(&mut rw)?;
        d = read(&mut rw, size, 512)?;
        assert_eq!(d.partition(1)?.fs, fs);
        assert_eq!(d.partition(1)?.fs_bytes, Some(target << 20));
        println!("resized {fs} to {target} MiB");
        rw.seek(SeekFrom::Start(1 << 20))?;
        let mut output_file = File::create_new(output.join(format!("{fs}-{target}.img")))?;
        io::copy(&mut (&mut rw).take(target << 20), &mut output_file)?;
    }
    Ok(())
}
