//! Self-contained, synthetic metadata. All offsets point to temporary files.
use std::io::{Read, Write};
use tempfile::tempfile;
use vdisk::{
    detect_md, ldm_simple_ranges, ldm_volumes, lvm_volumes, open_ldm, open_lvm, open_md, Disk,
    RaidLevel,
};

fn disk(bytes: &[u8]) -> Disk {
    let mut f = tempfile().unwrap();
    f.write_all(bytes).unwrap();
    Disk::raw(f).unwrap()
}
fn put(dst: &mut [u8], pos: usize, src: &[u8]) {
    dst[pos..pos + src.len()].copy_from_slice(src)
}
fn be32(dst: &mut [u8], pos: usize, n: u32) {
    put(dst, pos, &n.to_be_bytes())
}
fn be64(dst: &mut [u8], pos: usize, n: u64) {
    put(dst, pos, &n.to_be_bytes())
}
fn le32(dst: &mut [u8], pos: usize, n: u32) {
    put(dst, pos, &n.to_le_bytes())
}
fn le64(dst: &mut [u8], pos: usize, n: u64) {
    put(dst, pos, &n.to_le_bytes())
}
fn seal(dst: &mut [u8]) {
    let sum = dst.iter().map(|&c| u32::from(c)).sum();
    be32(dst, 8, sum)
}

const BASE: usize = 128;
const CONFIG: usize = 4096;
const DB: usize = CONFIG + 17;
fn ldm_image() -> Vec<u8> {
    let mut d = vec![0; 512 * (CONFIG + 2048)];
    d[450] = 0x42;
    put(&mut d, 510, b"\x55\xaa");
    let uuid = b"11111111-2222-3333-4444-555555555555";
    let group = b"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let mut h = [0u8; 512];
    put(&mut h, 0, b"PRIVHEAD");
    be32(&mut h, 12, 0x0002_000c);
    put(&mut h, 48, uuid);
    put(&mut h, 176, group);
    put(&mut h, 240, b"Lab");
    be64(&mut h, 283, BASE as u64);
    be64(&mut h, 291, 2048);
    be64(&mut h, 299, CONFIG as u64);
    be64(&mut h, 307, 2048);
    seal(&mut h);
    put(&mut d, 6 * 512, &h);
    put(&mut d, (CONFIG + 2047) * 512, &h);
    let toc = &mut d[(CONFIG + 2) * 512..(CONFIG + 3) * 512];
    put(toc, 0, b"TOCBLOCK");
    put(toc, 36, b"config");
    be64(toc, 46, 17);
    be64(toc, 54, 1481);
    seal(toc);
    let db = &mut d[DB * 512..];
    put(db, 0, b"VMDB");
    be32(db, 4, 8);
    be32(db, 8, 128);
    be32(db, 12, 512);
    put(db, 16, &[0, 1, 0, 4, 0, 10]);
    put(db, 22, b"Lab");
    put(db, 53, group);
    be64(db, 117, 42);
    be64(db, 125, 42);
    for i in 0..4 {
        be32(db, 133 + i * 4, 1)
    }
    let mut disk = vec![1, 1, 1, b'D', 36];
    disk.extend(uuid);
    let mut part = vec![1, 2, 1, b'P'];
    part.extend([0; 12]);
    part.extend(8u64.to_be_bytes());
    part.extend([0; 8]);
    part.extend([2, 4, 0, 1, 3, 1, 1]);
    let mut component = vec![1, 3, 1, b'C', 0, 2];
    component.extend([0; 4]);
    component.extend([1, 1]);
    component.extend([0; 16]);
    component.extend([1, 4, 0]);
    let mut volume = vec![1, 4, 1, b'V', 3, b'g', b'e', b'n', 0];
    volume.extend([0; 14]);
    volume.push(3);
    volume.extend([0; 6]);
    volume.extend([1, 1]);
    volume.extend([0; 16]);
    volume.extend([2, 4, 0]);
    volume.extend([0; 4]);
    volume.push(7);
    volume.extend([0; 16]);
    for (i, (tag, row)) in [
        (0x34, disk),
        (0x33, part),
        (0x32, component),
        (0x51, volume),
    ]
    .into_iter()
    .enumerate()
    {
        let slot = &mut db[512 + i * 128..512 + (i + 1) * 128];
        put(slot, 0, b"VBLK");
        be32(slot, 4, i as u32 + 4);
        be32(slot, 8, i as u32 + 10);
        slot[15] = 1;
        slot[19] = tag;
        be32(slot, 20, row.len() as u32);
        put(slot, 24, &row)
    }
    put(&mut d, (BASE + 8) * 512, b"sample bytes");
    d
}
#[test]
fn ldm_bounds_identity_and_backup() {
    let mut data = ldm_image();
    let area = ldm_simple_ranges(&mut disk(&data)).unwrap();
    assert_eq!(area.len(), 1);
    assert_eq!(area[0].offset, (BASE + 8) as u64 * 512);
    assert_eq!(area[0].len, 1024 * 512);
    let mut d = open_ldm(vec![disk(&data)], "Lab/V").unwrap();
    let mut buf = [0; 12];
    d.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"sample bytes");
    assert!(ldm_volumes(&mut [disk(&data), disk(&data)]).is_err());
    data[6 * 512 + 8] ^= 1;
    assert!(open_ldm(vec![disk(&data)], "Lab/V").is_ok());
    assert!(ldm_simple_ranges(&mut disk(&data)).is_err());
    data[(CONFIG + 2047) * 512 + 8] ^= 1;
    assert!(ldm_volumes(&mut [disk(&data)]).is_err());
}
#[test]
fn ldm_rejects_interrupted_and_truncated_records() {
    let mut data = ldm_image();
    let db = DB * 512;
    data[db + 17] = 0;
    assert!(ldm_volumes(&mut [disk(&data)]).is_err());
    data[db + 17] = 1;
    data[db + 512 + 24] = u8::MAX;
    assert!(ldm_volumes(&mut [disk(&data)]).is_err());
    data[db + 512 + 24] = 1;
    data[db + 512 + 15] = 2;
    assert!(ldm_volumes(&mut [disk(&data)]).is_err());
}
const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
fn crc(data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(!0xf597a6cfu32);
    h.update(data);
    !h.finalize()
}
fn pv(index: usize) -> Vec<u8> {
    let mut data = vec![0; 128 * 1024];
    let id = [A, B][index];
    let label = &mut data[512..1024];
    put(label, 0, b"LABELONE");
    le64(label, 8, 1);
    le32(label, 20, 32);
    put(label, 24, b"LVM2 001");
    put(label, 32, id.as_bytes());
    le64(label, 64, 128 * 1024);
    le64(label, 72, 65536);
    le64(label, 104, 4096);
    le64(label, 112, 32768);
    let check = crc(&label[20..]);
    le32(label, 16, check);
    let text = format!(
        r#"
        storage {{
            id="test"
            seqno=9
            extent_size=8
            physical_volumes {{
                pv0 {{ id="{A}" pe_start=128 pe_count=16 }}
                pv1 {{ id="{B}" pe_start=128 pe_count=16 }}
            }}
            logical_volumes {{
                Data {{
                    status=["READ","VISIBLE"]
                    segment_count=3
                    # Punctuation in quoted strings is not syntax.
                    description="x # y"
                    segment1 {{ start_extent=0 extent_count=4 type="striped"
                      stripe_count=2 stripe_size=2 stripes=["pv0",0,"pv1",0] }}
                    segment2 {{ start_extent=4 extent_count=1 type="zero" }}
                    segment3 {{ start_extent=5 extent_count=1 type="striped"
                      stripe_count=1 stripes=["pv1",2] }}
                }}
            }}
        }}
    "#
    );
    let record = text.as_bytes();
    let meta = &mut data[4096..4096 + 32768];
    put(meta, 4, b" LVM2 x[5A%r0N*>");
    le32(meta, 20, 1);
    le64(meta, 24, 4096);
    le64(meta, 32, 32768);
    le64(meta, 40, 32768 - 512);
    le64(meta, 48, record.len() as u64);
    le32(meta, 56, crc(record));
    let check = crc(&meta[4..512]);
    le32(meta, 0, check);
    put(meta, 32768 - 512, &record[..512]);
    put(meta, 512, &record[512..]);
    for i in 0..12 {
        data[65536 + i * 1024..65536 + (i + 1) * 1024].fill((2 * i + index + 1) as u8)
    }
    data
}
#[test]
fn lvm_circular_metadata_multi_pv_and_missing_member() {
    let first = pv(0);
    let second = pv(1);
    let mut one = [disk(&first)];
    let v = lvm_volumes(&mut one).unwrap();
    assert!(!v[0].available);
    assert!(open_lvm(vec![disk(&first)], "storage/Data").is_err());
    let mut d = open_lvm(vec![disk(&second), disk(&first)], "storage/Data").unwrap();
    let mut bytes = Vec::new();
    d.read_to_end(&mut bytes).unwrap();
    let mut expected = Vec::new();
    for i in 1..=16 {
        expected.extend(vec![i; 1024])
    }
    expected.extend([0; 4096]);
    for i in [18, 20, 22, 24] {
        expected.extend(vec![i; 1024])
    }
    assert!(bytes == expected);
    let mut broken = first;
    broken[4096 + 512] ^= 1;
    assert!(lvm_volumes(&mut [disk(&broken)]).is_err());
}
fn md(role: u32, events: u64) -> Disk {
    let mut bytes = vec![0; 65536];
    let h = &mut bytes[4096..8192];
    le32(h, 0, 0xa92b4efc);
    le32(h, 4, 1);
    put(h, 16, &[7; 16]);
    put(h, 32, b"data");
    le32(h, 72, 1);
    le64(h, 80, 64);
    le32(h, 92, 2);
    le64(h, 128, 32);
    le64(h, 136, 96);
    le64(h, 144, 8);
    le32(h, 160, role);
    le64(h, 200, events);
    le64(h, 208, u64::MAX);
    le32(h, 220, 2);
    put(h, 256, &[0, 0, 1, 0]);
    let sum = h[..260]
        .chunks_exact(4)
        .map(|n| u32::from_le_bytes(n.try_into().unwrap()) as u64)
        .sum::<u64>();
    le32(h, 216, (sum + (sum >> 32)) as u32);
    bytes[16384..].fill(0x33);
    disk(&bytes)
}
#[test]
fn md_assembly_honours_slots_epochs_and_visible_capacity() {
    let cfg = detect_md(&mut [md(1, 22), md(0, 22)]).unwrap();
    assert_eq!(cfg.order, vec![Some(1), Some(0)]);
    assert_eq!(cfg.level, RaidLevel::Raid1);
    assert!(detect_md(&mut [md(1, 22), md(0, 23)]).is_err());
    assert!(detect_md(&mut [md(1, 22), md(1, 22)]).is_err());
    let mut d = open_md(vec![md(1, 22)]).unwrap();
    assert_eq!(d.len(), 32768);
    let mut bytes = Vec::new();
    d.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, vec![0x33; 32768]);
}
