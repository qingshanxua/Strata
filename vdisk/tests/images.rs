use std::{
    fs::File,
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
};
use tempfile::tempfile;
use vdisk::{convert, convert_named, create, Disk, Format};

const M: usize = 1024 * 1024;

#[test]
fn preserve_native_4k_geometry() {
    let payload = pattern(2 * M + 4096);
    let mut out = tempfile().unwrap();
    let size = payload.len() as u64;
    vdisk::convert_with_sector(
        &mut Cursor::new(&payload),
        size,
        &mut out,
        Format::Vhdx,
        "test.vhdx",
        4096,
        |_, _| true,
    )
    .unwrap();
    let mut disk = Disk::from_file(out).unwrap();
    assert_eq!(disk.sector_size(), 4096);
    let mut bytes = Vec::new();
    disk.read_to_end(&mut bytes).unwrap();
    assert!(bytes == payload);
    let mut wrong = tempfile().unwrap();
    assert!(
        vdisk::create_with_sector(&mut wrong, size, Format::VhdDynamic, "", 4096, |_, _| true)
            .is_err()
    );
    assert!(
        vdisk::create_with_sector(&mut wrong, size + 512, Format::Vhdx, "", 4096, |_, _| true)
            .is_err()
    );
    assert_eq!(wrong.metadata().unwrap().len(), 0);
}

fn overwrite(f: &mut File, off: u64, data: &[u8]) {
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(data).unwrap();
}
fn blank(kind: Format, n: u64) -> File {
    let mut f = tempfile().unwrap();
    create(&mut f, n, kind, |_, _| true).unwrap();
    f
}
fn pattern(n: usize) -> Vec<u8> {
    let mut raw = vec![0; n];
    for i in 0..(n / 3).min(12291) {
        raw[i] = (i * 73 ^ i / 7) as u8;
        raw[n - 1 - i] = (i * 211 ^ i / 13) as u8;
    }
    raw
}

#[test]
fn all_formats_and_random_seeks() {
    let bytes = pattern(6 * M + 3 * 512);
    let n = bytes.len() as u64;
    for kind in Format::OUTPUTS {
        let mut f = tempfile().unwrap();
        let mut last = None;
        let mut cur = Cursor::new(&bytes);
        cur.set_position(513);
        convert_named(
            &mut cur,
            n,
            &mut f,
            kind,
            "中文 空格.vmdk",
            |done, total| {
                assert_eq!(total, n);
                assert!(done >= last.unwrap_or(0) && done <= total);
                last = Some(done);
                true
            },
        )
        .unwrap();
        assert_eq!(last, Some(n));
        let mut d = Disk::from_file(f).unwrap();
        assert_eq!(d.format(), kind);
        assert_eq!(d.len(), n);
        assert_eq!(d.sector_size(), 512);
        assert!(!d.is_empty());
        assert!(!d.description().is_empty());
        for offset in [
            0,
            510,
            4095,
            32749,
            65530,
            2 * M - 4,
            4 * M - 4096,
            bytes.len() - 2011,
        ] {
            let end = (offset + 15437).min(bytes.len());
            d.seek(SeekFrom::Start(offset as u64)).unwrap();
            let mut read = vec![0; end - offset];
            d.read_exact(&mut read).unwrap();
            assert!(read == bytes[offset..end], "{} at {offset}", kind);
        }
        assert!(d.seek(SeekFrom::End(-((n + 1) as i64))).is_err());
        d.seek(SeekFrom::End(100)).unwrap();
        assert_eq!(d.read(&mut [0; 4]).unwrap(), 0);
        d.rewind().unwrap();
        let mut all = Vec::new();
        d.read_to_end(&mut all).unwrap();
        assert!(all == bytes, "{} full copy", kind);
        let mut piece = d.slice(n - 2000, 1999).unwrap();
        let mut part = Vec::new();
        piece.read_to_end(&mut part).unwrap();
        assert_eq!(part, &bytes[bytes.len() - 2000..bytes.len() - 1]);
    }
}
#[test]
fn very_small_images_and_empty_sparse_reads() {
    for fmt in Format::OUTPUTS {
        let f = blank(fmt, 512);
        let mut disk = Disk::from_file(f).unwrap();
        let mut buf = Vec::new();
        disk.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, vec![0; 512]);
        let mut output = tempfile().unwrap();
        let initial = pattern(1024);
        convert(
            &mut Cursor::new(&initial),
            1024,
            &mut output,
            fmt,
            |_, _| true,
        )
        .unwrap();
        let mut disk = Disk::from_file(output).unwrap();
        buf.clear();
        disk.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, initial);
    }
}
#[test]
fn protect_existing_data_and_reject_unsupported_targets() {
    let mut f = tempfile().unwrap();
    f.write_all(b"existing").unwrap();
    for fmt in Format::OUTPUTS {
        assert!(create(&mut f, 512, fmt, |_, _| true).is_err());
        let mut bytes = Vec::new();
        f.rewind().unwrap();
        f.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"existing");
    }
    for f in [Format::Raid, Format::Lvm, Format::Ldm] {
        assert!(create(&mut tempfile().unwrap(), 512, f, |_, _| true).is_err());
    }
    assert!(create(&mut tempfile().unwrap(), 513, Format::Vdi, |_, _| true).is_err());
    let mut src = Cursor::new(vec![0; 512]);
    let e = convert(
        &mut src,
        1024,
        &mut tempfile().unwrap(),
        Format::Vhdx,
        |_, _| true,
    )
    .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    assert!(convert_named(
        &mut src,
        512,
        &mut tempfile().unwrap(),
        Format::Vmdk,
        "../no.vmdk",
        |_, _| true
    )
    .is_err());
}
#[test]
fn cancel_before_and_during_copy() {
    for fmt in Format::OUTPUTS {
        let mut file = tempfile().unwrap();
        let e = create(&mut file, 512, fmt, |_, _| false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert_eq!(file.metadata().unwrap().len(), 0);
        let mut src = Cursor::new(pattern(5 * M));
        let e = convert(&mut src, (5 * M) as u64, &mut file, fmt, |done, _| {
            done == 0
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(src.position() > 0 && src.position() < (5 * M) as u64);
    }
}
#[test]
fn vhd_backup_footer_bitmap_and_malformed_bat() {
    let raw = vec![0x34; 4096];
    let mut f = tempfile().unwrap();
    convert(
        &mut Cursor::new(&raw),
        4096,
        &mut f,
        Format::VhdDynamic,
        |_, _| true,
    )
    .unwrap();
    let end = f.metadata().unwrap().len() - 512;
    overwrite(&mut f, end, b"broken!!");
    overwrite(&mut f, 2048, &[0x7f]);
    let mut d = Disk::from_file(f.try_clone().unwrap()).unwrap();
    assert!(d.description().contains("备用"));
    let mut first = [0; 1024];
    d.read_exact(&mut first).unwrap();
    assert_eq!(&first[..512], &[0; 512]);
    assert_eq!(&first[512..], &[0x34; 512]);
    overwrite(&mut f, 1536, &0u32.to_be_bytes());
    let mut bad = Disk::from_file(f).unwrap();
    assert!(bad.read_exact(&mut first).is_err());
}
#[test]
fn vhdx_backup_headers_regions_and_bitmap_interleaving() {
    let mut f = blank(Format::Vhdx, (4u64 << 30) + 512);
    overwrite(&mut f, 65536, b"oops");
    overwrite(&mut f, 3 * 65536, b"oops");
    // The extra bitmap slot after 2048 payload entries is not a payload.
    overwrite(&mut f, 2 * 1048576 + 2048 * 8, &7u64.to_le_bytes());
    overwrite(
        &mut f,
        2 * 1048576 + 2049 * 8,
        &(4u64 * 1048576 + 6).to_le_bytes(),
    );
    f.set_len(6 * 1048576).unwrap();
    overwrite(&mut f, 4 * 1048576, b"next");
    let mut d = Disk::from_file(f.try_clone().unwrap()).unwrap();
    d.seek(SeekFrom::Start((4u64 << 30) - 4)).unwrap();
    let mut got = [0; 8];
    d.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"\0\0\0\0next");
    overwrite(&mut f, 2 * 65536, b"oops");
    assert!(Disk::from_file(f).is_err());
}
#[test]
fn external_references_and_malformed_layouts_fail_closed() {
    let mut qcow = blank(Format::Qcow2, 1024);
    overwrite(&mut qcow, 8, &4096u64.to_be_bytes());
    assert_eq!(
        Disk::from_file(qcow).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    let mut vm = blank(Format::Vmdk, 1024);
    overwrite(
        &mut vm,
        512,
        b"parentCID=12345678\nparentFileNameHint=\"fake.img\"\n\0",
    );
    assert_eq!(
        Disk::from_file(vm).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    let mut vdi = blank(Format::Vdi, 4096);
    overwrite(&mut vdi, 76, &4u32.to_le_bytes());
    assert_eq!(
        Disk::from_file(vdi).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    let mut par = blank(Format::Parallels, 512);
    overwrite(&mut par, 28, &[0; 4]);
    assert!(Disk::from_file(par).is_err());
    let mut vhd = blank(Format::VhdFixed, 1024);
    overwrite(&mut vhd, 1024 + 64, &[0; 4]);
    assert!(Disk::from_file(vhd).is_err());
    let mut short = tempfile().unwrap();
    short.write_all(b"QFI\xfb").unwrap();
    assert!(Disk::from_file(short.try_clone().unwrap()).is_err());
    assert_eq!(Disk::raw(short).unwrap().len(), 4);
}

#[test]
fn qcow2_rejects_tables_aliasing_mapped_payload() {
    let mut f = tempfile().unwrap();
    convert(
        &mut Cursor::new(vec![9; 65536]),
        65536,
        &mut f,
        Format::Qcow2,
        |_, _| true,
    )
    .unwrap();
    let mut field = |at| {
        let mut raw = [0; 8];
        f.seek(SeekFrom::Start(at)).unwrap();
        f.read_exact(&mut raw).unwrap();
        u64::from_be_bytes(raw)
    };
    let l1 = field(40);
    let refs = field(48);
    let l2 = field(l1) & !(1 << 63);
    for invalid in [l1, refs, l2, 1 << 63, u64::MAX] {
        overwrite(&mut f, l2, &invalid.to_be_bytes());
        let mut image = Disk::from_file(f.try_clone().unwrap()).unwrap();
        assert!(image.read_exact(&mut [0; 512]).is_err());
    }
    overwrite(&mut f, 48, &l1.to_be_bytes());
    assert!(Disk::from_file(f).is_err());
}
