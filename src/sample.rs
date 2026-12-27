//! The built-in sample is generated from scratch. No real device content is included.
use crate::{flow::*, vault};
use anyhow::Result;
use std::{
    fs::File,
    io::{Cursor, Write},
    path::Path,
};
pub const LEN: u64 = 256 << 20;
pub const TEXT: &str = "欢迎使用盘序。\r\n\r\n这是一份可以重复生成的练习镜像，所有文件均为示例。\r\n在第一个分区打开文件列表，预览文本或插画。\r\n第二个分区有一份已删除的记录，可通过扫描尝试导出。\r\n把结果另存为新镜像，可随时回到原始状态。\r\n";
pub const LOST: &str =
    "STRATA RECOVERY • 2026\r\n这段文字来自示例卷的一条已删除记录。\r\n校验标记 5BD9-071E-87AF\r\n";
pub fn landscape() -> Result<Vec<u8>> {
    use image::{ImageFormat, Rgb, RgbImage};
    let mut img = RgbImage::new(880, 500);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let u = x as f32 / 880.;
        let v = y as f32 / 500.;
        let grad = |a: [u8; 3], b: [u8; 3], f: f32| -> Rgb<u8> {
            Rgb(std::array::from_fn(|i| {
                ((1. - f) * a[i] as f32 + f * b[i] as f32) as u8
            }))
        };
        *p = grad([124, 181, 241], [252, 233, 195], (v * 1.6).min(1.));
        let sun = (((u - 0.69) * 1.76).powi(2) + (v - 0.3).powi(2)).sqrt();
        if sun < 0.135 {
            *p = Rgb([255, 251, 215])
        }
        for (i, (c, b)) in [
            ([115, 153, 211], 0.40),
            ([81, 130, 197], 0.48),
            ([44, 88, 158], 0.57),
            ([25, 59, 126], 0.67),
        ]
        .iter()
        .enumerate()
        {
            let t = i as f32;
            let h = b
                + (u * 9. + t * 1.4).sin() * 0.068
                + (u * 16. + t * 1.2).sin() * 0.023
                + (u * 83. + t).sin() * 0.009
                + (u * 189.).sin() * 0.005;
            if v > h && v < 0.71 {
                *p = Rgb(*c)
            }
        }
        if v >= 0.71 {
            *p = grad([104, 178, 222], [49, 87, 155], (v - 0.71) * 3.4);
            if (u - 0.69 + (v * 860.).sin() * 0.024).abs() < 0.025 + (v - 0.70) * 0.22
                && (900. * v + u * 6.).cos() > 0.3
            {
                *p = Rgb([252, 223, 177])
            }
        }
        if v > 0.94 - 0.17 * (u * 6. + 1.3).cos() {
            *p = Rgb([17, 48, 89])
        }
    }
    let mut cur = Cursor::new(vec![]);
    img.write_to(&mut cur, ImageFormat::Png)?;
    Ok(cur.into_inner())
}
pub fn pdf() -> Vec<u8> {
    use std::fmt::Write as _;
    let mut s = String::from("%PDF-1.4\n");
    let mut offsets = vec![];
    let stream = "0.08 0.19 0.34 rg 0 0 440 256 re f 0.18 0.82 0.70 rg 32 189 66 6 re f 1 1 1 rg BT /F1 34 Tf 30 126 Td (Strata  /  Field notes) Tj ET BT /F1 15 Tf 32 82 Td (A small file from a sample disk.) Tj ET";
    for (i,body) in ["<< /Type /Catalog /Pages 2 0 R >>","<< /Type /Pages /Kids [3 0 R] /Count 1 >>","<< /Type /Page /Parent 2 0 R /MediaBox [0 0 440 256] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>","<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",&format!("<< /Length {} >>\nstream\n{stream}\nendstream",stream.len())].into_iter().enumerate(){
        offsets.push(s.len());let _=writeln!(s,"{} 0 obj\n{body}\nendobj",i+1);
    }
    let start = s.len();
    s += "xref\n0 6\n0000000000 65535 f \n";
    for o in offsets {
        let _ = writeln!(s, "{o:010} 00000 n ");
    }
    let _ = writeln!(
        s,
        "trailer\n<< /Root 1 0 R /Size 6 >>\nstartxref\n{start}\n%%EOF"
    );
    s.into_bytes()
}
pub fn build(w: &mut File, m: &Meter) -> Result<()> {
    use layout::{Disk, Scheme};
    w.set_len(LEN)?;
    let mut d = Disk::new(LEN, 512, Scheme::Gpt)?;
    let mut at = 2048;
    for (name, mib) in [("项目文档", 92), ("现场记录", 68), ("数据归档", 60)] {
        d.add(at, mib * 2048, "", name)?;
        at += mib * 2048
    }
    d.save(w)?;
    for (i, fs, label) in [
        (1, "FAT16", "WORK"),
        (2, "NTFS", "NOTES"),
        (3, "exFAT", "ARCHIVE"),
    ] {
        m.begin(format!("创建示例卷 {label}"), 0, true);
        d.format(w, i, fs, label, |a, b| m.progress(a, b))?;
    }
    d.save(w)?;
    let put = |w: &mut File, i, name: &str, data: &[u8]| -> Result<()> {
        d.write_file(
            w,
            i,
            name,
            &mut Cursor::new(data),
            data.len() as u64,
            |a, b| m.progress(a, b),
        )?;
        Ok(())
    };
    d.mkdir(w, 1, "/旅行计划")?;
    d.mkdir(w, 1, "/项目资料")?;
    put(w, 1, "/开始阅读.txt", TEXT.as_bytes())?;
    put(w, 1, "/旅行计划/山间日落.png", &landscape()?)?;
    put(
        w,
        1,
        "/旅行计划/行程.csv",
        "日期,安排,备注\r\n06-03,徒步,带水\r\n06-04,看日落,带相机\r\n".as_bytes(),
    )?;
    put(
        w,
        1,
        "/项目资料/数据清单.txt",
        "类型   记录数\nJPEG   24\nPNG    12\nRAW    33\n".as_bytes(),
    )?;
    put(w, 1, "/现场手册.pdf", &pdf())?;
    put(w, 2, "/保留记录.txt", TEXT.as_bytes())?;
    put(w, 2, "/找回我.txt", LOST.as_bytes())?;
    d.delete(w, 2, "/找回我.txt")?;
    put(
        w,
        3,
        "/归档说明.txt",
        "样本归档 · 这是一个 exFAT 分区。".as_bytes(),
    )?;
    let mut zip = zip::ZipWriter::new(Cursor::new(vec![]));
    zip.start_file("Notes.txt", zip::write::SimpleFileOptions::default())?;
    zip.write_all(TEXT.as_bytes())?;
    put(w, 3, "/资料.zip", &zip.finish()?.into_inner())?;
    d.save(w)?;
    w.sync_all()?;
    m.check()
}
pub fn create(path: &Path, compressed: bool, m: &Meter) -> Result<()> {
    if compressed {
        new_file(path, |out| {
            let mut raw = tempfile::tempfile_in(path.parent().unwrap_or(Path::new(".")))?;
            build(&mut raw, m)?;
            vault::write(&mut raw, 0, LEN, 512, None, out, m)?;
            Ok(())
        })
    } else {
        new_file(path, |out| build(out, m))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        browse::Listing,
        edit::{self, Edit},
        media::Media,
        preview::Display,
    };
    #[test]
    fn documents() {
        let v = pdf();
        let p =
            crate::preview::preview("intro.pdf".into(), String::new(), v.clone(), v.len() as u64);
        assert!(matches!(p.display, Display::Image { .. }));
        let v = landscape().unwrap();
        let p =
            crate::preview::preview("view.png".into(), String::new(), v.clone(), v.len() as u64);
        assert!(matches!(p.display, Display::Image { .. }));
    }
    #[test]
    fn end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("示例.sdi");
        let m = Meter::default();
        create(&p, true, &m).unwrap();
        let media = Media::image(&p, None, None, &m).unwrap();
        assert_eq!(media.areas.len(), 3);
        assert!(media.table.as_ref().unwrap().backup_valid);
        let mut all = vec![];
        for i in 0..3 {
            let listing =
                Listing::scan(&media, media.range(Some(i)).unwrap(), true, false, 5000, &m)
                    .unwrap();
            for item in listing.rows.iter() {
                all.push((item.name.clone(), item.deleted));
                if item.name == "找回我.txt" && item.deleted {
                    let out = dir.path().join("已恢复.txt");
                    item.export(&media, &out, &m).unwrap();
                    assert_eq!(std::fs::read_to_string(out).unwrap(), LOST);
                }
            }
        }
        assert!(all.iter().any(|i| i.0 == "山间日落.png"));
        assert!(all.contains(&("找回我.txt".into(), true)), "{all:?}");
        let new = dir.path().join("副本.img");
        edit::apply(
            &media,
            &new,
            &[
                Edit::Label(1, "ARCH".into()),
                Edit::MkDir(1, "/作业".into()),
            ],
            &m,
        )
        .unwrap();
        let new = Media::image(&new, None, None, &m).unwrap();
        assert_eq!(new.areas[0].label, "ARCH");
        assert_eq!(media.areas[0].label, "WORK");
        let dst = dir.path().join("rollback.img");
        assert!(edit::apply(&media, &dst, &[Edit::Remove(999)], &m).is_err());
        assert!(!dst.exists());
    }
}
