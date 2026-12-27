//! Tests for container inspection (including QCOW2 snapshot table and Parallels XML),
//! unordered differencing chain resolution, chain flattening, cross-level RAID auto-detection
//! (including degraded single-missing RAID 5), and LVM RAID1/RAID0 logical volumes.
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use tempfile::tempfile;
use vdisk::{
    auto_detect_raid, convert, create, flatten_chain, inspect_file, lvm_volumes, open_lvm,
    resolve_chain, Disk, Format, RaidLevel,
};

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

fn read_bytes(file: &mut File, start: usize, count: usize) -> Vec<u8> {
    let mut data = vec![0; count];
    file.seek(SeekFrom::Start(start as u64)).unwrap();
    file.read_exact(&mut data).unwrap();
    data
}

fn patch(file: &mut File, start: usize, data: &[u8]) {
    file.seek(SeekFrom::Start(start as u64)).unwrap();
    file.write_all(data).unwrap();
}

#[test]
fn inspect_all_containers_qcow2_snapshots_and_parallels_xml() {
    // 1. VHDX inspection
    let mut vhdx = make(Format::Vhdx, 0x22);
    let info = inspect_file(&mut vhdx).unwrap();
    assert_eq!(info.format, Format::Vhdx);
    assert_eq!(info.virtual_size, SIZE as u64);
    assert!(!info.is_differencing);
    assert!(info.self_id.is_some());

    // 2. QCOW2 internal snapshot table decoding
    let mut qcow = make(Format::Qcow2, 0x33);
    let snap_off = qcow.metadata().unwrap().len().next_multiple_of(65536);
    qcow.set_len(snap_off + 128).unwrap();
    let id_str = b"1";
    let name_str = b"pre-upgrade";
    let mut entry = vec![0u8; 40 + id_str.len() + name_str.len()];
    entry[0..8].copy_from_slice(&0x30000u64.to_be_bytes()); // l1_offset
    entry[8..12].copy_from_slice(&1u32.to_be_bytes());
    entry[12..14].copy_from_slice(&(id_str.len() as u16).to_be_bytes());
    entry[14..16].copy_from_slice(&(name_str.len() as u16).to_be_bytes());
    entry[16..20].copy_from_slice(&1_720_000_000u32.to_be_bytes());
    entry[32..36].copy_from_slice(&4096u32.to_be_bytes()); // vm_state_size
    entry[40..40 + id_str.len()].copy_from_slice(id_str);
    entry[40 + id_str.len()..].copy_from_slice(name_str);
    patch(&mut qcow, snap_off as usize, &entry);
    patch(&mut qcow, 60, &1u32.to_be_bytes()); // nb_snapshots
    patch(&mut qcow, 64, &snap_off.to_be_bytes()); // snapshots_offset
    let qinfo = inspect_file(&mut qcow).unwrap();
    assert_eq!(qinfo.format, Format::Qcow2);
    assert_eq!(qinfo.snapshots.len(), 1);
    assert_eq!(qinfo.snapshots[0].id, "1");
    assert_eq!(qinfo.snapshots[0].name, "pre-upgrade");
    assert_eq!(qinfo.snapshots[0].vm_state_size, 4096);

    // 3. Parallels DiskDescriptor.xml parsing
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Parallels_disk_image Version="1.0">
  <Disk_Parameters>
    <Disk_size>2097152</Disk_size>
    <LogicSectorSize>512</LogicSectorSize>
    <Blocksize>2048</Blocksize>
  </Disk_Parameters>
  <Snapshots>
    <Shot>
      <GUID>{11111111-1111-1111-1111-111111111111}</GUID>
      <ParentGUID>{00000000-0000-0000-0000-000000000000}</ParentGUID>
      <Name>Base</Name>
    </Shot>
    <Shot>
      <GUID>{22222222-2222-2222-2222-222222222222}</GUID>
      <ParentGUID>{11111111-1111-1111-1111-111111111111}</ParentGUID>
      <Name>Snap-1</Name>
    </Shot>
  </Snapshots>
</Parallels_disk_image>"#;
    let mut pxml = tempfile().unwrap();
    pxml.write_all(xml.as_bytes()).unwrap();
    let pinfo = inspect_file(&mut pxml).unwrap();
    assert_eq!(pinfo.format, Format::Parallels);
    assert_eq!(pinfo.virtual_size, 2_097_152 * 512);
    assert!(pinfo.is_differencing);
    assert_eq!(pinfo.snapshots.len(), 2);
    assert_eq!(pinfo.snapshots[1].name, "Snap-1");
}

#[test]
fn resolve_unordered_vdi_chain_and_flatten_to_vhdx() {
    // Construct a 3-layer VDI chain: base (0x41) -> mid (zeroes block 1) -> leaf (writes 0x7E in block 2).
    let mut base = make(Format::Vdi, 0x41);
    let mut mid = make(Format::Vdi, 0);
    patch(&mut mid, 76, &4u32.to_le_bytes());
    patch(&mut mid, 424, &read_bytes(&mut base, 392, 32));
    let mid_map = u32::from_le_bytes(read_bytes(&mut mid, 340, 4).try_into().unwrap()) as usize;
    patch(&mut mid, mid_map + 4, &0xffff_fffeu32.to_le_bytes()); // block 1 = explicit zero

    let mut leaf = make(Format::Vdi, 0x7E);
    patch(&mut leaf, 76, &4u32.to_le_bytes());
    patch(&mut leaf, 424, &read_bytes(&mut mid, 392, 32));
    let leaf_map = u32::from_le_bytes(read_bytes(&mut leaf, 340, 4).try_into().unwrap()) as usize;
    // Inherit blocks 0, 1, 3 from parent; keep only block 2 (0x7E) allocated in leaf.
    patch(&mut leaf, leaf_map, &u32::MAX.to_le_bytes());
    patch(&mut leaf, leaf_map + 4, &u32::MAX.to_le_bytes());
    patch(&mut leaf, leaf_map + 12, &u32::MAX.to_le_bytes());

    // Pass files deliberately OUT OF ORDER (leaf, base, mid) -> resolve_chain orders automatically!
    let candidates = vec![
        ("leaf.vdi".to_string(), leaf.try_clone().unwrap()),
        ("base.vdi".to_string(), base.try_clone().unwrap()),
        ("mid.vdi".to_string(), mid.try_clone().unwrap()),
    ];
    let (chain, mut disk) = resolve_chain(candidates).unwrap();
    assert_eq!(chain.depth, 2);
    assert_eq!(
        chain.ordered.iter().map(|n| n.label.as_str()).collect::<Vec<_>>(),
        vec!["base.vdi", "mid.vdi", "leaf.vdi"]
    );
    let mut actual = vec![0u8; SIZE];
    disk.read_exact(&mut actual).unwrap();
    let mut expected = vec![0x41; SIZE];
    expected[M..2 * M].fill(0);
    expected[2 * M..3 * M].fill(0x7E);
    assert_eq!(actual, expected);

    // Flatten the unordered 3-layer VDI chain into a standalone VHDX and verify byte-exact match!
    let mut flat = tempfile().unwrap();
    let report = flatten_chain(
        vec![
            ("mid.vdi".into(), mid),
            ("leaf.vdi".into(), leaf),
            ("base.vdi".into(), base),
        ],
        &mut flat,
        Format::Vhdx,
        "flattened.vhdx",
        |_, _| true,
    )
    .unwrap();
    assert_eq!(report.source_layers, 3);
    assert_eq!(report.output_format, Format::Vhdx);
    let mut flat_disk = Disk::from_file(flat).unwrap();
    let mut flat_bytes = vec![0u8; SIZE];
    flat_disk.read_exact(&mut flat_bytes).unwrap();
    assert_eq!(flat_bytes, expected);
}

fn ntfs_payload(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    let mut rnd = 0x1234_5678u32;
    for b in &mut v {
        rnd = rnd.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (rnd >> 24) as u8;
    }
    let mut boot = [0u8; 512];
    boot[0..11].copy_from_slice(b"\xeb\x52\x90NTFS    ");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[13] = 1;
    boot[40..48].copy_from_slice(&((n / 512 - 1) as u64).to_le_bytes());
    boot[48..56].copy_from_slice(&8u64.to_le_bytes());
    boot[56..64].copy_from_slice(&400u64.to_le_bytes());
    boot[64] = 246;
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);
    v[..512].copy_from_slice(&boot);
    v[n - 512..].copy_from_slice(&boot);
    for i in 0..200 {
        let mut row = [0u8; 1024];
        row[0..4].copy_from_slice(b"FILE");
        row[4..6].copy_from_slice(&48u16.to_le_bytes());
        row[6..8].copy_from_slice(&3u16.to_le_bytes());
        row[20..22].copy_from_slice(&56u16.to_le_bytes());
        row[28..32].copy_from_slice(&1024u32.to_le_bytes());
        row[44..48].copy_from_slice(&(i as u32).to_le_bytes());
        for j in [48, 510, 1022] {
            row[j..j + 2].copy_from_slice(&((i + 1) as u16).to_le_bytes());
        }
        v[4096 + i * 1024..4096 + (i + 1) * 1024].copy_from_slice(&row);
        if i < 4 {
            v[400 * 512 + i * 1024..400 * 512 + (i + 1) * 1024].copy_from_slice(&row);
        }
    }
    v
}

fn mem_disk(bytes: &[u8]) -> Disk {
    let mut f = tempfile().unwrap();
    f.write_all(bytes).unwrap();
    Disk::raw(f).unwrap()
}

#[test]
fn auto_detect_raid_full_and_degraded_raid5() {
    let stripe = 4096usize;
    let rows = 128usize;
    let logical_len = rows * 3 * stripe;
    let payload = ntfs_payload(logical_len);

    // Build a 4-disk RAID 5 Left-Symmetric array.
    let mut raw_members = vec![Vec::<u8>::new(); 4];
    for row in 0..rows {
        let p = 3 - (row % 4);
        let d0 = (p + 1) % 4;
        let d1 = (p + 2) % 4;
        let d2 = (p + 3) % 4;
        let chunk = &payload[row * 3 * stripe..(row + 1) * 3 * stripe];
        let a = &chunk[0..stripe];
        let b = &chunk[stripe..2 * stripe];
        let c = &chunk[2 * stripe..3 * stripe];
        let parity: Vec<u8> = (0..stripe).map(|i| a[i] ^ b[i] ^ c[i]).collect();
        raw_members[d0].extend_from_slice(a);
        raw_members[d1].extend_from_slice(b);
        raw_members[d2].extend_from_slice(c);
        raw_members[p].extend_from_slice(&parity);
    }

    // 1. Full 4-disk shuffled auto-detection (without specifying level!)
    let perm = [2usize, 0, 3, 1];
    let mut shuffled: Vec<Option<Disk>> = perm.iter().map(|&i| Some(mem_disk(&raw_members[i]))).collect();
    let hits = auto_detect_raid(&mut shuffled, 0, 1, |_, _| true).unwrap();
    assert!(!hits.is_empty());
    let top = &hits[0];
    assert_eq!(top.level, RaidLevel::Raid5LeftSymmetric);
    assert_eq!(top.stripe_bytes, stripe as u64);
    assert!(top.parity_matches > 0 && top.parity_matches == top.parity_samples);
    let expected_order: Vec<Option<usize>> = (0..4)
        .map(|orig| Some(perm.iter().position(|&x| x == orig).unwrap()))
        .collect();
    assert_eq!(top.order, expected_order);

    // 2. Degraded single-missing RAID 5 auto-detection (drop disk 1!)
    let mut degraded = vec![
        Some(mem_disk(&raw_members[2])),
        None,
        Some(mem_disk(&raw_members[0])),
        Some(mem_disk(&raw_members[3])),
    ];
    let deg_hits = auto_detect_raid(&mut degraded, 0, 1, |_, _| true).unwrap();
    assert!(!deg_hits.is_empty());
    let best = &deg_hits[0];
    assert_eq!(best.level, RaidLevel::Raid5LeftSymmetric);
    assert_eq!(best.stripe_bytes, stripe as u64);
    assert_eq!(best.missing_slot, Some(1));
    assert_eq!(best.order, vec![Some(2), None, Some(0), Some(3)]);
}

fn lvm_crc(data: &[u8]) -> u32 {
    let mut c = 0xf597a6cfu32;
    for &v in data {
        c ^= u32::from(v);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(c & 1));
        }
    }
    c
}

fn make_lvm_pv(pv_id: &str, text: &str, payload: &[u8]) -> Disk {
    let total = 2 * M + payload.len();
    let mut raw = vec![0u8; total];
    // Sector 1: LABELONE
    let lbl = &mut raw[512..1024];
    lbl[0..8].copy_from_slice(b"LABELONE");
    lbl[8..16].copy_from_slice(&1u64.to_le_bytes());
    lbl[20..24].copy_from_slice(&32u32.to_le_bytes());
    lbl[24..32].copy_from_slice(b"LVM2 001");
    lbl[32..64].copy_from_slice(pv_id.as_bytes());
    lbl[64..72].copy_from_slice(&(total as u64).to_le_bytes());
    // Data area at 1 MiB, end marker 0, MDA at 4096 (size 65536), end marker 0.
    lbl[72..80].copy_from_slice(&(M as u64).to_le_bytes());
    lbl[104..112].copy_from_slice(&4096u64.to_le_bytes());
    lbl[112..120].copy_from_slice(&65536u64.to_le_bytes());
    let c = lvm_crc(&lbl[20..]);
    lbl[16..20].copy_from_slice(&c.to_le_bytes());

    // MDA header at 4096
    let meta = text.as_bytes();
    raw[4096 + 512..4096 + 512 + meta.len()].copy_from_slice(meta);
    let mda = &mut raw[4096..4608];
    mda[4..20].copy_from_slice(b" LVM2 x[5A%r0N*>");
    mda[20..24].copy_from_slice(&1u32.to_le_bytes());
    mda[24..32].copy_from_slice(&4096u64.to_le_bytes());
    mda[32..40].copy_from_slice(&65536u64.to_le_bytes());
    mda[40..48].copy_from_slice(&512u64.to_le_bytes());
    mda[48..56].copy_from_slice(&(meta.len() as u64).to_le_bytes());
    mda[56..60].copy_from_slice(&lvm_crc(meta).to_le_bytes());
    let mc = lvm_crc(&mda[4..]);
    mda[0..4].copy_from_slice(&mc.to_le_bytes());

    raw[M..M + payload.len()].copy_from_slice(payload);
    mem_disk(&raw)
}

#[test]
fn lvm_raid1_and_raid0_subvolume_assembly() {
    let pv0_id = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let pv1_id = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
    let vg_text = r#"vg0 {
id = "vg-test-id"
seqno = 3
extent_size = 256
physical_volumes {
  pv0 { id = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" pe_start = 2048 pe_count = 8 }
  pv1 { id = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB" pe_start = 2048 pe_count = 8 }
}
logical_volumes {
  r1_rmeta_0 { status = ["READ"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv0", 0] } }
  r1_rimage_0 { status = ["READ"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv0", 1] } }
  r1_rmeta_1 { status = ["READ"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv1", 0] } }
  r1_rimage_1 { status = ["READ"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv1", 1] } }
  r1 { status = ["READ", "VISIBLE"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "raid1" device_count = 2 raids = ["r1_rmeta_0", "r1_rimage_0", "r1_rmeta_1", "r1_rimage_1"] } }
  r0_img_0 { status = ["READ"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv0", 2] } }
  r0_img_1 { status = ["READ"] segment_count = 1 segment1 { start_extent = 0 extent_count = 1 type = "striped" stripe_count = 1 stripes = ["pv1", 2] } }
  r0 { status = ["READ", "VISIBLE"] segment_count = 1 segment1 { start_extent = 0 extent_count = 2 type = "raid0" device_count = 2 stripe_size = 16 raids = ["r0_img_0", "r0_img_1"] } }
}
}"#;
    let ext = 128 * 1024usize;
    let mut pv0_data = vec![0u8; 4 * ext];
    let mut pv1_data = vec![0u8; 4 * ext];
    // RAID1 mirror payload at extent 1 on both PVs
    pv0_data[ext..2 * ext].fill(0x5C);
    pv1_data[ext..2 * ext].fill(0x5C);
    // RAID0 striped payload (8 KiB stripe) at extent 2 on pv0 (0x11) and pv1 (0x22)
    pv0_data[2 * ext..3 * ext].fill(0x11);
    pv1_data[2 * ext..3 * ext].fill(0x22);

    let mut pvs = vec![
        make_lvm_pv(pv0_id, vg_text, &pv0_data),
        make_lvm_pv(pv1_id, vg_text, &pv1_data),
    ];
    let list = lvm_volumes(&mut pvs).unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|v| v.available), "{list:?}");

    let mut r1 = open_lvm(
        vec![
            make_lvm_pv(pv0_id, vg_text, &pv0_data),
            make_lvm_pv(pv1_id, vg_text, &pv1_data),
        ],
        "vg0/r1",
    )
    .unwrap();
    let mut r1_buf = vec![0u8; ext];
    r1.read_exact(&mut r1_buf).unwrap();
    assert!(r1_buf.iter().all(|&b| b == 0x5C));

    let mut r0 = open_lvm(
        vec![
            make_lvm_pv(pv0_id, vg_text, &pv0_data),
            make_lvm_pv(pv1_id, vg_text, &pv1_data),
        ],
        "vg0/r0",
    )
    .unwrap();
    let mut r0_buf = vec![0u8; 2 * ext];
    r0.read_exact(&mut r0_buf).unwrap();
    assert!(r0_buf[..8192].iter().all(|&b| b == 0x11));
    assert!(r0_buf[8192..16384].iter().all(|&b| b == 0x22));
    assert!(r0_buf[16384..24576].iter().all(|&b| b == 0x11));
}
