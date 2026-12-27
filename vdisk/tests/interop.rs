//! QEMU round-trip test. See README for the fixture generation and verification commands.
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use vdisk::{convert_named, create_named, Disk, Format};

fn check(path: &Path, expect: Format, data: &[u8]) -> io::Result<()> {
    check_view(Disk::open(path)?, path, expect, data)
}

fn check_view(mut d: Disk, path: &Path, expect: Format, data: &[u8]) -> io::Result<()> {
    assert_eq!(d.format(), expect);
    assert_eq!(d.len(), data.len() as u64);
    let mut bytes = vec![0u8; 16299];
    for (i, slice) in data.chunks(bytes.len()).enumerate() {
        d.read_exact(&mut bytes[..slice.len()])?;
        if let Some(j) = slice.iter().zip(&bytes).position(|(a, b)| a != b) {
            panic!("{} differs at {}", path.display(), i * bytes.len() + j)
        }
    }
    Ok(())
}

#[test]
#[ignore = "uses the optional QEMU interoperability fixtures"]
fn qemu() -> io::Result<()> {
    let lab =
        PathBuf::from(std::env::var_os("VDISK_QEMU_LAB").expect("specify a new fixture folder"));
    let input = fs::read(lab.join("fixture.raw"))?;
    // More than one physical refcount page, mixed high and low entropy,
    // shared host clusters, zero holes and a short final cluster.
    let mut data = vec![0x35; 16 * 1024 * 1024 + 512];
    data[1024 * 1024..2 * 1024 * 1024].fill(0);
    let mut state = 37u32;
    for b in &mut data[3 * 1024 * 1024..13 * 1024 * 1024] {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (state >> 24) as u8;
    }
    let reference = lab.join("compressible.raw");
    let destination = lab.join("deflate.qcow2");
    let mut f = File::create_new(&reference)?;
    io::Write::write_all(&mut f, &data)?;
    drop(f);
    let mut compressed = File::create_new(&destination)?;
    vdisk::compress_qcow2(&mut Disk::open(&reference)?, &mut compressed, |_, _| true)?;
    assert!(compressed.metadata()?.len() < 12 * 1024 * 1024);
    drop(compressed);
    check(&destination, Format::Qcow2, &data)?;
    drop(data);
    use Format::*;
    let cases = [
        (VhdFixed, "fixed.vpc"),
        (VhdDynamic, "vpc"),
        (Vhdx, "vhdx"),
        (Vdi, "vdi"),
        (Vmdk, "vmdk"),
        (Qcow2, "qcow2"),
        (Parallels, "parallels"),
        (Raw, "raw"),
    ];
    let mut failures = Vec::new();
    for (fmt, suffix) in cases {
        let name = match fmt {
            Raw => "fixture.raw".to_string(),
            VhdFixed => "orig-fixed.vpc".to_string(),
            _ => format!("orig.{suffix}"),
        };
        match check(&lab.join(&name), fmt, &input) {
            Ok(()) => println!("Read {name} OK"),
            Err(e) => failures.push(format!("{name}: {e}")),
        }
        let out = format!("rust.{suffix}");
        let mut f = File::create_new(lab.join(&out))?;
        let mut src = io::Cursor::new(&input);
        convert_named(&mut src, input.len() as u64, &mut f, fmt, &out, |_, _| true)?;
        drop(f);
        check(&lab.join(&out), fmt, &input)?;
        let empty = format!("blank.{suffix}");
        let mut f = File::create_new(lab.join(&empty))?;
        create_named(&mut f, input.len() as u64, fmt, &empty, |_, _| true)?;
        drop(f);
        let mut img = Disk::open(lab.join(&empty))?;
        img.seek(SeekFrom::End(-65536))?;
        let mut buf = vec![];
        img.read_to_end(&mut buf)?;
        assert_eq!(buf.len(), 65536);
        assert!(buf.iter().all(|v| *v == 0));
        let mut original = Disk::open(lab.join(&name))?;
        let mut expected = input.clone();
        for (stem, extra) in [("compact", 0), ("expanded", 3 * 1024 * 1024 + 512)] {
            let out = format!("{stem}.{suffix}");
            let mut f = File::create_new(lab.join(&out))?;
            expected.resize(input.len() + extra, 0);
            vdisk::resize(
                &mut original,
                &mut f,
                fmt,
                &out,
                expected.len() as u64,
                |_, _| true,
            )?;
            drop(f);
            check(&lab.join(&out), fmt, &expected)?;
        }
    }
    for (name, format) in [
        ("orig-compressed.qcow2", Qcow2),
        ("orig-extended.qcow2", Qcow2),
        ("orig-old.qcow2", Qcow2),
        ("orig-compressed.vmdk", Vmdk),
        ("orig-split-s001.vmdk", Vmdk),
    ] {
        match check(&lab.join(name), format, &input) {
            Ok(()) => println!("Read {name} OK"),
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }
    let mut four = File::create_new(lab.join("native4k.vhdx"))?;
    let length = (input.len() as u64) / 4096 * 4096;
    vdisk::convert_with_sector(
        &mut io::Cursor::new(&input),
        length,
        &mut four,
        Vhdx,
        "native4k.vhdx",
        4096,
        |_, _| true,
    )?;
    drop(four);
    check(&lab.join("native4k.vhdx"), Vhdx, &input[..length as usize])?;
    let split = lab.join("orig-split.vmdk");
    let extent = lab.join("orig-split-s001.vmdk");
    let view = Disk::from_vmdk_parts(File::open(&split)?, vec![File::open(extent)?])?;
    check_view(view, &split, Vmdk, &input)?;
    println!("Read split VMDK with explicit part OK");
    let mut delta = input;
    delta[1536..1536 + 4096].fill(0x5a);
    delta[65536..131072].fill(0);
    for (name, base, fmt) in [
        ("delta.qcow2", "fixture.raw", Qcow2),
        ("delta-extended.qcow2", "orig.qcow2", Qcow2),
        ("delta.vmdk", "orig.vmdk", Vmdk),
    ] {
        let path = lab.join(name);
        assert!(Disk::open(&path).is_err());
        let view = Disk::with_parent(File::open(&path)?, Disk::open(lab.join(base))?)?;
        check_view(view, &path, fmt, &delta)?;
        println!("Read {name} with explicit parent OK");
    }
    assert!(failures.is_empty(), "{failures:?}");
    Ok(())
}
