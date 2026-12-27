//! End-to-end verification of the expanded 108-format signature carving library,
//! structural integrity pre-verification, multi-source deduplication & fusion,
//! read-only metadata smart naming, tamper-evident `.scan` checkpoints, and
//! ext4 damaged-primary-superblock `smart_load` recovery (all SHA-256 verified).

use anyhow::Result;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Cursor, Write},
};
use strata::{
    carve::{
        self, FormatCategory, Integrity, MergeOptions, Plan, Session, format_category, format_count,
        merge_sources, suggest_name, verify_hit,
    },
    flow::Meter,
    media::Media,
    scan::Span,
    smart_load,
};

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn w16le(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_le_bytes());
}
fn w32le(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_le_bytes());
}
fn w64le(b: &mut [u8], i: usize, v: u64) {
    b[i..i + 8].copy_from_slice(&v.to_le_bytes());
}
fn w16be(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_be_bytes());
}
fn w32be(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_be_bytes());
}

// ---------- Synthetic format builders (spec-compliant real headers & structures) ----------

fn build_tiff_variant(
    magic: &[u8; 4],
    cr2: bool,
    make: Option<&str>,
    dng: bool,
    raw_cfa: bool,
) -> Vec<u8> {
    let le = magic[0] == b'I';
    let put16 = |b: &mut [u8], i: usize, v: u16| {
        if le { w16le(b, i, v) } else { w16be(b, i, v) }
    };
    let put32 = |b: &mut [u8], i: usize, v: u32| {
        if le { w32le(b, i, v) } else { w32be(b, i, v) }
    };
    let mut out = vec![0u8; 512];
    out[..4].copy_from_slice(magic);
    let ifd_off: u32 = if cr2 { 16 } else { 8 };
    put32(&mut out, 4, ifd_off);
    if cr2 {
        out[8..12].copy_from_slice(b"CR\x02\0");
        put32(&mut out, 12, 0);
    }
    let mut entries: Vec<(u16, u16, u32, u32, bool)> = vec![
        (256, 4, 1, 64, false),  // ImageWidth
        (257, 4, 1, 48, false),  // ImageLength
        (273, 4, 1, 320, false), // StripOffsets
        (279, 4, 1, 128, false), // StripByteCounts
    ];
    let mut extra_pos = 240usize;
    if let Some(m) = make {
        let mut s = m.as_bytes().to_vec();
        s.push(0);
        out[extra_pos..extra_pos + s.len()].copy_from_slice(&s);
        entries.push((271, 2, s.len() as u32, extra_pos as u32, false));
        extra_pos += s.len().next_multiple_of(4);
    }
    if dng {
        entries.push((50706, 1, 4, u32::from_le_bytes([1, 4, 0, 0]), false));
    }
    if raw_cfa {
        entries.push((262, 3, 1, 32803, true)); // CFA photometric (SHORT)
    }
    let _ = extra_pos;
    let p = ifd_off as usize;
    put16(&mut out, p, entries.len() as u16);
    for (idx, &(tag, typ, cnt, val, is_short)) in entries.iter().enumerate() {
        let e = p + 2 + idx * 12;
        put16(&mut out, e, tag);
        put16(&mut out, e + 2, typ);
        put32(&mut out, e + 4, cnt);
        if is_short {
            put16(&mut out, e + 8, val as u16);
        } else {
            put32(&mut out, e + 8, val);
        }
    }
    // Strip data sits at 320..448 -> exact end = 448.
    out[320..448].fill(0x5c);
    out.truncate(448);
    out
}

fn build_cr3() -> Vec<u8> {
    let mut out = Vec::new();
    let ftyp = b"crx \0\0\0\0crx isom";
    out.extend_from_slice(&((ftyp.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(b"ftyp");
    out.extend_from_slice(ftyp);
    let moov = b"canon-moov-metadata";
    out.extend_from_slice(&((moov.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(b"moov");
    out.extend_from_slice(moov);
    let mdat = vec![0x7a; 96];
    out.extend_from_slice(&((mdat.len() + 8) as u32).to_be_bytes());
    out.extend_from_slice(b"mdat");
    out.extend_from_slice(&mdat);
    out
}

fn build_raf() -> Vec<u8> {
    let mut out = vec![0u8; 320];
    out[..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
    out[16..20].copy_from_slice(b"0201");
    w32be(&mut out, 84, 128); // jpeg offset
    w32be(&mut out, 88, 64); // jpeg len
    w32be(&mut out, 100, 192); // cfa offset
    w32be(&mut out, 104, 128); // cfa len -> end = 320
    out[128..320].fill(0x33);
    out
}

fn build_mdb(accdb: bool) -> Vec<u8> {
    let page = 4096usize;
    let mut out = vec![0u8; page * 3];
    if accdb {
        out[..20].copy_from_slice(b"\x00\x01\x00\x00Standard ACE DB\x00");
        w32le(&mut out, 20, 2);
    } else {
        out[..20].copy_from_slice(b"\x00\x01\x00\x00Standard Jet DB\x00");
        w32le(&mut out, 20, 1);
    }
    // Page 1: table definition page [0x02, 0x01]; Page 2: data page [0x01, 0x01]
    out[page..page + 2].copy_from_slice(&[0x02, 0x01]);
    out[2 * page..2 * page + 2].copy_from_slice(&[0x01, 0x01]);
    out[2 * page + 16..2 * page + 32].copy_from_slice(b"ACCESS_TABLE_ROW");
    out
}

fn build_dbf() -> Vec<u8> {
    // 2 fields: NAME (C, 10) + SCORE (N, 5) -> rec_len = 1 + 10 + 5 = 16
    // header_len = 32 + 2*32 + 1 = 97
    let mut out = vec![0u8; 97 + 3 * 16 + 1];
    out[0] = 0x03; // dBASE III
    out[1] = 26;
    out[2] = 12;
    out[3] = 26;
    w32le(&mut out, 4, 3);
    w16le(&mut out, 8, 97);
    w16le(&mut out, 10, 16);
    out[32..36].copy_from_slice(b"NAME");
    out[32 + 11] = b'C';
    out[32 + 16] = 10;
    out[64..69].copy_from_slice(b"SCORE");
    out[64 + 11] = b'N';
    out[64 + 16] = 5;
    out[96] = 0x0d;
    out[97..97 + 16].copy_from_slice(b" Alice     00100");
    out[97 + 16..97 + 32].copy_from_slice(b" Bob       00095");
    out[97 + 32..97 + 48].copy_from_slice(b" Carol     00099");
    out[97 + 48] = 0x1a;
    out
}

fn pst_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        let mut v = (crc ^ b as u32) & 0xff;
        for _ in 0..8 {
            v = if v & 1 != 0 {
                (v >> 1) ^ 0xedb8_8320
            } else {
                v >> 1
            };
        }
        crc = (crc >> 8) ^ v;
    }
    crc
}

fn build_pst(ost: bool) -> Vec<u8> {
    let len = 1024usize;
    let mut out = vec![0u8; len];
    out[..4].copy_from_slice(b"!BDN");
    out[8..10].copy_from_slice(b"SM");
    w16le(&mut out, 10, if ost { 36 } else { 23 });
    w16le(&mut out, 12, 19);
    w64le(&mut out, 184, len as u64);
    out[512] = 0x80; // bSentinel
    out[513] = 1; // NDB_CRYPT_PERMUTE
    let crc = pst_crc32(&out[8..479]);
    w32le(&mut out, 4, crc);
    out
}

fn build_parquet() -> Vec<u8> {
    let mut out = b"PAR1".to_vec();
    out.extend_from_slice(b"column-chunk-data-payload-123456");
    // Minimal Thrift Compact footer beginning with field 1 i32 (0x15)
    let footer = [0x15u8, 0x02, 0x19, 0x00, 0x00, 0x00];
    out.extend_from_slice(&footer);
    out.extend_from_slice(&(footer.len() as u32).to_le_bytes());
    out.extend_from_slice(b"PAR1");
    out
}

fn encode_varint64(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn build_ldb(rocks: bool) -> Vec<u8> {
    let mut out = Vec::new();
    // Data block: 32 bytes + 5 byte trailer (type=0 + crc)
    out.extend_from_slice(&[0x41; 32]);
    out.extend_from_slice(&[0, 1, 2, 3, 4]);
    // Metaindex block at offset 37, size 10 + 5 byte trailer
    let meta_off = out.len() as u64;
    out.extend_from_slice(&[0x42; 10]);
    out.extend_from_slice(&[0, 5, 6, 7, 8]);
    // Index block at offset 52, size 16 + 5 byte trailer
    let idx_off = out.len() as u64;
    out.extend_from_slice(&[0x43; 16]);
    out.extend_from_slice(&[0, 9, 10, 11, 12]);
    // Footer: 48 bytes (LevelDB) or 53 bytes (RocksDB)
    let fsize = if rocks { 53 } else { 48 };
    let mut foot = Vec::new();
    if rocks {
        foot.push(1); // crc32c checksum type
    }
    encode_varint64(meta_off, &mut foot);
    encode_varint64(10, &mut foot);
    encode_varint64(idx_off, &mut foot);
    encode_varint64(16, &mut foot);
    foot.resize(fsize - 8, 0);
    if rocks {
        foot.extend_from_slice(&[0xf7, 0xcf, 0xf4, 0x85, 0xb7, 0x41, 0xe2, 0x88]);
    } else {
        foot.extend_from_slice(&[0x57, 0xfb, 0x80, 0x8b, 0x24, 0x75, 0x47, 0xdb]);
    }
    out.extend_from_slice(&foot);
    out
}

fn build_dwg_r2000() -> Vec<u8> {
    let mut out = vec![0u8; 512];
    out[..6].copy_from_slice(b"AC1015");
    w32le(&mut out, 21, 3); // 3 section records
    // Section 0..2
    out[25] = 0;
    w32le(&mut out, 26, 128);
    w32le(&mut out, 30, 64);
    out[34] = 1;
    w32le(&mut out, 35, 192);
    w32le(&mut out, 39, 128);
    out[43] = 2;
    w32le(&mut out, 44, 320);
    w32le(&mut out, 48, 192); // end = 512
    const SENTINEL: [u8; 16] = [
        0x95, 0xa0, 0x4e, 0x28, 0x99, 0x82, 0x1a, 0xe5, 0x5e, 0x41, 0xe0, 0x5f, 0x9d, 0x3a, 0x4d,
        0x00,
    ];
    out[25 + 3 * 9 + 2..25 + 3 * 9 + 18].copy_from_slice(&SENTINEL);
    out
}

fn build_psb() -> Vec<u8> {
    let mut out = vec![0u8; 26];
    out[..6].copy_from_slice(b"8BPS\x00\x02");
    w16be(&mut out, 12, 3); // 3 channels
    w32be(&mut out, 14, 4); // 4 rows
    w32be(&mut out, 18, 4); // 4 cols
    w16be(&mut out, 22, 8); // 8 bits
    out.extend_from_slice(&0u32.to_be_bytes()); // color mode len
    out.extend_from_slice(&0u32.to_be_bytes()); // image resources len
    out.extend_from_slice(&0u64.to_be_bytes()); // 8-byte layer/mask len (PSB)
    out.extend_from_slice(&0u16.to_be_bytes()); // compression = raw
    out.extend_from_slice(&vec![0x77; 4 * 3 * 4]); // 48 bytes pixel data
    out
}

fn build_stl_binary() -> Vec<u8> {
    let mut out = vec![0u8; 84 + 2 * 50];
    out[..18].copy_from_slice(b"Strata CAD Mesh 3D");
    w32le(&mut out, 80, 2);
    for t in 0..2 {
        let base = 84 + t * 50;
        let vals: [f32; 12] = [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        for (i, f) in vals.iter().enumerate() {
            out[base + i * 4..base + i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
    }
    out
}

fn build_blend() -> Vec<u8> {
    let mut out = b"BLENDER-v402".to_vec(); // 64-bit LE v4.02
    // DNA1 block (24B BHead + 16B payload)
    let mut b1 = vec![0u8; 24];
    b1[..4].copy_from_slice(b"DNA1");
    w32le(&mut b1, 4, 16);
    out.extend_from_slice(&b1);
    out.extend_from_slice(&[0x55; 16]);
    // ENDB block (24B BHead, size 0)
    let mut b2 = vec![0u8; 24];
    b2[..4].copy_from_slice(b"ENDB");
    out.extend_from_slice(&b2);
    out
}

fn build_3mf() -> Vec<u8> {
    let mut z = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    z.start_file("[Content_Types].xml", opts).unwrap();
    z.write_all(b"<Types/>").unwrap();
    z.start_file("3D/3dmodel.model", opts).unwrap();
    z.write_all(b"<model unit=\"millimeter\"/>").unwrap();
    z.finish().unwrap().into_inner()
}

fn build_xz() -> Vec<u8> {
    let mut out = Vec::new();
    // Stream Header: magic(6) + flags(2) + CRC32(4)
    out.extend_from_slice(b"\xfd7zXZ\x00");
    let flags = [0x00u8, 0x01]; // CRC32 check
    out.extend_from_slice(&flags);
    out.extend_from_slice(&crc32fast::hash(&flags).to_le_bytes());
    // Index (0 records): 0x00 (indicator) + 0x00 (num=0) + 0x00 0x00 (pad to 4) + CRC32(4) = 8B
    let idx_body = [0x00u8, 0x00, 0x00, 0x00];
    let mut idx = idx_body.to_vec();
    idx.extend_from_slice(&crc32fast::hash(&idx_body).to_le_bytes());
    out.extend_from_slice(&idx);
    // Stream Footer: CRC32(4) + backward_size(4) + flags(2) + "YZ"
    let back_val = ((idx.len() / 4) - 1) as u32;
    let mut foot_check = back_val.to_le_bytes().to_vec();
    foot_check.extend_from_slice(&flags);
    out.extend_from_slice(&crc32fast::hash(&foot_check).to_le_bytes());
    out.extend_from_slice(&foot_check);
    out.extend_from_slice(b"YZ");
    out
}

fn build_bz2() -> Vec<u8> {
    // Minimal bzip2 stream: BZh9 + π block header + bit-aligned √π EOS (shifted by 3 bits) + CRC
    let mut out = b"BZh9\x31\x41\x59\x26\x53\x59".to_vec();
    out.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    // Emit 48-bit EOS 0x177245385090 + 32-bit CRC 0xAABBCCDD shifted by 3 bits!
    let mut bits: Vec<u8> = vec![0, 1, 0]; // 3-bit prefix
    let eos = 0x1772_4538_5090u64;
    for i in (0..48).rev() {
        bits.push(((eos >> i) & 1) as u8);
    }
    let crc = 0xaabb_ccdd_u32;
    for i in (0..32).rev() {
        bits.push(((crc >> i) & 1) as u8);
    }
    while !bits.len().is_multiple_of(8) {
        bits.push(0);
    }
    for byte_bits in bits.chunks_exact(8) {
        let b = byte_bits.iter().fold(0u8, |acc, &bit| (acc << 1) | bit);
        out.push(b);
    }
    out
}

fn build_zst() -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0xfd2f_b528u32.to_le_bytes());
    // Frame_Header_Descriptor: Single_Segment=1 (0x20), FCS_Flag=0 (1B), Checksum=1 (0x04)
    out.push(0x24);
    out.push(11); // FCS = 11 bytes
    // Raw block (type=0), Last_Block=1, size=11 -> (11 << 3) | 1 = 89
    let bh = (11u32 << 3) | 1;
    out.push((bh & 0xff) as u8);
    out.push(((bh >> 8) & 0xff) as u8);
    out.push(((bh >> 16) & 0xff) as u8);
    out.extend_from_slice(b"hello zstd!");
    out.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]); // content checksum
    out
}

fn xxhash32_short(data: &[u8]) -> u32 {
    const P1: u32 = 2_654_435_761;
    const P2: u32 = 2_246_822_519;
    const P3: u32 = 3_266_489_917;
    const P4: u32 = 668_265_263;
    const P5: u32 = 374_761_393;
    let mut h = P5.wrapping_add(data.len() as u32);
    let mut i = 0;
    while i + 4 <= data.len() {
        let k = u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
        h = h.wrapping_add(k.wrapping_mul(P3)).rotate_left(17).wrapping_mul(P4);
        i += 4;
    }
    while i < data.len() {
        h = h
            .wrapping_add((data[i] as u32).wrapping_mul(P5))
            .rotate_left(11)
            .wrapping_mul(P1);
        i += 1;
    }
    h ^= h >> 15;
    h = h.wrapping_mul(P2);
    h ^= h >> 13;
    h = h.wrapping_mul(P3);
    h ^ (h >> 16)
}

fn build_lz4() -> Vec<u8> {
    let mut out = b"\x04\x22\x4d\x18".to_vec();
    let desc = [0x60u8, 0x40u8]; // Version=01, B.Indep=1, BlockMax=64KB
    out.extend_from_slice(&desc);
    out.push(((xxhash32_short(&desc) >> 8) & 0xff) as u8);
    // Uncompressed block of 10 bytes (high bit 0x80000000 set)
    out.extend_from_slice(&(0x8000_0000u32 | 10).to_le_bytes());
    out.extend_from_slice(b"hello lz4!");
    out.extend_from_slice(&0u32.to_le_bytes()); // EndMark
    out
}

fn build_cab() -> Vec<u8> {
    let mut out = vec![0u8; 128];
    out[..8].copy_from_slice(b"MSCF\0\0\0\0");
    w32le(&mut out, 8, 128);
    w32le(&mut out, 16, 44);
    out[24] = 3;
    out[25] = 1;
    w16le(&mut out, 26, 1);
    w16le(&mut out, 28, 1);
    out
}

fn build_iso() -> Vec<u8> {
    let blocks = 18u32;
    let mut out = vec![0u8; blocks as usize * 2048];
    let pvd = &mut out[32768..32768 + 2048];
    pvd[..8].copy_from_slice(b"\x01CD001\x01\0");
    pvd[40..49].copy_from_slice(b"STRATAISO");
    w32le(pvd, 80, blocks);
    w32be(pvd, 84, blocks);
    w16le(pvd, 128, 2048);
    w16be(pvd, 130, 2048);
    out
}

fn build_wim() -> Vec<u8> {
    let mut out = vec![0u8; 512];
    out[..8].copy_from_slice(b"MSWIM\0\0\0");
    w32le(&mut out, 8, 208);
    w32le(&mut out, 12, 0x0001_0d00);
    w32le(&mut out, 44, 1);
    // XML resource descriptor at offset 72: size=128, offset=384 -> total=512
    w64le(&mut out, 72, 128);
    w64le(&mut out, 80, 384);
    out
}

fn build_rpm() -> Vec<u8> {
    let mut out = vec![0u8; 96];
    out[..4].copy_from_slice(b"\xed\xab\xee\xdb");
    out[4] = 3;
    // Signature header (1 entry, 8B data -> 16+16+8=40B, already 8B aligned)
    for _ in 0..2 {
        out.extend_from_slice(b"\x8e\xad\xe8\x01\0\0\0\0");
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&8u32.to_be_bytes());
        out.extend_from_slice(&[0u8; 16 + 8]);
    }
    // Embed a valid XZ payload
    out.extend_from_slice(&build_xz());
    out
}

fn build_ar(deb: bool) -> Vec<u8> {
    let mut out = b"!<arch>\n".to_vec();
    let name = if deb { "debian-binary   " } else { "libstrata.o/    " };
    let body = if deb { b"2.0\n".as_slice() } else { b"OBJDATA!".as_slice() };
    let mut hdr = [b' '; 60];
    hdr[..16].copy_from_slice(name.as_bytes());
    let sz_s = format!("{:<10}", body.len());
    hdr[48..58].copy_from_slice(sz_s.as_bytes());
    hdr[58..60].copy_from_slice(b"`\n");
    out.extend_from_slice(&hdr);
    out.extend_from_slice(body);
    if !body.len().is_multiple_of(2) {
        out.push(b'\n');
    }
    out
}

fn build_cpio() -> Vec<u8> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<u8>, name: &str, data: &[u8]| {
        let nlen = name.len() + 1;
        let hdr = format!(
            "070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}",
            1, 0o100644, 0, 0, 1, 0, data.len(), 0, 0, 0, 0, nlen, 0
        );
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out.extend_from_slice(data);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    };
    push(&mut out, "hello.txt", b"cpio content");
    push(&mut out, "TRAILER!!!", b"");
    out
}

fn build_ts(m2ts: bool) -> Vec<u8> {
    let stride = if m2ts { 192 } else { 188 };
    let sync = if m2ts { 4 } else { 0 };
    let mut out = vec![0u8; stride * 16];
    for i in 0..16 {
        let p = i * stride;
        if m2ts {
            w32be(&mut out, p, (i as u32) * 100);
        }
        out[p + sync] = 0x47;
        out[p + sync + 1] = 0x40; // PUSI=1, PID=0 (PAT)
        out[p + sync + 2] = 0x00;
        out[p + sync + 3] = 0x10 | (i as u8 & 0x0f);
    }
    out
}

fn build_asf(video: bool, audio: bool) -> Vec<u8> {
    let hdr_guid: [u8; 16] = [
        0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0x00, 0xaa, 0x00, 0x62, 0xce,
        0x6c,
    ];
    let file_guid: [u8; 16] = [
        0xa1, 0xdc, 0xab, 0x8c, 0x47, 0xa9, 0xcf, 0x11, 0x8e, 0xe4, 0x00, 0xc0, 0x0c, 0x20, 0x53,
        0x65,
    ];
    let stream_guid: [u8; 16] = [
        0x91, 0x07, 0xdc, 0xb7, 0xb7, 0xa9, 0xcf, 0x11, 0x8e, 0xe6, 0x00, 0xc0, 0x0c, 0x20, 0x53,
        0x65,
    ];
    let vid_guid: [u8; 16] = [
        0xc0, 0xef, 0x19, 0xbc, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44,
        0x2b,
    ];
    let aud_guid: [u8; 16] = [
        0x40, 0x9e, 0x69, 0xf8, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0x00, 0x80, 0x5f, 0x5c, 0x44,
        0x2b,
    ];

    let total_len = 512u64;
    let mut sub = Vec::new();
    let mut obj_cnt = 1u32;
    // File properties object (56B)
    let mut fobj = vec![0u8; 56];
    fobj[..16].copy_from_slice(&file_guid);
    w64le(&mut fobj, 16, 56);
    w64le(&mut fobj, 40, total_len);
    sub.extend_from_slice(&fobj);
    if video || audio {
        let mut sobj = vec![0u8; 48];
        sobj[..16].copy_from_slice(&stream_guid);
        w64le(&mut sobj, 16, 48);
        sobj[24..40].copy_from_slice(if video { &vid_guid } else { &aud_guid });
        sub.extend_from_slice(&sobj);
        obj_cnt += 1;
    }
    let mut out = vec![0u8; 30];
    out[..16].copy_from_slice(&hdr_guid);
    w64le(&mut out, 16, (30 + sub.len()) as u64);
    w32le(&mut out, 24, obj_cnt);
    out[28] = 0x01;
    out[29] = 0x02;
    out.extend_from_slice(&sub);
    out.resize(total_len as usize, 0x22);
    out
}

fn build_midi() -> Vec<u8> {
    let mut out = b"MThd\x00\x00\x00\x06\x00\x01\x00\x02\x01\xe0".to_vec();
    for _ in 0..2 {
        out.extend_from_slice(b"MTrk");
        out.extend_from_slice(&4u32.to_be_bytes());
        out.extend_from_slice(&[0x00, 0xff, 0x2f, 0x00]);
    }
    out
}

fn build_ape() -> Vec<u8> {
    let mut out = vec![0u8; 52 + 24 + 64];
    out[..4].copy_from_slice(b"MAC ");
    w16le(&mut out, 4, 3990);
    w32le(&mut out, 8, 52); // descriptor
    w32le(&mut out, 12, 24); // header
    w32le(&mut out, 24, 64); // audio_bytes
    out
}

fn build_wv() -> Vec<u8> {
    let mut out = Vec::new();
    for blk in 0..2u32 {
        let mut h = vec![0u8; 32];
        h[..4].copy_from_slice(b"wvpk");
        w32le(&mut h, 4, 40); // block_size = 24 hdr tail + 16 payload
        w16le(&mut h, 8, 0x0407);
        w32le(&mut h, 12, 200); // total_samples
        w32le(&mut h, 16, blk * 100); // block_index
        w32le(&mut h, 20, 100); // block_samples
        out.extend_from_slice(&h);
        out.extend_from_slice(&[0xaa; 16]);
    }
    out
}

fn build_mobi(azw3: bool) -> Vec<u8> {
    // PalmDB header (78) + 2 record entries (16) = 94
    let mut out = vec![0u8; 256];
    out[..10].copy_from_slice(b"StrataBook");
    out[60..68].copy_from_slice(b"BOOKMOBI");
    w16be(&mut out, 76, 2); // 2 records
    w32be(&mut out, 78, 100); // rec 0 at 100
    w32be(&mut out, 86, 180); // rec 1 at 180
    out[116..120].copy_from_slice(b"MOBI");
    w32be(&mut out, 136, if azw3 { 8 } else { 6 });
    out
}

fn build_djvu() -> Vec<u8> {
    let mut out = b"AT&TFORM".to_vec();
    out.extend_from_slice(&36u32.to_be_bytes());
    out.extend_from_slice(b"DJVU");
    out.extend_from_slice(&[0x44; 32]);
    out
}

fn build_chm() -> Vec<u8> {
    let mut out = vec![0u8; 256];
    out[..4].copy_from_slice(b"ITSF");
    w32le(&mut out, 4, 3);
    w32le(&mut out, 8, 96);
    w64le(&mut out, 40, 96); // sec0 off
    w64le(&mut out, 48, 24); // sec0 len
    w64le(&mut out, 56, 120); // sec1 off
    w64le(&mut out, 64, 136); // sec1 len -> end 256
    w64le(&mut out, 96 + 8, 256); // declared total size
    out[120..124].copy_from_slice(b"ITSP");
    out
}

fn build_sfnt(otf: bool) -> Vec<u8> {
    let num_tables = 4u16; // pow2=4 -> searchRange=64, entrySelector=2, rangeShift=0
    let mut out = vec![0u8; 12 + 4 * 16];
    out[..4].copy_from_slice(if otf { b"OTTO" } else { b"\x00\x01\x00\x00" });
    w16be(&mut out, 4, num_tables);
    w16be(&mut out, 6, 64);
    w16be(&mut out, 8, 2);
    w16be(&mut out, 10, 0);
    let tags: [&[u8; 4]; 4] = if otf {
        [b"CFF ", b"cmap", b"head", b"name"]
    } else {
        [b"cmap", b"glyf", b"head", b"loca"]
    };
    let mut data_off = out.len() as u32;
    for (i, tag) in tags.iter().enumerate() {
        let e = 12 + i * 16;
        out[e..e + 4].copy_from_slice(*tag);
        w32be(&mut out, e + 8, data_off);
        w32be(&mut out, e + 12, 16);
        out.extend_from_slice(&[0x66; 16]);
        data_off += 16;
    }
    out
}

fn build_woff2() -> Vec<u8> {
    let mut out = vec![0u8; 96];
    out[..4].copy_from_slice(b"wOF2");
    out[4..8].copy_from_slice(b"\x00\x01\x00\x00");
    w32be(&mut out, 8, 96);
    w16be(&mut out, 12, 4);
    w32be(&mut out, 16, 256);
    out
}

#[test]
fn expanded_signature_library_sha256_and_verify() -> Result<()> {
    assert!(format_count() >= 100, "expected 100+ formats, got {}", format_count());
    assert_eq!(format_category("cr2"), Some(FormatCategory::CameraRaw));
    assert_eq!(format_category("parquet"), Some(FormatCategory::DatabaseMail));
    assert_eq!(format_category("blend"), Some(FormatCategory::Engineering));
    assert_eq!(format_category("zst"), Some(FormatCategory::ArchiveImage));
    assert_eq!(format_category("m2ts"), Some(FormatCategory::MediaEbook));

    // Pack 44 distinct real-structure specimens onto a single synthetic disk image
    // separated by non-zero noise padding and sector-aligned boundaries.
    let fixtures: Vec<(&str, Vec<u8>, bool)> = vec![
        // Camera RAW + plain TIF distinction
        ("tif", build_tiff_variant(b"II\x2a\0", false, Some("Generic"), false, false), true),
        ("cr2", build_tiff_variant(b"II\x2a\0", true, Some("Canon"), false, true), true),
        ("cr3", build_cr3(), true),
        ("nef", build_tiff_variant(b"MM\0\x2a", false, Some("NIKON CORPORATION"), false, true), true),
        ("arw", build_tiff_variant(b"II\x2a\0", false, Some("SONY"), false, true), true),
        ("dng", build_tiff_variant(b"II\x2a\0", false, Some("Leica"), true, true), true),
        ("orf", build_tiff_variant(b"IIRO", false, Some("OLYMPUS"), false, true), true),
        ("rw2", build_tiff_variant(b"II\x55\0", false, Some("Panasonic"), false, true), true),
        ("raf", build_raf(), true),
        ("pef", build_tiff_variant(b"MM\0\x2a", false, Some("PENTAX"), false, true), true),
        // Database & Email
        ("mdb", build_mdb(false), true),
        ("accdb", build_mdb(true), true),
        ("dbf", build_dbf(), true),
        ("pst", build_pst(false), true),
        ("ost", build_pst(true), true),
        (
            "eml",
            b"From: alice@example.com\r\nTo: bob@example.com\r\nSubject: Audit Report\r\nDate: Sat, 26 Dec 2026 10:00:00 +0800\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"BND42\"\r\n\r\n--BND42\r\nHello\r\n--BND42--\r\n".to_vec(),
            true,
        ),
        (
            "mbox",
            b"From alice@example.com Sat Dec 26 10:00:00 2026\nFrom: alice@example.com\nDate: Sat, 26 Dec 2026 10:00:00 +0000\nSubject: Hello\n\nBody text here.\n".to_vec(),
            true,
        ),
        ("parquet", build_parquet(), true),
        ("ldb", build_ldb(false), true),
        ("ldb", build_ldb(true), true),
        // Engineering, CAD & 3D
        ("dwg", build_dwg_r2000(), true),
        ("dxf", b"0\nSECTION\n2\nHEADER\n9\n$ACADVER\n1\nAC1015\n0\nENDSEC\n0\nEOF\n".to_vec(), true),
        ("svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><rect/></svg>".to_vec(), true),
        ("eps", b"%!PS-Adobe-3.0 EPSF-3.0\n%%BoundingBox: 0 0 10 10\n0 0 moveto\n%%EOF\n".to_vec(), true),
        ("ai", b"%!PS-Adobe-3.0\n%%Creator: Adobe Illustrator(R) 28\n0 0 moveto\n%%EOF\n".to_vec(), true),
        ("psb", build_psb(), true),
        ("stl", b"solid cube\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid cube\n".to_vec(), true),
        ("stl", build_stl_binary(), true),
        ("blend", build_blend(), true),
        ("3mf", build_3mf(), true),
        ("step", b"ISO-10303-21;\nHEADER;\nFILE_NAME('part.stp');\nENDSEC;\nDATA;\n#1=CARTESIAN_POINT('',(0.,0.,0.));\nENDSEC;\nEND-ISO-10303-21;\n".to_vec(), true),
        // Compressed & Disk Images
        ("xz", build_xz(), true),
        ("bz2", build_bz2(), true),
        ("zst", build_zst(), true),
        ("lz4", build_lz4(), true),
        ("cab", build_cab(), true),
        ("iso", build_iso(), true),
        ("wim", build_wim(), true),
        ("rpm", build_rpm(), true),
        ("deb", build_ar(true), true),
        ("ar", build_ar(false), true),
        ("cpio", build_cpio(), true),
        // Multimedia, Ebooks & Fonts
        ("ts", build_ts(false), true),
        ("m2ts", build_ts(true), true),
        ("wmv", build_asf(true, false), true),
        ("wma", build_asf(false, true), true),
        ("asf", build_asf(false, false), true),
        ("mid", build_midi(), true),
        ("ape", build_ape(), true),
        ("wv", build_wv(), true),
        ("mobi", build_mobi(false), false), // estimated length
        ("azw3", build_mobi(true), false),  // estimated length
        ("djvu", build_djvu(), true),
        ("chm", build_chm(), true),
        ("ttf", build_sfnt(false), true),
        ("otf", build_sfnt(true), true),
        ("woff2", build_woff2(), true),
    ];

    let mut img = vec![0u8; 4096]; // leading sector padding
    let mut placed: Vec<(&str, u64, Vec<u8>, bool)> = Vec::new();
    for (ext, data, exact_len) in fixtures {
        // Align each specimen to 4096B boundary with 0x00/0xEE separator
        let pad = (4096 - (img.len() % 4096)) % 4096;
        img.resize(img.len() + pad, 0);
        let start = img.len() as u64;
        img.extend_from_slice(&data);
        // Append trailing zeros so text/page-based carvers see clean boundary
        img.resize(img.len() + 4096, 0);
        placed.push((ext, start, data, exact_len));
    }

    let total = img.len() as u64;
    let m = Meter::default();
    let mut cursor = Cursor::new(&img);
    let mut session = Session::new(
        &mut cursor,
        Span {
            start: 0,
            len: total,
        },
        total,
        Plan::default(),
    )?;
    session.run(&mut cursor, total, &m)?;
    assert!(session.complete());

    for (ext, start, expected, exact_len) in &placed {
        let hit = session
            .hits
            .iter()
            .find(|h| h.start == *start && h.ext == *ext)
            .unwrap_or_else(|| {
                panic!(
                    "missing carved hit for `{ext}` at offset {start}; nearby hits: {:?}",
                    session
                        .hits
                        .iter()
                        .filter(|h| h.start.abs_diff(*start) < 65536)
                        .collect::<Vec<_>>()
                )
            });
        if *exact_len {
            assert_eq!(hit.len, expected.len() as u64, "length mismatch for `{ext}`");
            let recovered = &img[hit.start as usize..(hit.start + hit.len) as usize];
            assert_eq!(sha256(recovered), sha256(expected), "SHA-256 mismatch for `{ext}`");
        } else {
            assert!(hit.len >= 120, "estimated hit too small for `{ext}`");
        }
        // Check structural pre-verification API
        let v = verify_hit(&mut cursor, hit, &m)?;
        assert!(v.ok, "verify_hit failed for `{ext}`: {}", v.summary);
    }

    // Verify tamper-evident `.scan` save/load & stats
    let tmp = tempfile::tempdir()?;
    let scan_file = tmp.path().join("recovery.scan");
    session.save_checked(&scan_file)?;
    let loaded = Session::load_checked(&scan_file)?;
    assert_eq!(loaded.hits.len(), session.hits.len());
    assert!(loaded.stats().verified >= 30);
    assert!(loaded.stats().complete);

    // Flip one byte inside the saved `.scan` -> checksum check must fail!
    let mut tampered = std::fs::read(&scan_file)?;
    let mid = tampered.len() - 10;
    tampered[mid] ^= 0x01;
    std::fs::write(&scan_file, &tampered)?;
    assert!(Session::load_checked(&scan_file).is_err());

    Ok(())
}

#[test]
fn multi_source_dedup_merge_and_smart_naming() -> Result<()> {
    let m = Meter::default();
    // Build a synthetic raw image containing:
    //  - 0x1000: a valid 3MF container with an embedded JPEG at +500
    //  - 0x4000: a standalone PNG
    //  - 0x6000: an exact duplicate PNG (same SHA-256)
    let mut img = vec![0u8; 0x8000];
    let three_mf = build_3mf();
    img[0x1000..0x1000 + three_mf.len()].copy_from_slice(&three_mf);
    let png_stub = b"\x89PNG\r\n\x1a\nPAYLOAD_PNG_DATA_123456";
    img[0x4000..0x4000 + png_stub.len()].copy_from_slice(png_stub);
    img[0x6000..0x6000 + png_stub.len()].copy_from_slice(png_stub);

    // Build two fake volumes::Entry items via a tiny FAT12 scan or inspect path:
    // Instead, test merge_sources directly with hits + nested + duplicate!
    let hits = vec![
        carve::Hit {
            start: 0x1000,
            len: three_mf.len() as u64,
            ext: "3mf".into(),
            confidence: "目录匹配".into(),
            integrity: Integrity::Verified,
            detail: String::new(),
        },
        // Nested JPG inside the 3MF container range
        carve::Hit {
            start: 0x1010,
            len: 32,
            ext: "jpg".into(),
            confidence: "头尾匹配".into(),
            integrity: Integrity::HeaderFooter,
            detail: String::new(),
        },
        // Standalone PNG
        carve::Hit {
            start: 0x4000,
            len: png_stub.len() as u64,
            ext: "png".into(),
            confidence: "结构匹配".into(),
            integrity: Integrity::Verified,
            detail: String::new(),
        },
        // Exact SHA-256 duplicate PNG at 0x6000
        carve::Hit {
            start: 0x6000,
            len: png_stub.len() as u64,
            ext: "png".into(),
            confidence: "结构匹配".into(),
            integrity: Integrity::Verified,
            detail: String::new(),
        },
    ];
    let mut c = Cursor::new(&img);
    let merged = merge_sources(&[], &[], &hits, Some(&mut c), MergeOptions::default(), &m)?;
    assert_eq!(merged.stats.nested_filtered, 1);
    assert_eq!(merged.stats.duplicate_filtered, 1);
    assert_eq!(merged.stats.signature_unique, 2);
    assert_eq!(merged.entries.len(), 2);

    // Real filesystem + signature fusion: verify matched extension gets
    // `signature_verified=true` while an overwritten file whose header changed
    // from `.txt` to `3mf` gets `signature_mismatch=true`!
    let mut fat = vec![0u8; 64 * 512];
    fat[..3].copy_from_slice(&[0xeb, 0x3c, 0x90]);
    fat[3..11].copy_from_slice(b"MSDOS5.0");
    w16le(&mut fat, 11, 512);
    fat[13] = 1;
    w16le(&mut fat, 14, 1);
    fat[16] = 2;
    w16le(&mut fat, 17, 16);
    w16le(&mut fat, 19, 64);
    fat[21] = 0xf8;
    w16le(&mut fat, 22, 1);
    fat[510..512].copy_from_slice(&[0x55, 0xaa]);
    let root = 3 * 512;
    let data = 4 * 512;
    // Cluster 2: deleted "MODEL.3MF" containing real 3MF bytes
    fat[data..data + three_mf.len()].copy_from_slice(&three_mf);
    fat[root..root + 11].copy_from_slice(b"\xe5ODEL   3MF");
    fat[root + 11] = 0x20;
    w16le(&mut fat, root + 26, 2);
    w32le(&mut fat, root + 28, three_mf.len() as u32);
    // Cluster 4: deleted "NOTES.PDF" whose physical start now holds a 3MF/ZIP header -> mismatch!
    let cl4 = data + 2 * 512;
    fat[cl4..cl4 + three_mf.len()].copy_from_slice(&three_mf);
    fat[root + 32..root + 43].copy_from_slice(b"\xe5OTES   PDF");
    fat[root + 32 + 11] = 0x20;
    w16le(&mut fat, root + 32 + 26, 4);
    w32le(&mut fat, root + 32 + 28, three_mf.len() as u32);

    let stop = std::sync::atomic::AtomicBool::new(false);
    let cat = volumes::scan(
        &mut Cursor::new(&fat),
        0,
        fat.len() as u64,
        &volumes::ScanOptions {
            include_deleted: true,
            ..Default::default()
        },
        &stop,
    )?;
    let mut fc = Cursor::new(&fat);
    let mut fses = Session::new(
        &mut fc,
        Span {
            start: 0,
            len: fat.len() as u64,
        },
        fat.len() as u64,
        Plan::default(),
    )?;
    fses.run(&mut fc, fat.len() as u64, &m)?;
    let fused = merge_sources(
        &cat.entries,
        &[],
        &fses.hits,
        Some(&mut fc),
        MergeOptions::default(),
        &m,
    )?;
    assert_eq!(fused.stats.signature_matched_fs, 1);
    assert_eq!(fused.stats.signature_mismatched_fs, 1);
    assert_eq!(fused.stats.signature_unique, 0);
    let ok_row = fused.entries.iter().find(|e| e.name == "_ODEL.3MF").unwrap();
    assert!(ok_row.signature_verified && !ok_row.signature_mismatch);
    let bad_row = fused.entries.iter().find(|e| e.name == "_OTES.PDF").unwrap();
    assert!(bad_row.signature_mismatch && !bad_row.signature_verified);
    assert!(bad_row.note.contains("疑似已覆盖"));

    // Smart naming tests: PDF /Title, ID3v2, FLAC Vorbis Comment, TIFF EXIF
    let pdf = b"%PDF-1.7\n1 0 obj << /Title (Annual_Financial_2026) >> endobj\n%%EOF";
    let pdf_name = suggest_name(pdf, "pdf", 0x1234).unwrap();
    assert!(pdf_name.starts_with("Annual_Financial_2026_") && pdf_name.ends_with(".pdf"));

    // ID3v2.3 with TIT2="Moonlight" and TPE1="Debussy"
    let mut mp3 = b"ID3\x03\x00\x00\x00\x00\x00\x28".to_vec();
    mp3.extend_from_slice(b"TIT2\x00\x00\x00\x0a\x00\x00\x03Moonlight");
    mp3.extend_from_slice(b"TPE1\x00\x00\x00\x08\x00\x00\x03Debussy");
    let mp3_name = suggest_name(&mp3, "mp3", 0x55).unwrap();
    assert!(mp3_name.contains("Debussy - Moonlight") && mp3_name.ends_with(".mp3"));

    // FLAC Vorbis comment block
    let mut flac = b"fLaC".to_vec();
    let mut vc = Vec::new();
    vc.extend_from_slice(&4u32.to_le_bytes());
    vc.extend_from_slice(b"test");
    vc.extend_from_slice(&2u32.to_le_bytes());
    for tag in [b"ARTIST=Bach".as_slice(), b"TITLE=Prelude"] {
        vc.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        vc.extend_from_slice(tag);
    }
    let blen = vc.len() as u32;
    flac.push(0x80 | 4); // last block, type=4 Vorbis Comment
    flac.push(((blen >> 16) & 0xff) as u8);
    flac.push(((blen >> 8) & 0xff) as u8);
    flac.push((blen & 0xff) as u8);
    flac.extend_from_slice(&vc);
    let flac_name = suggest_name(&flac, "flac", 0x99).unwrap();
    assert!(flac_name.contains("Bach - Prelude") && flac_name.ends_with(".flac"));

    // TIFF/RAW EXIF DateTime + Model
    let mut tiff = vec![0u8; 256];
    tiff[..4].copy_from_slice(b"II\x2a\0");
    w32le(&mut tiff, 4, 8);
    w16le(&mut tiff, 8, 2);
    // Tag 0x0110 Model -> offset 100
    w16le(&mut tiff, 10, 0x0110);
    w16le(&mut tiff, 12, 2);
    w32le(&mut tiff, 14, 13);
    w32le(&mut tiff, 18, 100);
    // Tag 0x0132 DateTime -> offset 120
    w16le(&mut tiff, 22, 0x0132);
    w16le(&mut tiff, 24, 2);
    w32le(&mut tiff, 26, 20);
    w32le(&mut tiff, 30, 120);
    tiff[100..113].copy_from_slice(b"Canon EOS R5\0");
    tiff[120..140].copy_from_slice(b"2026:12:26 15:30:00\0");
    let raw_name = suggest_name(&tiff, "cr2", 0xabcd).unwrap();
    assert!(raw_name.contains("20261226153000_Canon EOS R5") && raw_name.ends_with(".cr2"));

    Ok(())
}

#[test]
fn smart_load_ext4_damaged_primary_superblock_fallback() -> Result<()> {
    // Construct a 2-group ext4 volume (4096B blocks, 256 blocks per group, 512 total blocks = 2 MiB)
    // with a valid backup superblock in block group 1 (offset = 256 * 4096 = 1 MiB).
    // Wipe the primary superblock (offset 1024..2048), then verify `smart_load::open`
    // seamlessly loads the intact directory & exports file bytes with 100% SHA-256 match!
    const BS: usize = 4096;
    const BPG: usize = 256;
    const TOTAL_BLOCKS: usize = 512;
    let mut img = vec![0u8; TOTAL_BLOCKS * BS];

    let build_sb = |group_nr: u16| -> Vec<u8> {
        let mut sb = vec![0u8; 1024];
        w32le(&mut sb, 0, 128); // inodes_count (64 per group * 2 groups)
        w32le(&mut sb, 4, TOTAL_BLOCKS as u32);
        w32le(&mut sb, 20, 0); // first_data_block
        w32le(&mut sb, 24, 2); // 4096B blocks
        w32le(&mut sb, 32, BPG as u32);
        w32le(&mut sb, 40, 64); // ipg
        w16le(&mut sb, 56, 0xef53);
        w32le(&mut sb, 76, 1);
        w32le(&mut sb, 84, 11);
        w16le(&mut sb, 88, 256);
        w16le(&mut sb, 90, group_nr);
        w32le(&mut sb, 96, 0x42); // FILETYPE | EXTENTS
        sb[120..128].copy_from_slice(b"SMARTEXT");
        sb
    };
    // Place backup superblock ONLY at group 1 (primary at 1024 remains all zeros / wiped!)
    img[BPG * BS..BPG * BS + 1024].copy_from_slice(&build_sb(1));

    // Group 0 descriptor at block 1
    w32le(&mut img, BS, 2); // block bitmap
    w32le(&mut img, BS + 4, 3); // inode bitmap
    w32le(&mut img, BS + 8, 4); // inode table (blocks 4..8)
    // Group 1 descriptor at block 1 + 32
    w32le(&mut img, BS + 32, (BPG + 2) as u32);
    w32le(&mut img, BS + 36, (BPG + 3) as u32);
    w32le(&mut img, BS + 40, (BPG + 4) as u32);

    let itab = 4 * BS;
    let write_inode = |img: &mut [u8], id: u32, mode: u16, size: u64, phys: u64, blocks: u16| {
        let off = itab + (id as usize - 1) * 256;
        w16le(img, off, mode);
        w32le(img, off + 4, size as u32);
        w16le(img, off + 26, 1);
        w32le(img, off + 32, 0x8_0000);
        w16le(img, off + 40, 0xf30a);
        w16le(img, off + 42, 1);
        w16le(img, off + 44, 4);
        w16le(img, off + 46, 0);
        w32le(img, off + 52, 0);
        w16le(img, off + 56, blocks);
        w32le(img, off + 60, phys as u32);
    };
    // Root dir (inode 2) at block 10
    write_inode(&mut img, 2, 0x41ed, BS as u64, 10, 1);
    let root = &mut img[10 * BS..11 * BS];
    w32le(root, 0, 2);
    w16le(root, 4, 12);
    root[6] = 1;
    root[7] = 2;
    root[8] = b'.';
    w32le(root, 12, 2);
    w16le(root, 16, 12);
    root[18] = 2;
    root[19] = 2;
    root[20..22].copy_from_slice(b"..");
    let fname = "backup_sb_recovered.bin";
    w32le(root, 24, 12);
    w16le(root, 28, (BS - 24) as u16);
    root[30] = fname.len() as u8;
    root[31] = 1;
    root[32..32 + fname.len()].copy_from_slice(fname.as_bytes());

    // Payload file (inode 12) at blocks 20..23
    let payload: Vec<u8> = (0..10_000u32).map(|i| ((i * 73 + 19) & 0xff) as u8).collect();
    img[20 * BS..20 * BS + payload.len()].copy_from_slice(&payload);
    write_inode(&mut img, 12, 0x81a4, payload.len() as u64, 20, 3);

    let tmp = tempfile::tempdir()?;
    let img_path = tmp.path().join("ext4_damaged_primary.img");
    {
        let mut f = File::create(&img_path)?;
        f.write_all(&img)?;
        f.sync_all()?;
    }
    let original_hash = sha256(&img);
    let m = Meter::default();
    let media = Media::image(&img_path, Some(512), None, &m)?;
    let zone = Span::new(0, img.len() as u64, img.len() as u64)?;
    let listing = smart_load::open(&media, zone, 1000, &m)?;
    assert!(listing.source.contains("ext4") && listing.source.contains("备用超级块"));
    assert!(listing.warnings.iter().any(|w| w.contains("主超级块受损")));
    let item = listing
        .rows
        .iter()
        .find(|r| r.path == "/backup_sb_recovered.bin")
        .expect("file recovered via backup superblock");
    let out_path = tmp.path().join("recovered.bin");
    item.export(&media, &out_path, &m)?;
    assert_eq!(sha256(&std::fs::read(&out_path)?), sha256(&payload));
    // Confirm source image remained completely unmodified
    assert_eq!(sha256(&std::fs::read(&img_path)?), original_hash);
    Ok(())
}
