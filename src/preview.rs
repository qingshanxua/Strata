//! In-memory previews. Never open links, macros or executables supplied by a volume.
use anyhow::{Result, ensure};
use image::{ImageReader, Limits};
use quick_xml::{Reader, events::Event};
use std::io::{Cursor, Read};
use windows::{
    Data::Pdf::*,
    Storage::Streams::*,
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
};

pub enum Display {
    Sheet(crate::office::Book),
    Image {
        rgba: Vec<u8>,
        width: usize,
        height: usize,
        caption: String,
    },
    Text(String),
    Binary,
}
#[derive(Clone)]
pub struct Pages {
    file: std::sync::Arc<Vec<u8>>,
    pub count: u32,
    pub current: u32,
}
impl Pages {
    pub fn render(&self, index: u32) -> Result<Display> {
        ensure!(index < self.count, "页码超出范围");
        Ok(pdf(&self.file, index)?.0)
    }
}
pub struct Preview {
    pub clip: Option<crate::av::Clip>,
    pub pages: Option<Pages>,
    pub title: String,
    pub details: String,
    pub data: Vec<u8>,
    pub display: Display,
    pub size: u64,
}
fn bitmap(bytes: &[u8], caption: &str) -> Result<Display> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(12000);
    limits.max_image_height = Some(12000);
    limits.max_alloc = Some(144 << 20);
    let mut r = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    r.limits(limits);
    let d = r.decode()?;
    let caption = format!("{} × {}  {}", d.width(), d.height(), caption);
    let rgba = if d.width() > 1200 || d.height() > 940 {
        d.thumbnail(1200, 940).to_rgba8()
    } else {
        d.to_rgba8()
    };
    Ok(Display::Image {
        width: rgba.width() as usize,
        height: rgba.height() as usize,
        rgba: rgba.into_raw(),
        caption,
    })
}
struct Apt;
impl Drop for Apt {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}
fn byte_stream(bytes: &[u8]) -> Result<InMemoryRandomAccessStream> {
    let input = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&input.GetOutputStreamAt(0)?)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    writer.FlushAsync()?.join()?;
    writer.DetachStream()?;
    input.Seek(0)?;
    Ok(input)
}
fn extra_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"II\xbc\x01") {
        return Some("JPEG XR");
    }
    if bytes.len() >= 16 && &bytes[4..8] == b"ftyp" {
        return match &bytes[8..12] {
            b"heic" | b"heix" | b"mif1" => Some("HEIF"),
            b"avif" | b"avis" => Some("AVIF"),
            _ => None,
        };
    }
    None
}
fn native_bitmap(bytes: &[u8], label: &str) -> Result<Display> {
    use windows::Graphics::Imaging::*;
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _guard = Apt;
    let input = byte_stream(bytes)?;
    let id = if label == "JPEG XR" {
        BitmapDecoder::JpegXRDecoderId()?
    } else {
        BitmapDecoder::HeifDecoderId()?
    };
    let image = BitmapDecoder::CreateWithIdAsync(id, &input)?.join()?;
    let w = image.PixelWidth()?;
    let h = image.PixelHeight()?;
    ensure!(
        (1..=12000).contains(&w)
            && (1..=12000).contains(&h)
            && u64::from(w) * u64::from(h) <= 36_000_000,
        "预览图像尺寸超限"
    );
    let scale = (1200. / f64::from(w)).min(940. / f64::from(h)).min(1.);
    let width = (f64::from(w) * scale).round().max(1.) as usize;
    let height = (f64::from(h) * scale).round().max(1.) as usize;
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(width as u32)?;
    transform.SetScaledHeight(height as u32)?;
    let data = image
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()?
        .DetachPixelData()?;
    ensure!(data.len() == width * height * 4, "页面像素数不一致");
    Ok(Display::Image {
        rgba: data.to_vec(),
        width,
        height,
        caption: format!("{w} × {h}   {label}"),
    })
}
fn pdf(bytes: &[u8], index: u32) -> Result<(Display, u32)> {
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _guard = Apt;
    let input = byte_stream(bytes)?;
    let doc = PdfDocument::LoadFromStreamAsync(&input)?.join()?;
    let count = doc.PageCount()?;
    ensure!(count > 0 && index < count, "PDF 页码无效");
    let page = doc.GetPage(index)?;
    let output = InMemoryRandomAccessStream::new()?;
    let opts = PdfPageRenderOptions::new()?;
    let s = page.Size()?;
    ensure!(s.Width > 0.0 && s.Height > 0.0, "PDF 页面无效");
    let scale = 1400. / s.Width.max(s.Height);
    opts.SetDestinationWidth((s.Width * scale).max(1.) as u32)?;
    opts.SetDestinationHeight((s.Height * scale).max(1.) as u32)?;
    page.RenderWithOptionsToStreamAsync(&output, &opts)?
        .join()?;
    page.Close()?;
    let n = output.Size()?;
    ensure!(n <= 20 << 20, "页面过大");
    let mut data = vec![0; n as usize];
    let r = DataReader::CreateDataReader(&output.GetInputStreamAt(0)?)?;
    r.LoadAsync(n as u32)?.join()?;
    r.ReadBytes(&mut data)?;
    Ok((
        bitmap(&data, &format!("PDF · 第 {} 页 / 共 {count} 页", index + 1))?,
        count,
    ))
}
fn xml(data: &[u8]) -> String {
    let mut r = Reader::from_reader(data);
    r.config_mut().trim_text(false);
    let mut s = String::new();
    while s.len() < 90000 {
        match r.read_event() {
            Ok(Event::Text(e)) => {
                if let Ok(v) = e.decode() {
                    s.push_str(&v)
                }
            }
            Ok(Event::End(e)) => {
                if matches!(e.local_name().as_ref(), b"p" | b"row" | b"si" | b"tr") {
                    s.push('\n')
                } else if matches!(e.local_name().as_ref(), b"c" | b"tc") {
                    s.push('\t')
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Ok(n) = e.decode() {
                    s.push_str(match n.as_ref() {
                        "amp" => "&",
                        "lt" => "<",
                        "gt" => ">",
                        "quot" => "\"",
                        "apos" => "'",
                        "nbsp" => " ",
                        _ => "",
                    })
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    s
}
fn archive(v: &[u8]) -> Result<Display> {
    let mut z = zip::ZipArchive::new(Cursor::new(v))?;
    ensure!(z.len() < 100000, "归档条目过多");
    if let Some(v) = crate::office::open(&mut z) {
        return Ok(v);
    }
    let mut text = String::new();
    let mut found = false;
    for item in ["content.xml"] {
        if let Ok(file) = z.by_name(item) {
            let mut b = vec![];
            file.take(3 << 20).read_to_end(&mut b)?;
            text.push_str(&xml(&b));
            text.push('\n');
            found = true;
            if text.len() > 64000 {
                break;
            }
        }
    }
    if !found || text.trim().is_empty() {
        text = format!("压缩包 • {} 项\n\n", z.len());
        for n in z.file_names().take(500) {
            text.push_str(n);
            text.push('\n');
            if text.len() > 65536 {
                break;
            }
        }
    }
    Ok(Display::Text(text))
}
fn text_or_hex(data: &[u8]) -> Display {
    let data = &data[..data.len().min(64 << 10)];
    if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
        let rev = data[0] == 0xfe;
        let words = data[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|s| {
                if rev {
                    u16::from_be_bytes([s[0], s[1]])
                } else {
                    u16::from_le_bytes([s[0], s[1]])
                }
            })
            .collect::<Vec<_>>();
        return Display::Text(String::from_utf16_lossy(&words));
    }
    if data
        .iter()
        .filter(|&&c| c < 32 && !matches!(c, 9 | 10 | 13))
        .count()
        > data.len() / 100
    {
        return Display::Binary;
    }
    if let Ok(s) = std::str::from_utf8(data) {
        return Display::Text(s.trim_start_matches('\u{feff}').into());
    }
    let (s, _, errors) = encoding_rs::GBK.decode(data);
    if !errors {
        Display::Text(s.into_owned())
    } else {
        Display::Binary
    }
}
fn embedded_raw_jpeg(bytes: &[u8]) -> Option<(&[u8], &'static str)> {
    let raw_kind = if bytes.starts_with(b"FUJIFILMCCD-RAW") {
        Some("Fujifilm RAF")
    } else if bytes.len() >= 12 && &bytes[4..12] == b"ftypcrx " {
        Some("Canon CR3")
    } else if bytes.starts_with(b"II\x2a\0") && bytes.len() >= 12 && &bytes[8..10] == b"CR" {
        Some("Canon CR2")
    } else if bytes.starts_with(b"IIRO") || bytes.starts_with(b"IIRS") {
        Some("Olympus ORF")
    } else if bytes.starts_with(b"IIU\0") {
        Some("Panasonic RW2")
    } else if bytes.starts_with(b"II\x2a\0") || bytes.starts_with(b"MM\0\x2a") {
        Some("RAW / TIFF")
    } else {
        None
    }?;
    // 在前 8 MiB 内查找较大的有效内嵌 JPEG 预览流（SOI FF D8 FF .. EOI FF D9）
    let scan_end = bytes.len().min(8 << 20);
    let mut best: Option<&[u8]> = None;
    let mut pos = 12usize;
    let mut tries = 0usize;
    while pos + 16 < scan_end && tries < 24 {
        let Some(rel) = memchr::memmem::find(&bytes[pos..scan_end], b"\xff\xd8\xff") else {
            break;
        };
        let start = pos + rel;
        tries += 1;
        if matches!(bytes.get(start + 3), Some(0xe0..=0xef | 0xdb | 0xc0 | 0xc4)) {
            let max_end = (start + (4 << 20)).min(scan_end);
            if let Some(eoi_rel) = memchr::memmem::rfind(&bytes[start + 4..max_end], b"\xff\xd9") {
                let candidate = &bytes[start..start + 4 + eoi_rel + 2];
                if candidate.len() >= 256
                    && best.is_none_or(|prev| candidate.len() > prev.len())
                {
                    best = Some(candidate);
                }
            }
        }
        pos = start + 3;
    }
    best.map(|j| (j, raw_kind))
}
fn sqlite_summary(bytes: &[u8]) -> Option<Display> {
    if bytes.len() < 100 || !bytes.starts_with(b"SQLite format 3\0") {
        return None;
    }
    let raw_page = u16::from_be_bytes([bytes[16], bytes[17]]);
    let page_size = if raw_page == 1 { 65536u64 } else { raw_page as u64 };
    if page_size < 512 || !page_size.is_power_of_two() {
        return None;
    }
    let pages = u32::from_be_bytes(bytes[28..32].try_into().ok()?) as u64;
    let freelist = u32::from_be_bytes(bytes[36..40].try_into().ok()?);
    let schema_cookie = u32::from_be_bytes(bytes[40..44].try_into().ok()?);
    let enc = match u32::from_be_bytes(bytes[56..60].try_into().ok()?) {
        1 => "UTF-8",
        2 => "UTF-16le",
        3 => "UTF-16be",
        _ => "未知",
    };
    let mut out = format!(
        "SQLite 3 数据库结构摘要\n\n页大小：{} B\n总页数：{} 页（估算库大小 {} B）\n空闲页：{} 页\n文本编码：{}\nSchema 版本：{}\n",
        page_size,
        pages,
        page_size.saturating_mul(pages),
        freelist,
        enc,
        schema_cookie
    );
    let scan = &bytes[..bytes.len().min(64 << 10)];
    let mut schemas = Vec::new();
    let mut cur = 0usize;
    while cur < scan.len() && schemas.len() < 40 {
        let Some(rel) = memchr::memmem::find(&scan[cur..], b"CREATE ") else {
            break;
        };
        let st = cur + rel;
        let tail = &scan[st..scan.len().min(st + 512)];
        let len = tail
            .iter()
            .take_while(|&&b| b >= 0x20 && b < 0x7f || matches!(b, b'\n' | b'\r' | b'\t') || b >= 0x80)
            .count();
        if len >= 12
            && let Ok(sql) = std::str::from_utf8(&tail[..len])
            && (sql.starts_with("CREATE TABLE")
                || sql.starts_with("CREATE INDEX")
                || sql.starts_with("CREATE VIEW")
                || sql.starts_with("CREATE UNIQUE"))
        {
            schemas.push(sql.trim().to_owned());
        }
        cur = st + 7;
    }
    if !schemas.is_empty() {
        out.push_str("\n检测到的表/索引定义：\n");
        for (i, s) in schemas.iter().enumerate() {
            out.push_str(&format!("{:02}. {}\n", i + 1, s));
        }
    }
    Some(Display::Text(out))
}
fn tar_summary(bytes: &[u8]) -> Option<Display> {
    if bytes.len() < 512 || bytes.get(257..262) != Some(b"ustar") {
        return None;
    }
    let mut off = 0usize;
    let mut entries = Vec::new();
    while off + 512 <= bytes.len() && entries.len() < 500 {
        let hdr = &bytes[off..off + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        if hdr.get(257..262) != Some(b"ustar") {
            break;
        }
        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&hdr[..name_end]).into_owned();
        let size_raw = std::str::from_utf8(&hdr[124..136])
            .ok()?
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let fsize = u64::from_str_radix(size_raw, 8).unwrap_or(0);
        entries.push(format!("{name}    ({fsize} B)"));
        let blocks = fsize.div_ceil(512) as usize;
        off = off.checked_add(512 + blocks.checked_mul(512)?)?;
    }
    if entries.is_empty() {
        return None;
    }
    let mut out = format!("TAR 归档 • {} 项\n\n", entries.len());
    for line in entries {
        out.push_str(&line);
        out.push('\n');
    }
    Some(Display::Text(out))
}
/// Render only passive media. Never use a file association or read linked content.
pub(crate) fn cover(data: &[u8]) -> Result<image::RgbaImage> {
    let view = if data.starts_with(b"%PDF-") {
        pdf(data, 0)?.0
    } else if let Some(label) = extra_image(data) {
        native_bitmap(data, label)?
    } else if image::guess_format(data).is_ok() {
        bitmap(data, "")
            .or_else(|e| {
                if let Some((jpeg, raw_label)) = embedded_raw_jpeg(data) {
                    bitmap(jpeg, raw_label)
                } else {
                    Err(e)
                }
            })?
    } else if let Some((jpeg, raw_label)) = embedded_raw_jpeg(data) {
        bitmap(jpeg, raw_label)?
    } else if let Some(mime) = crate::av::detect(data).filter(|x| x.starts_with("video/")) {
        let (picture, _, video) = crate::av::decode(data, mime)?;
        ensure!(video, "没有视频帧");
        picture
    } else {
        anyhow::bail!("当前格式没有缩略图")
    };
    let Display::Image {
        width,
        height,
        rgba,
        ..
    } = view
    else {
        anyhow::bail!("没有图像")
    };
    let pix = image::RgbaImage::from_raw(width as u32, height as u32, rgba)
        .ok_or_else(|| anyhow::anyhow!("图像数据长度异常"))?;
    Ok(image::DynamicImage::ImageRgba8(pix)
        .thumbnail(300, 184)
        .into_rgba8())
}
pub fn preview(title: String, details: String, mut data: Vec<u8>, size: u64) -> Preview {
    let mut pages = None;
    let mut clip = None;
    let display = if data.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        crate::carve::structured::ole_summary(&data)
            .map(|(kind, list)| crate::office::legacy(&data, kind).unwrap_or(Display::Text(list)))
            .unwrap_or(Display::Binary)
    } else if data.starts_with(b"PK\x03\x04") {
        archive(&data).unwrap_or(Display::Binary)
    } else if data.starts_with(b"%PDF-") {
        if let Ok((visible, count)) = pdf(&data, 0) {
            if count > 1 {
                let header = data[..data.len().min(64 << 10)].to_vec();
                pages = Some(Pages {
                    file: std::sync::Arc::new(std::mem::replace(&mut data, header)),
                    count,
                    current: 0,
                });
            }
            visible
        } else {
            Display::Binary
        }
    } else if let Some(label) = extra_image(&data) {
        native_bitmap(&data, label).unwrap_or(Display::Binary)
    } else if data.starts_with(b"SQLite format 3\0") {
        sqlite_summary(&data).unwrap_or(Display::Binary)
    } else if data.len() >= 512 && data.get(257..262) == Some(b"ustar") {
        tar_summary(&data).unwrap_or(Display::Binary)
    } else if image::guess_format(&data).is_ok() {
        bitmap(&data, "")
            .or_else(|_| {
                embedded_raw_jpeg(&data)
                    .ok_or_else(|| anyhow::anyhow!("no embedded preview"))
                    .and_then(|(jpeg, raw_label)| bitmap(jpeg, &format!("{raw_label} 内嵌预览")))
            })
            .unwrap_or(Display::Binary)
    } else if let Some((jpeg, raw_label)) = embedded_raw_jpeg(&data) {
        bitmap(jpeg, &format!("{raw_label} 内嵌预览")).unwrap_or(Display::Binary)
    } else if data.len() as u64 == size
        && let Some(mime) = crate::av::detect(&data)
    {
        if let Ok((visible, duration, video)) = crate::av::decode(&data, mime) {
            let header = data[..data.len().min(64 << 10)].to_vec();
            clip = Some(crate::av::Clip {
                data: std::sync::Arc::new(std::mem::replace(&mut data, header)),
                mime,
                duration,
                video,
            });
            visible
        } else {
            Display::Binary
        }
    } else {
        let raw = text_or_hex(&data);
        match &raw {
            Display::Text(s) if title.to_ascii_lowercase().ends_with(".csv") => {
                crate::office::delimited(s, ',').unwrap_or(raw)
            }
            Display::Text(s) if title.to_ascii_lowercase().ends_with(".tsv") => {
                crate::office::delimited(s, '\t').unwrap_or(raw)
            }
            _ => raw,
        }
    };
    data.truncate(64 << 10);
    Preview {
        title,
        details,
        data,
        display,
        size,
        pages,
        clip,
    }
}
pub fn lines(data: &[u8], at: u64) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for (i, ch) in data.chunks(16).enumerate() {
        let _ = write!(s, "{:010X}   ", at + i as u64 * 16);
        for j in 0..16 {
            if j == 8 {
                s.push(' ')
            }
            if let Some(b) = ch.get(j) {
                let _ = write!(s, "{b:02X} ");
            } else {
                s.push_str("   ")
            }
        }
        s.push_str("  ");
        for &c in ch {
            s.push(if (32..127).contains(&c) {
                c as char
            } else {
                '.'
            })
        }
        s.push('\n')
    }
    s
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jpeg_xr_winrt_roundtrip() -> Result<()> {
        use windows::Graphics::Imaging::*;
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        let _apt = Apt;
        let stream = InMemoryRandomAccessStream::new()?;
        let enc = BitmapEncoder::CreateAsync(BitmapEncoder::JpegXREncoderId()?, &stream)?.join()?;
        let rgba = [232, 48, 42, 255u8].repeat(96 * 64);
        enc.SetPixelData(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Ignore,
            96,
            64,
            96.,
            96.,
            &rgba,
        )?;
        enc.FlushAsync()?.join()?;
        let n = stream.Size()? as usize;
        ensure!(n > 0 && n < 1 << 20, "JPEG XR test size");
        let mut buf = vec![0; n];
        let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
        reader.LoadAsync(n as u32)?.join()?;
        reader.ReadBytes(&mut buf)?;
        assert_eq!(extra_image(&buf), Some("JPEG XR"));
        let Display::Image {
            rgba,
            width,
            height,
            ..
        } = native_bitmap(&buf, "JPEG XR")?
        else {
            panic!("JPEG XR rendering")
        };
        assert_eq!((width, height), (96, 64));
        assert!(rgba[0] > 200 && rgba[1] < 90 && rgba[2] < 90 && rgba[3] == 255);
        Ok(())
    }
    #[test]
    fn docx() {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(Cursor::new(vec![]));
        w.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        w.write_all("<w:p><w:t>盘序 &amp; 预览</w:t></w:p>".as_bytes())
            .unwrap();
        let b = w.finish().unwrap().into_inner();
        assert!(matches!(archive(&b).unwrap(),Display::Text(s) if s.contains("盘序 & 预览")));
    }
    #[test]
    fn binary() {
        assert!(matches!(text_or_hex(&[0, 1, 0, 2]), Display::Binary));
        assert!(matches!(text_or_hex("盘序".as_bytes()), Display::Text(_)));
        assert!(lines(b"ab", 1024).contains("61 62"));
    }
    #[test]
    fn sqlite_and_raw_preview() {
        let mut db = vec![0u8; 4096];
        db[..16].copy_from_slice(b"SQLite format 3\0");
        db[16..18].copy_from_slice(&4096u16.to_be_bytes());
        db[28..32].copy_from_slice(&2u32.to_be_bytes());
        db[56..60].copy_from_slice(&1u32.to_be_bytes());
        let sql = b"CREATE TABLE notes(id INTEGER PRIMARY KEY, body TEXT)";
        db[200..200 + sql.len()].copy_from_slice(sql);
        let p = preview("demo.sqlite".into(), String::new(), db.clone(), db.len() as u64);
        match p.display {
            Display::Text(t) => {
                assert!(t.contains("页大小：4096 B"));
                assert!(t.contains("CREATE TABLE notes"));
            }
            _ => panic!("expected sqlite text summary"),
        }
        // 构造含嵌入 JPEG 的合成 RAF RAW 样本
        let img = image::RgbaImage::from_pixel(32, 24, image::Rgba([40, 180, 120, 255]));
        let mut jpg = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .to_rgb8()
            .write_to(&mut jpg, image::ImageFormat::Jpeg)
            .unwrap();
        let mut raf = b"FUJIFILMCCD-RAW 0201".to_vec();
        raf.resize(64, 0);
        raf.extend_from_slice(&jpg.into_inner());
        let p2 = preview("shot.raf".into(), String::new(), raf.clone(), raf.len() as u64);
        assert!(matches!(
            p2.display,
            Display::Image { width: 32, height: 24, .. }
        ));
    }
}
