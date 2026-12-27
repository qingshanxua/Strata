//! 生成 0.3.0 分区引擎第三方工具交叉验证镜像集（仅在调用方指定的新目录内写入普通镜像文件）。
//! 涵盖：GPT 扩容深度修复（512B & 4Kn）、FAT16/FAT32/exFAT/NTFS 尾部搬移收缩、移动、合并、格式化与文件增删。
use layout::*;
use std::{
    env, fs,
    io::{Cursor, Result},
    path::Path,
};

fn write_img(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    fs::write(dir.join(name), data)
}

fn slice_part<'a>(buf: &'a [u8], d: &Disk, number: u32) -> &'a [u8] {
    let p = d.partition(number).unwrap();
    let ss = d.sector_size as usize;
    &buf[p.start as usize * ss..(p.start + p.sectors) as usize * ss]
}

fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (((i * 37) ^ (i >> 4) ^ usize::from(seed)) % 251) as u8)
        .collect()
}

fn main() -> Result<()> {
    let dir_arg = env::args()
        .nth(1)
        .expect("用法: cargo run --example verify_v030 -- <新建输出目录>");
    let dir = Path::new(&dir_arg);
    fs::create_dir_all(dir)?;

    let payload_a = pattern_bytes(1_200_000, 0x11);
    let payload_b = pattern_bytes(320_000, 0x29);
    write_img(dir, "expected_a.bin", &payload_a)?;
    write_img(dir, "expected_b.bin", &payload_b)?;

    // 1. GPT 扩容偏移修复（512B 与 4Kn）
    for (ss, name) in [(512u32, "gpt-expanded-512.gpt"), (4096, "gpt-expanded-4096.gpt")] {
        let old_size = 8u64 << 20;
        let new_size = 16u64 << 20;
        let unit = (1u64 << 20) / u64::from(ss);
        let mut raw = vec![0u8; old_size as usize];
        let mut f = Cursor::new(&mut raw);
        let mut d = Disk::new(old_size, ss, Scheme::Gpt)?;
        d.add(unit, 4 * unit, BASIC, "ExpandedVol")?;
        d.save(&mut f)?;
        raw.resize(new_size as usize, 0);
        let mut cur = Cursor::new(raw);
        let fixed = repair_gpt(
            &mut cur,
            new_size,
            ss,
            GptRepairMode::FromPrimary {
                expand_usable: true,
            },
        )?;
        assert!(fixed.primary_valid && fixed.backup_valid);
        write_img(dir, name, cur.get_ref())?;
    }

    // 2. FAT16 & FAT32 尾部搬移收缩（含嵌套子目录、新建与删除文件）
    for (fs_name, mib, filler_mib, target_mib, out_name) in [
        ("FAT16", 16u64, 10u64, 10u64, "fat16-tail-shrink.img"),
        ("FAT32", 48u64, 38u64, 36u64, "fat32-tail-shrink.img"),
    ] {
        let size = (mib + 2) << 20;
        let mut f = Cursor::new(vec![0u8; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, mib * 2048, BASIC, "FAT")?;
        d.format(&mut f, 1, fs_name, "TAILFAT", |_, _| true)?;
        d.write_file(&mut f, 1, "/TEMP.BIN", &mut std::io::repeat(0x77), filler_mib << 20, |_, _| true)?;
        d.mkdir(&mut f, 1, "/DIRA")?;
        d.mkdir(&mut f, 1, "/DIRA/SUB")?;
        d.write_file(&mut f, 1, "/DIRA/A.BIN", &mut &payload_a[..], payload_a.len() as u64, |_, _| true)?;
        d.write_file(&mut f, 1, "/DIRA/SUB/B.BIN", &mut &payload_b[..], payload_b.len() as u64, |_, _| true)?;
        d.delete(&mut f, 1, "/TEMP.BIN")?;
        d.resize(&mut f, 1, target_mib * 2048, |_, _| true)?;
        d.save(&mut f)?;
        let after = read(&mut f, size, 512)?;
        assert!(after.check_filesystem(&mut f, 1, |_, _| true)?.healthy);
        write_img(dir, out_name, slice_part(f.get_ref(), &after, 1))?;
    }

    // 3. exFAT 尾部搬移收缩
    {
        let size = 26u64 << 20;
        let mut f = Cursor::new(vec![0u8; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, 24 * 2048, BASIC, "EXFAT")?;
        d.format(&mut f, 1, "exFAT", "TAILEX", |_, _| true)?;
        d.write_file(&mut f, 1, "/HOLE.BIN", &mut std::io::repeat(0x55), 14 << 20, |_, _| true)?;
        d.mkdir(&mut f, 1, "/DIRA")?;
        d.write_file(&mut f, 1, "/DIRA/A.BIN", &mut &payload_a[..], payload_a.len() as u64, |_, _| true)?;
        d.write_file(&mut f, 1, "/B.BIN", &mut &payload_b[..], payload_b.len() as u64, |_, _| true)?;
        d.delete(&mut f, 1, "/HOLE.BIN")?;
        d.resize(&mut f, 1, 12 * 2048, |_, _| true)?;
        d.save(&mut f)?;
        let after = read(&mut f, size, 512)?;
        assert!(after.check_filesystem(&mut f, 1, |_, _| true)?.healthy);
        write_img(dir, "exfat-tail-shrink.img", slice_part(f.get_ref(), &after, 1))?;
    }

    // 4. NTFS 尾部搬移收缩
    {
        let size = 42u64 << 20;
        let mut f = Cursor::new(vec![0u8; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, 40 * 2048, BASIC, "NTFS")?;
        d.format(&mut f, 1, "NTFS", "TAILNT", |_, _| true)?;
        d.write_file(&mut f, 1, "/HOLE.BIN", &mut std::io::repeat(0x88), 20 << 20, |_, _| true)?;
        d.write_file(&mut f, 1, "/A.BIN", &mut &payload_a[..], payload_a.len() as u64, |_, _| true)?;
        d.write_file(&mut f, 1, "/B.BIN", &mut &payload_b[..], payload_b.len() as u64, |_, _| true)?;
        d.delete(&mut f, 1, "/HOLE.BIN")?;
        d.resize(&mut f, 1, 16 * 2048, |_, _| true)?;
        d.save(&mut f)?;
        let after = read(&mut f, size, 512)?;
        assert!(after.check_filesystem(&mut f, 1, |_, _| true)?.healthy);
        write_img(dir, "ntfs-tail-shrink.img", slice_part(f.get_ref(), &after, 1))?;
    }

    // 5. 移动分区（FAT32 / exFAT / NTFS 双向重叠移动）
    for (fs_name, mib, out_name) in [
        ("FAT32", 48u64, "moved-fat32.img"),
        ("exFAT", 16u64, "moved-exfat.img"),
        ("NTFS", 24u64, "moved-ntfs.img"),
    ] {
        let size = (mib + 6) << 20;
        let mut f = Cursor::new(vec![0u8; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, mib * 2048, BASIC, "MOVE")?;
        d.format(&mut f, 1, fs_name, "MOVED", |_, _| true)?;
        d.write_file(&mut f, 1, "/A.BIN", &mut &payload_a[..], payload_a.len() as u64, |_, _| true)?;
        d.move_partition(&mut f, 1, 6144, |_, _| true)?;
        d.move_partition(&mut f, 1, 4096, |_, _| true)?;
        d.save(&mut f)?;
        let after = read(&mut f, size, 512)?;
        assert!(after.check_filesystem(&mut f, 1, |_, _| true)?.healthy);
        write_img(dir, out_name, slice_part(f.get_ref(), &after, 1))?;
    }

    // 6. 合并分区（NTFS 与 FAT32）
    for (fs_name, each_mib, out_name) in [
        ("FAT32", 40u64, "merged-fat32.img"),
        ("NTFS", 24u64, "merged-ntfs.img"),
    ] {
        let size = (each_mib * 2 + 2) << 20;
        let mut f = Cursor::new(vec![0u8; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, each_mib * 2048, BASIC, "L")?;
        d.add((1 + each_mib) * 2048, each_mib * 2048, BASIC, "R")?;
        d.format(&mut f, 1, fs_name, "LEFT", |_, _| true)?;
        d.format(&mut f, 2, fs_name, "RIGHT", |_, _| true)?;
        d.write_file(&mut f, 1, "/A.BIN", &mut &payload_a[..], payload_a.len() as u64, |_, _| true)?;
        d.write_file(&mut f, 2, "/B.BIN", &mut &payload_b[..], payload_b.len() as u64, |_, _| true)?;
        d.merge(&mut f, 1, 2, "MERGED", |_, _| true)?;
        d.save(&mut f)?;
        let after = read(&mut f, size, 512)?;
        assert!(after.check_filesystem(&mut f, 1, |_, _| true)?.healthy);
        write_img(dir, out_name, slice_part(f.get_ref(), &after, 1))?;
    }

    // 7. ext4 格式化与卷标
    {
        let size = 34u64 << 20;
        let mut f = Cursor::new(vec![0u8; size as usize]);
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        d.add(2048, 32 * 2048, LINUX, "EXT4")?;
        d.format(&mut f, 1, "ext4", "STRATAEXT", |_, _| true)?;
        d.set_label(&mut f, 1, "STRATA030")?;
        d.save(&mut f)?;
        let after = read(&mut f, size, 512)?;
        assert!(after.check_filesystem(&mut f, 1, |_, _| true)?.healthy);
        write_img(dir, "ext4-formatted.img", slice_part(f.get_ref(), &after, 1))?;
    }

    println!("verify_v030 fixtures generated in {}", dir.display());
    Ok(())
}
