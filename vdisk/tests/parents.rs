//! Explicitly provided parents. All files are generated here, no persistent files
//! are modified and no path embedded in a descriptor should be touched.
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use tempfile::tempfile;
use vdisk::{convert, create, Disk, Format};

const M: usize = 1 << 20;
const SIZE: usize = M * 4;

fn make(kind: Format, value: u8) -> File {
    let mut file = tempfile().unwrap();
    if value == 0 {
        create(&mut file, SIZE as u64, kind, |_, _| true).unwrap();
    } else {
        let mut source = Cursor::new(vec![value; SIZE]);
        convert(&mut source, SIZE as u64, &mut file, kind, |_, _| true).unwrap();
    }
    file
}

fn read(file: &mut File, start: usize, count: usize) -> Vec<u8> {
    let mut data = vec![0; count];
    file.seek(SeekFrom::Start(start as u64)).unwrap();
    file.read_exact(&mut data).unwrap();
    data
}

fn patch(file: &mut File, start: usize, data: &[u8]) {
    file.seek(SeekFrom::Start(start as u64)).unwrap();
    file.write_all(data).unwrap();
}

fn expect(child: File, parent: File, other: Option<Format>, content: &[u8]) {
    assert!(Disk::from_file(child.try_clone().unwrap()).is_err());
    if let Some(kind) = other {
        let wrong = Disk::from_file(make(kind, 0)).unwrap();
        assert!(Disk::with_parent(child.try_clone().unwrap(), wrong).is_err());
    }
    let base = Disk::from_file(parent).unwrap();
    let mut disk = Disk::with_parent(child, base).unwrap();
    assert_eq!(disk.len(), content.len() as u64);
    let mut whole = vec![0; content.len()];
    disk.read_exact(&mut whole).unwrap();
    if let Some(index) = whole.iter().zip(content).position(|(a, b)| a != b) {
        panic!(
            "first differing byte at {index}: got {}, expected {}",
            whole[index], content[index]
        );
    }
    for pos in [509, 1021, 2043, 65521, M - 17, 2 * M - 11] {
        disk.seek(SeekFrom::Start(pos as u64)).unwrap();
        disk.read_exact(&mut whole[..2057]).unwrap();
        assert_eq!(&whole[..2057], &content[pos..pos + 2057]);
    }
}

#[test]
fn vdi_free_and_zero_are_distinct() {
    let mut parent = make(Format::Vdi, 0x41);
    let mut child = make(Format::Vdi, 0);
    patch(&mut child, 76, &4u32.to_le_bytes());
    patch(&mut child, 424, &read(&mut parent, 392, 32));
    let mut wrong_revision = make(Format::Vdi, 0x41);
    patch(&mut wrong_revision, 392, &read(&mut parent, 392, 16));
    assert!(Disk::with_parent(
        child.try_clone().unwrap(),
        Disk::from_file(wrong_revision).unwrap()
    )
    .is_err());
    let map = u32::from_le_bytes(read(&mut child, 340, 4).try_into().unwrap()) as usize;
    patch(&mut child, map + 4, &0xffff_fffeu32.to_le_bytes());
    let mut wanted = vec![0x41; SIZE];
    wanted[M..2 * M].fill(0);
    expect(child, parent, Some(Format::Vdi), &wanted);
}

fn check_vhd(bytes: &mut [u8], field: usize) {
    bytes[field..field + 4].fill(0);
    let sum: u32 = bytes.iter().map(|b| *b as u32).sum();
    bytes[field..field + 4].copy_from_slice(&(!sum).to_be_bytes());
}

#[test]
fn vhd_clear_msb_bit_selects_parent_even_when_payload_exists() {
    let mut parent = make(Format::VhdFixed, 0x57);
    let mut child = make(Format::VhdDynamic, 0x13);
    let end = child.metadata().unwrap().len() as usize - 512;
    let mut footer = read(&mut child, end, 512);
    footer[60..64].copy_from_slice(&4u32.to_be_bytes());
    check_vhd(&mut footer, 64);
    patch(&mut child, 0, &footer);
    patch(&mut child, end, &footer);
    let mut header = read(&mut child, 512, 1024);
    header[40..56].copy_from_slice(&read(&mut parent, SIZE + 68, 16));
    check_vhd(&mut header, 36);
    patch(&mut child, 512, &header);
    let bat = u64::from_be_bytes(header[16..24].try_into().unwrap()) as usize;
    let start = u32::from_be_bytes(read(&mut child, bat, 4).try_into().unwrap()) as usize * 512;
    patch(&mut child, start, &[0b0111_1011]);
    patch(&mut child, bat + 4, &u32::MAX.to_be_bytes());
    let mut wanted = vec![0x13; SIZE];
    wanted[..512].fill(0x57);
    wanted[5 * 512..6 * 512].fill(0x57);
    wanted[2 * M..].fill(0x57);
    expect(child, parent, Some(Format::VhdDynamic), &wanted);
}

fn locator(id: uuid::Uuid) -> Vec<u8> {
    let keys = [
        ("parent_linkage", id.braced().to_string()),
        ("relative_path", r".\unused.vhdx".to_owned()),
        ("parent_linkage2", uuid::Uuid::nil().braced().to_string()),
    ];
    let mut data = vec![0u8; 56];
    data[..16].copy_from_slice(
        &uuid::Uuid::from_u128(0xb04aefb7_d19e_4a81_b789_25b8e9445913).to_bytes_le(),
    );
    data[18..20].copy_from_slice(&3u16.to_le_bytes());
    for (num, (key, val)) in keys.iter().enumerate() {
        let entry = 20 + 12 * num;
        for (i, text) in [*key, val.as_str()].iter().enumerate() {
            let at = data.len() as u32;
            let bytes: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let idx = entry + i * 4;
            data[idx..idx + 4].copy_from_slice(&at.to_le_bytes());
            let idx = entry + 8 + i * 2;
            data[idx..idx + 2].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
            data.extend_from_slice(&bytes);
        }
    }
    data
}

#[test]
fn vhdx_partial_and_fully_inherited_areas() {
    let mut parent = make(Format::Vhdx, 0x96);
    let mut child = make(Format::Vhdx, 0);
    let value =
        uuid::Uuid::from_bytes_le(read(&mut parent, 2 * 65536 + 32, 16).try_into().unwrap());
    let links = locator(value);
    let meta = M * 3;
    let bat = M * 2;
    child.set_len((M * 7) as u64).unwrap();
    patch(&mut child, meta + 10, &6u16.to_le_bytes());
    patch(&mut child, meta + 65536 + 4, &2u32.to_le_bytes());
    let idx = meta + 32 + 5 * 32;
    patch(
        &mut child,
        idx,
        &uuid::Uuid::from_u128(0xa8d35f2d_b30b_454d_abf7_d3d84834ab0c).to_bytes_le(),
    );
    patch(&mut child, idx + 16, &(65536u32 + 128).to_le_bytes());
    patch(&mut child, idx + 20, &(links.len() as u32).to_le_bytes());
    patch(&mut child, idx + 24, &4u32.to_le_bytes());
    patch(&mut child, meta + 65536 + 128, &links);
    patch(&mut child, bat, &((M as u64 * 4) | 7).to_le_bytes());
    patch(
        &mut child,
        bat + 2048 * 8,
        &((M as u64 * 6) | 6).to_le_bytes(),
    );
    patch(&mut child, 4 * M, &[0x73; 4096]);
    patch(&mut child, 6 * M, &[0b0010_1101]);
    patch(
        &mut child,
        bat + 2048 * 8,
        &((M as u64 * 4) | 6).to_le_bytes(),
    );
    let mut broken = Disk::with_parent(
        child.try_clone().unwrap(),
        Disk::from_file(parent.try_clone().unwrap()).unwrap(),
    )
    .unwrap();
    assert!(broken.read_exact(&mut [0; 512]).is_err());
    drop(broken);
    patch(
        &mut child,
        bat + 2048 * 8,
        &((M as u64 * 6) | 6).to_le_bytes(),
    );
    let mut wanted = vec![0x96; SIZE];
    for i in [0, 2, 3, 5] {
        wanted[i * 512..(i + 1) * 512].fill(0x73)
    }
    expect(child, parent, Some(Format::Vhdx), &wanted);
}

#[test]
fn qcow_backing_no_embedded_path_lookup() {
    let parent = make(Format::Raw, 0x31);
    let mut child = make(Format::Qcow2, 0);
    let name = b"missing-parent.raw";
    patch(&mut child, 8, &512u64.to_be_bytes());
    patch(&mut child, 16, &(name.len() as u32).to_be_bytes());
    patch(&mut child, 512, name);
    patch(&mut child, 104, &0xe2792acau32.to_be_bytes());
    patch(&mut child, 108, &3u32.to_be_bytes());
    patch(&mut child, 112, b"raw");
    expect(child, parent, Some(Format::Vdi), &vec![0x31; SIZE]);
}

#[test]
fn nested_parent_depth_and_parent_filename_bounds() {
    let mut child = make(Format::Qcow2, 0);
    patch(&mut child, 8, &512u64.to_be_bytes());
    patch(&mut child, 16, &4u32.to_be_bytes());
    patch(&mut child, 512, b"base");
    let mut head = Disk::from_file(make(Format::Raw, 0x59)).unwrap();
    for _ in 0..32 {
        head = Disk::with_parent(child.try_clone().unwrap(), head).unwrap();
    }
    let mut readback = [0; 512];
    head.read_exact(&mut readback).unwrap();
    assert_eq!(readback, [0x59; 512]);
    assert!(Disk::with_parent(child.try_clone().unwrap(), head).is_err());
    patch(&mut child, 8, &u64::MAX.to_be_bytes());
    assert!(Disk::with_parent(child, Disk::from_file(make(Format::Raw, 0x59)).unwrap()).is_err());
}

fn text(s: &str) -> File {
    let mut file = tempfile().unwrap();
    file.write_all(s.as_bytes()).unwrap();
    file
}

#[test]
fn part_descriptors_use_only_explicit_files_and_honor_offsets_and_holes() {
    const INFO: &str = r#"# Disk DescriptorFile
version=1
CID=00cc2200
parentCID=ffffffff
createType="twoGbMaxExtentFlat"
RW 2 FLAT "../fictional/missing.ext" 1
RW 1 ZERO
RDONLY 4 FLAT "separate folder/file with space.dat" 0
"#;
    let plan = vdisk::vmdk_parts(text(INFO)).unwrap();
    assert_eq!(plan.len(), 3);
    assert_eq!(plan[0].hint, "missing.ext");
    assert_eq!(plan[0].offset, 512);
    assert!(!plan[1].needs_file());
    assert_eq!(plan[2].hint, "file with space.dat");
    let mut first = tempfile().unwrap();
    first.write_all(&[0x91; 512]).unwrap();
    first.write_all(&[0x32; 1024]).unwrap();
    let mut second = tempfile().unwrap();
    second.write_all(&[0x75; 2048]).unwrap();
    assert!(Disk::from_vmdk_parts(text(INFO), vec![first.try_clone().unwrap()]).is_err());
    let mut disk = Disk::from_vmdk_parts(text(INFO), vec![first, second]).unwrap();
    let mut result = vec![];
    disk.read_to_end(&mut result).unwrap();
    assert_eq!(result.len(), 7 * 512);
    assert_eq!(&result[..1024], &[0x32; 1024]);
    assert_eq!(&result[1024..1536], &[0; 512]);
    assert_eq!(&result[1536..], &[0x75; 2048]);
    assert!(vdisk::vmdk_parts(text("RW 18446744073709551615 ZERO")).is_err());
    assert!(vdisk::vmdk_parts(text("RW 16 FLAT bad")).is_err());
    assert!(vdisk::vmdk_parts(text("RW 16 FLAT \"x\" 18446744073709551615")).is_err());
    assert!(vdisk::vmdk_parts(text("parentCID=151ef9ad\nRW 16 ZERO")).is_err());
    assert!(vdisk::vmdk_parts(text("RW 1 ZERO\0\nRW 1 ZERO")).is_err());
    assert!(vdisk::vmdk_parts(text("RW 18014398509481983 ZERO\nRW 1 ZERO")).is_err());
    assert!(
        Disk::from_vmdk_parts(text(INFO), vec![tempfile().unwrap(), tempfile().unwrap()]).is_err()
    );
}

#[test]
fn vmdk_inherits_unallocated_grains_only_from_matching_cid() {
    let mut parent = make(Format::Vmdk, 0x9b);
    let mut child = make(Format::Vmdk, 0);
    let data = read(&mut parent, 512, 1024);
    let cid = data.windows(4).position(|s| s == b"CID=").unwrap() + 4;
    let descriptor = read(&mut child, 512, 1024);
    let offset = descriptor
        .windows(10)
        .position(|s| s == b"parentCID=")
        .unwrap()
        + 10;
    patch(&mut child, 512 + offset, &data[cid..cid + 8]);
    let mut wrong = make(Format::Vmdk, 0);
    let bad = if &data[cid..cid + 8] == b"00000000" {
        b"10101010"
    } else {
        b"00000000"
    };
    patch(&mut wrong, 512 + cid, bad);
    assert!(
        Disk::with_parent(child.try_clone().unwrap(), Disk::from_file(wrong).unwrap()).is_err()
    );
    expect(child, parent, None, &vec![0x9b; SIZE]);
}
