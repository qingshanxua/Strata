//! Strata 0.4.0 离线镜像生成器：生成供 WSL 独立第三方工具交叉验证的镜像集。
//! 用法：cargo run --locked -j 2 --manifest-path layout/Cargo.toml --example verify_v040 -- <输出目录>
use layout::{Disk, HFS, LINUX, Scheme};
use std::fs::OpenOptions;
use std::io::{Read, Result, Seek, SeekFrom, Write};
use std::path::Path;

fn make_image(path: &Path, bytes: u64) -> Result<std::fs::File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    f.set_len(bytes)?;
    Ok(f)
}

fn extract_slice(src: &mut std::fs::File, offset: u64, len: u64, dst: &Path) -> Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;
    src.seek(SeekFrom::Start(offset))?;
    let mut left = len;
    let mut buf = vec![0u8; 1024 * 1024];
    while left > 0 {
        let take = left.min(buf.len() as u64) as usize;
        src.read_exact(&mut buf[..take])?;
        out.write_all(&buf[..take])?;
        left -= take as u64;
    }
    out.flush()
}

fn main() -> Result<()> {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "verify_v040_out".into());
    let dir = Path::new(&out);
    std::fs::create_dir_all(dir)?;

    // 1. HFS+ & HFSX (GPT 整盘 + 纯分区切片)
    for (disk_name, part_name, fs, label) in [
        ("gpt_hfsplus.img", "hfsplus_32m.img", "HFS+", "StrataHFS"),
        ("gpt_hfsx.img", "hfsx_32m.img", "HFSX", "StrataHFSX"),
    ] {
        let size = 36 * 1024 * 1024u64;
        let mut f = make_image(&dir.join(disk_name), size)?;
        let mut d = Disk::new(size, 512, Scheme::Gpt)?;
        let n = d.add(2048, 65536, HFS, label)?; // 32 MiB exact
        d.format(&mut f, n, fs, label, |_, _| true)?;
        d.save(&mut f)?;
        let p = d.partition(n)?;
        extract_slice(&mut f, p.start * 512, p.sectors * 512, &dir.join(part_name))?;
        println!("generated {disk_name} + {part_name} ({fs}, label={label})");
    }

    // 2. XFS v5 (32 MiB、64 MiB、320 MiB 与 4Kn 64 MiB)
    for (disk_name, part_name, vol_mb, ss, label) in [
        ("gpt_xfs_32m.img", "xfs_32m.img", 32u64, 512u32, "XFS32M"),
        ("gpt_xfs_64m.img", "xfs_64m.img", 64u64, 512u32, "StrataXFS"),
        ("gpt_xfs_320m.img", "xfs_320m.img", 320u64, 512u32, "XFS320M"),
        ("gpt_xfs_4kn.img", "xfs_4kn_64m.img", 64u64, 4096u32, "XFS4KN"),
    ] {
        let vol_bytes = vol_mb * 1024 * 1024;
        let disk_bytes = vol_bytes + 4 * 1024 * 1024;
        let mut f = make_image(&dir.join(disk_name), disk_bytes)?;
        let mut d = Disk::new(disk_bytes, ss, Scheme::Gpt)?;
        let start = (1024 * 1024) / u64::from(ss);
        let secs = vol_bytes / u64::from(ss);
        let n = d.add(start, secs, LINUX, label)?;
        d.format(&mut f, n, "XFS", label, |_, _| true)?;
        d.save(&mut f)?;
        let p = d.partition(n)?;
        extract_slice(
            &mut f,
            p.start * u64::from(ss),
            p.sectors * u64::from(ss),
            &dir.join(part_name),
        )?;
        println!("generated {disk_name} + {part_name} (XFS {vol_mb}MiB, ss={ss}, label={label})");
    }

    // 3. ext2 / ext3 / ext4 离线文件写入（目录、大文件、多段 extent、跨目录移动目录、删除）
    for fs in ["ext2", "ext3", "ext4"] {
        let vol_bytes = 32 * 1024 * 1024u64;
        let disk_bytes = 36 * 1024 * 1024u64;
        let disk_name = format!("gpt_{fs}_write.img");
        let part_name = format!("{fs}_write.img");
        let mut f = make_image(&dir.join(&disk_name), disk_bytes)?;
        let mut d = Disk::new(disk_bytes, 512, Scheme::Gpt)?;
        let n = d.add(2048, vol_bytes / 512, LINUX, fs)?;
        d.format(&mut f, n, fs, &format!("STRATA_{fs}"), |_, _| true)?;
        d.save(&mut f)?;

        d.mkdir(&mut f, n, "/alpha")?;
        d.mkdir(&mut f, n, "/alpha/sub")?;
        d.mkdir(&mut f, n, "/beta")?;
        let text = b"Strata 0.4.0 ext write verification payload\n";
        d.write_file(
            &mut f,
            n,
            "/alpha/note.txt",
            &mut std::io::Cursor::new(text),
            text.len() as u64,
            |_, _| true,
        )?;
        let big: Vec<u8> = (0..(150 * 1024 + 19)).map(|i| ((i * 73 + 11) & 0xFF) as u8).collect();
        d.write_file(
            &mut f,
            n,
            "/alpha/sub/large.bin",
            &mut std::io::Cursor::new(&big),
            big.len() as u64,
            |_, _| true,
        )?;
        // 制造碎片触发外部 extent index 节点（>4 段）
        let pad = vec![0x3Cu8; 8192];
        for i in 0..10 {
            d.write_file(
                &mut f,
                n,
                &format!("/tmp_{i}.dat"),
                &mut std::io::Cursor::new(&pad),
                pad.len() as u64,
                |_, _| true,
            )?;
        }
        for i in [0, 2, 4, 6, 8] {
            d.delete(&mut f, n, &format!("/tmp_{i}.dat"))?;
        }
        let multi: Vec<u8> = (0..(72 * 1024)).map(|i| ((i * 19 + 5) & 0xFF) as u8).collect();
        d.write_file(
            &mut f,
            n,
            "/multi.bin",
            &mut std::io::Cursor::new(&multi),
            multi.len() as u64,
            |_, _| true,
        )?;
        // 改名、跨目录移动目录、删除空目录
        d.rename(&mut f, n, "/alpha/note.txt", "/alpha/readme.txt")?;
        d.rename(&mut f, n, "/alpha/sub", "/beta/moved_sub")?;
        d.mkdir(&mut f, n, "/empty_gone")?;
        d.delete(&mut f, n, "/empty_gone")?;
        // 写入 60 个目录项触发目录块扩展（测试目录 2 块分配与 tail 校验）
        d.mkdir(&mut f, n, "/many")?;
        let tiny = b"ok";
        for i in 0..60 {
            d.write_file(
                &mut f,
                n,
                &format!("/many/entry_long_filename_test_padding_{i:03}.txt"),
                &mut std::io::Cursor::new(tiny),
                tiny.len() as u64,
                |_, _| true,
            )?;
        }

        let p = d.partition(n)?;
        extract_slice(&mut f, p.start * 512, p.sectors * 512, &dir.join(&part_name))?;
        println!("generated {disk_name} + {part_name} ({fs} write verified)");
    }

    // 4. ext4 离线扩容（32 MiB 单组 -> 200 MiB 双组 + 扩容后再写文件）
    {
        let disk_bytes = 220 * 1024 * 1024u64;
        let init_secs = (32 * 1024 * 1024u64) / 512;
        let grow_secs = (200 * 1024 * 1024u64) / 512;
        let mut f = make_image(&dir.join("gpt_ext4_grow.img"), disk_bytes)?;
        let mut d = Disk::new(disk_bytes, 512, Scheme::Gpt)?;
        let n = d.add(2048, init_secs, LINUX, "ext4grow")?;
        d.format(&mut f, n, "ext4", "EXT4_GROW", |_, _| true)?;
        d.save(&mut f)?;

        let payload: Vec<u8> = (0..(256 * 1024 + 13)).map(|i| ((i * 37 + 3) & 0xFF) as u8).collect();
        d.mkdir(&mut f, n, "/keep")?;
        d.write_file(
            &mut f,
            n,
            "/keep/before_grow.bin",
            &mut std::io::Cursor::new(&payload),
            payload.len() as u64,
            |_, _| true,
        )?;
        let a = d.assess_resize(&mut f, n, grow_secs)?;
        assert!(a.feasible, "ext4 扩容评估失败: {:?}", a.blockers);
        d.resize(&mut f, n, grow_secs, |_, _| true)?;
        d.save(&mut f)?;
        // 扩容后再写入文件验证新空间完全可用
        let after = b"Written after ext4 offline grow to 200 MiB!\n";
        d.write_file(
            &mut f,
            n,
            "/keep/after_grow.txt",
            &mut std::io::Cursor::new(after),
            after.len() as u64,
            |_, _| true,
        )?;
        let p = d.partition(n)?;
        extract_slice(&mut f, p.start * 512, p.sectors * 512, &dir.join("ext4_grow_200m.img"))?;
        println!("generated gpt_ext4_grow.img + ext4_grow_200m.img");
    }

    // 5. ext4 有条件离线收缩（64 MiB -> 32 MiB，含真实尾部 12 MiB 文件搬移！）
    {
        let disk_bytes = 68 * 1024 * 1024u64;
        let init_secs = (64 * 1024 * 1024u64) / 512;
        let shrink_secs = (32 * 1024 * 1024u64) / 512;
        let mut f = make_image(&dir.join("gpt_ext4_shrink_reloc.img"), disk_bytes)?;
        let mut d = Disk::new(disk_bytes, 512, Scheme::Gpt)?;
        let n = d.add(2048, init_secs, LINUX, "ext4shrink")?;
        d.format(&mut f, n, "ext4", "EXT4_SHRINK", |_, _| true)?;
        d.save(&mut f)?;

        // 先写 30 MiB 占位文件，把 /tail_payload.bin (8 MiB) 推到 > 32 MiB 尾部区，再删占位
        let filler = vec![0xEEu8; 30 * 1024 * 1024];
        d.write_file(
            &mut f,
            n,
            "/filler.tmp",
            &mut std::io::Cursor::new(&filler),
            filler.len() as u64,
            |_, _| true,
        )?;
        let tail_data: Vec<u8> = (0..(8 * 1024 * 1024 + 511))
            .map(|i| ((i * 53 + 17) & 0xFF) as u8)
            .collect();
        d.write_file(
            &mut f,
            n,
            "/tail_payload.bin",
            &mut std::io::Cursor::new(&tail_data),
            tail_data.len() as u64,
            |_, _| true,
        )?;
        d.delete(&mut f, n, "/filler.tmp")?;

        let a = d.assess_resize(&mut f, n, shrink_secs)?;
        assert!(a.feasible, "ext4 尾部搬移收缩评估失败: {:?}", a.blockers);
        assert!(
            a.relocation_bytes >= 8 * 1024 * 1024,
            "预期尾部搬移 >= 8 MiB，实际 {}",
            a.relocation_bytes
        );
        d.resize(&mut f, n, shrink_secs, |_, _| true)?;
        d.save(&mut f)?;
        let p = d.partition(n)?;
        extract_slice(
            &mut f,
            p.start * 512,
            p.sectors * 512,
            &dir.join("ext4_shrink_reloc_32m.img"),
        )?;
        println!(
            "generated gpt_ext4_shrink_reloc.img + ext4_shrink_reloc_32m.img (relocated {} B)",
            a.relocation_bytes
        );
    }

    // 6. ext4 多块组 flex_bg 收缩裁组（200 MiB 双组 -> 64 MiB 单组）
    {
        let disk_bytes = 204 * 1024 * 1024u64;
        let init_secs = (200 * 1024 * 1024u64) / 512;
        let shrink_secs = (64 * 1024 * 1024u64) / 512;
        let mut f = make_image(&dir.join("gpt_ext4_drop_group.img"), disk_bytes)?;
        let mut d = Disk::new(disk_bytes, 512, Scheme::Gpt)?;
        let n = d.add(2048, init_secs, LINUX, "ext4dropg")?;
        d.format(&mut f, n, "ext4", "EXT4_DROPG", |_, _| true)?;
        d.save(&mut f)?;

        let payload: Vec<u8> = (0..(256 * 1024 + 13)).map(|i| ((i * 37 + 3) & 0xFF) as u8).collect();
        d.write_file(
            &mut f,
            n,
            "/keep_dropg.bin",
            &mut std::io::Cursor::new(&payload),
            payload.len() as u64,
            |_, _| true,
        )?;
        let a = d.assess_resize(&mut f, n, shrink_secs)?;
        assert!(a.feasible, "ext4 裁组收缩评估失败: {:?}", a.blockers);
        d.resize(&mut f, n, shrink_secs, |_, _| true)?;
        d.save(&mut f)?;
        let p = d.partition(n)?;
        extract_slice(
            &mut f,
            p.start * 512,
            p.sectors * 512,
            &dir.join("ext4_drop_group_64m.img"),
        )?;
        println!("generated gpt_ext4_drop_group.img + ext4_drop_group_64m.img");
    }

    // 7. ext2 & ext3 扩容再收缩双通验证（32 MiB -> 160 MiB -> 64 MiB）
    for fs in ["ext2", "ext3"] {
        let disk_bytes = 164 * 1024 * 1024u64;
        let init_secs = (32 * 1024 * 1024u64) / 512;
        let grow_secs = (160 * 1024 * 1024u64) / 512;
        let shrink_secs = (64 * 1024 * 1024u64) / 512;
        let mut f = make_image(&dir.join(format!("gpt_{fs}_resize.img")), disk_bytes)?;
        let mut d = Disk::new(disk_bytes, 512, Scheme::Gpt)?;
        let n = d.add(2048, init_secs, LINUX, fs)?;
        d.format(&mut f, n, fs, &format!("{}_RSZ", fs.to_uppercase()), |_, _| true)?;
        d.save(&mut f)?;

        let payload: Vec<u8> = (0..(256 * 1024 + 13)).map(|i| ((i * 37 + 3) & 0xFF) as u8).collect();
        d.write_file(
            &mut f,
            n,
            "/keep.bin",
            &mut std::io::Cursor::new(&payload),
            payload.len() as u64,
            |_, _| true,
        )?;
        d.resize(&mut f, n, grow_secs, |_, _| true)?;
        d.save(&mut f)?;
        let p_grow = d.partition(n)?;
        extract_slice(
            &mut f,
            p_grow.start * 512,
            p_grow.sectors * 512,
            &dir.join(format!("{fs}_grow_160m.img")),
        )?;
        d.resize(&mut f, n, shrink_secs, |_, _| true)?;
        d.save(&mut f)?;
        let p_shrink = d.partition(n)?;
        extract_slice(
            &mut f,
            p_shrink.start * 512,
            p_shrink.sectors * 512,
            &dir.join(format!("{fs}_shrink_64m.img")),
        )?;
        println!("generated {fs}_grow_160m.img + {fs}_shrink_64m.img");
    }

    Ok(())
}
