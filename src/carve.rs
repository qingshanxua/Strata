//! Bounded, signature-based recovery across 108 structured formats with
//! integrity pre-verification, multi-source deduplication and smart naming.
mod archive;
mod audio;
mod compress;
mod database;
pub mod dedup;
mod flac;
mod media_ext;
mod photo;
pub(crate) mod structured;

pub use dedup::{
    EntryOrigin, MergeOptions, MergeStats, MergedEntry, MergedRecovery, Verification,
    merge_sources, suggest_name, verify_hit,
};

use crate::{flow::*, scan::Span};
use aho_corasick::AhoCorasick;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::Ordering,
};

const SIGS: &[(&str, &[u8], usize)] = &[
    // Image & Camera RAW (TIFF container carries tif/cr2/nef/arw/dng/pef)
    ("tif", b"II\x2a\0", 0),
    ("tif", b"MM\0\x2a", 0),
    ("orf", b"IIRO\x08\0\0\0", 0),
    ("orf", b"IIRS\x08\0\0\0", 0),
    ("rw2", b"II\x55\0", 0),
    ("raf", b"FUJIFILMCCD-RAW ", 0),
    ("png", b"\x89PNG\r\n\x1a\n", 0),
    ("jpg", b"\xff\xd8\xff", 0),
    ("gif", b"GIF87a", 0),
    ("gif", b"GIF89a", 0),
    ("bmp", b"BM", 0),
    ("psd", b"8BPS\0\x01", 0),
    ("psb", b"8BPS\0\x02", 0),
    ("jp2", b"\0\0\0\x0cjP  \r\n\x87\n", 0),
    ("jxl", b"\0\0\0\x0cJXL \r\n\x87\n", 0),
    ("svg", b"<svg ", 0),
    ("svg", b"<svg\n", 0),
    ("svg", b"<svg\r", 0),
    ("eps", b"%!PS-Adobe-", 0),
    // Office, Documents, Database, Email, CAD & 3D
    ("ole", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1", 1),
    ("pdf", b"%PDF-", 1),
    ("zip", b"PK\x03\x04", 1),
    ("rtf", b"{\\rtf", 1),
    ("sqlite", b"SQLite format 3\0", 1),
    ("xml", b"<?xml version=", 1),
    ("mdb", b"\0\x01\0\0Standard Jet DB\0", 1),
    ("accdb", b"\0\x01\0\0Standard ACE DB\0", 1),
    ("pst", b"!BDN", 1),
    ("parquet", b"PAR1", 1),
    ("ldb", b"\x57\xfb\x80\x8b\x24\x75\x47\xdb", 1),
    ("ldb_rocks", b"\xf7\xcf\xf4\x85\xb7\x41\xe2\x88", 1),
    ("eml", b"Return-Path: ", 1),
    ("eml", b"Delivered-To: ", 1),
    ("eml", b"MIME-Version: ", 1),
    ("eml", b"From: ", 1),
    ("mbox", b"From ", 1),
    ("dwg", b"AC1012", 1),
    ("dwg", b"AC1014", 1),
    ("dwg", b"AC1015", 1),
    ("dwg", b"AC1018", 1),
    ("dwg", b"AC1021", 1),
    ("dwg", b"AC1024", 1),
    ("dwg", b"AC1027", 1),
    ("dwg", b"AC1032", 1),
    ("dxf", b"0\r\nSECTION\r\n", 1),
    ("dxf", b"0\nSECTION\n", 1),
    ("dxf", b"  0\r\nSECTION\r\n", 1),
    ("dxf", b"  0\nSECTION\n", 1),
    ("stl", b"solid ", 1),
    ("blend", b"BLENDER", 1),
    ("step", b"ISO-10303-21;", 1),
    ("mobi", b"BOOKMOBI", 1),
    ("djvu", b"AT&TFORM", 1),
    ("chm", b"ITSF\x03\0\0\0", 1),
    ("chm", b"ITSF\x02\0\0\0", 1),
    ("sfnt", b"\0\x01\0\0", 1),
    ("sfnt", b"OTTO", 1),
    ("woff2", b"wOF2", 1),
    // Audio & Video
    ("mkv", b"\x1a\x45\xdf\xa3", 2),
    ("id3", b"ID3", 2),
    ("mp3", b"\xff\xfb", 2),
    ("mp3", b"\xff\xfa", 2),
    ("mp3", b"\xff\xf3", 2),
    ("mp3", b"\xff\xf2", 2),
    ("mp3", b"\xff\xe3", 2),
    ("mp3", b"\xff\xe2", 2),
    ("aac", b"\xff\xf1", 2),
    ("aac", b"\xff\xf0", 2),
    ("aac", b"\xff\xf9", 2),
    ("aac", b"\xff\xf8", 2),
    ("flac", b"fLaC", 2),
    ("aiff", b"FORM", 2),
    ("riff", b"RIFF", 2),
    ("mp4", b"ftyp", 2),
    ("ogg", b"OggS\0", 2),
    ("flv", b"FLV\x01", 2),
    ("ts", b"\x47\x40\x00", 2),
    (
        "asf",
        b"\x30\x26\xb2\x75\x8e\x66\xcf\x11\xa6\xd9\x00\xaa\x00\x62\xce\x6c",
        2,
    ),
    ("mid", b"MThd\0\0\0\x06", 2),
    ("ape", b"MAC ", 2),
    ("wv", b"wvpk", 2),
    // Compressed, Archives & Disk Images
    ("tar", b"ustar", 3),
    ("rar5", b"Rar!\x1a\x07\x01\x00", 3),
    ("7z", b"7z\xbc\xaf\x27\x1c", 3),
    ("rar", b"Rar!\x1a\x07\0", 3),
    ("gz", b"\x1f\x8b\x08", 3),
    ("xz", b"\xfd7zXZ\0", 3),
    ("bz2", b"BZh", 3),
    ("zst", b"\x28\xb5\x2f\xfd", 3),
    ("lz4", b"\x04\x22\x4d\x18", 3),
    ("cab", b"MSCF\0\0\0\0", 3),
    ("iso", b"\x01CD001\x01\0", 3),
    ("wim", b"MSWIM\0\0\0", 3),
    ("rpm", b"\xed\xab\xee\xdb", 3),
    ("ar", b"!<arch>\n", 3),
    ("cpio", b"070701", 3),
    ("cpio", b"070702", 3),
];

/// Four legacy top-level groups preserved for 100% UI/CLI compatibility.
pub const TYPES: [&str; 4] = [
    "png jpg gif bmp tif webp psd psb heic avif jxl jp2 cr2 cr3 nef arw dng orf rw2 raf pef svg eps ai",
    "doc xls ppt vsd ole docx xlsx pptx docm xlsm pptm xlsb vsdx odt ods odp odg pdf rtf xml sqlite epub mdb accdb dbf pst ost eml mbox parquet ldb dwg dxf stl blend 3mf step mobi azw3 djvu chm ttf otf woff2",
    "mp4 mov 3gp mkv webm m4a avi wav ogg flv mp3 aac flac opus aiff ts m2ts asf wmv wma mid ape wv",
    "zip jar apk 7z rar gz tar xz bz2 zst lz4 cab iso wim rpm deb ar cpio",
];
pub const GROUPS: [&str; 4] = ["照片与图像", "文档与数据库", "音频与视频", "压缩文件"];

/// Fine-grained 7-category taxonomy for modern recovery filters and analytics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FormatCategory {
    Image,
    CameraRaw,
    Document,
    DatabaseMail,
    Engineering,
    ArchiveImage,
    MediaEbook,
}

impl FormatCategory {
    pub const ALL: [Self; 7] = [
        Self::Image,
        Self::CameraRaw,
        Self::Document,
        Self::DatabaseMail,
        Self::Engineering,
        Self::ArchiveImage,
        Self::MediaEbook,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "照片与图像",
            Self::CameraRaw => "相机 RAW",
            Self::Document => "办公与文档",
            Self::DatabaseMail => "数据库与邮件",
            Self::Engineering => "工程 CAD 与 3D",
            Self::ArchiveImage => "压缩与镜像归档",
            Self::MediaEbook => "音视频与电子书",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FormatSpec {
    pub ext: &'static str,
    pub group: usize,
    pub category: FormatCategory,
    pub label: &'static str,
}

macro_rules! spec {
    ($ext:literal, $g:literal, $cat:ident, $lbl:literal) => {
        FormatSpec {
            ext: $ext,
            group: $g,
            category: FormatCategory::$cat,
            label: $lbl,
        }
    };
}

const SPECS: &[FormatSpec] = &[
    // Image (12)
    spec!("png", 0, Image, "PNG 图像"),
    spec!("jpg", 0, Image, "JPEG 图像"),
    spec!("gif", 0, Image, "GIF 动图"),
    spec!("bmp", 0, Image, "BMP 位图"),
    spec!("tif", 0, Image, "TIFF 图像"),
    spec!("webp", 0, Image, "WebP 图像"),
    spec!("psd", 0, Image, "Photoshop PSD"),
    spec!("psb", 0, Engineering, "Photoshop 大型文档 PSB"),
    spec!("heic", 0, Image, "HEIC/HEIF 图像"),
    spec!("avif", 0, Image, "AVIF 图像"),
    spec!("jxl", 0, Image, "JPEG XL 图像"),
    spec!("jp2", 0, Image, "JPEG 2000 图像"),
    // Camera RAW (9)
    spec!("cr2", 0, CameraRaw, "Canon RAW v2"),
    spec!("cr3", 0, CameraRaw, "Canon RAW v3"),
    spec!("nef", 0, CameraRaw, "Nikon RAW"),
    spec!("arw", 0, CameraRaw, "Sony Alpha RAW"),
    spec!("dng", 0, CameraRaw, "Adobe DNG RAW"),
    spec!("orf", 0, CameraRaw, "Olympus RAW"),
    spec!("rw2", 0, CameraRaw, "Panasonic RAW"),
    spec!("raf", 0, CameraRaw, "Fujifilm RAW"),
    spec!("pef", 0, CameraRaw, "Pentax RAW"),
    // Vector/Graphics under group 0 (3)
    spec!("svg", 0, Engineering, "SVG 矢量图"),
    spec!("eps", 0, Engineering, "EPS 矢量图形"),
    spec!("ai", 0, Engineering, "Adobe Illustrator"),
    // Office & Document (21)
    spec!("doc", 1, Document, "Word 97-2003"),
    spec!("xls", 1, Document, "Excel 97-2003"),
    spec!("ppt", 1, Document, "PowerPoint 97-2003"),
    spec!("vsd", 1, Document, "Visio 绘图"),
    spec!("ole", 1, Document, "OLE 复合文档"),
    spec!("docx", 1, Document, "Word 文档"),
    spec!("xlsx", 1, Document, "Excel 工作簿"),
    spec!("pptx", 1, Document, "PowerPoint 演示文稿"),
    spec!("docm", 1, Document, "含宏 Word"),
    spec!("xlsm", 1, Document, "含宏 Excel"),
    spec!("pptm", 1, Document, "含宏 PowerPoint"),
    spec!("xlsb", 1, Document, "Excel 二进制工作簿"),
    spec!("vsdx", 1, Document, "Visio 绘图"),
    spec!("odt", 1, Document, "OpenDocument 文档"),
    spec!("ods", 1, Document, "OpenDocument 表格"),
    spec!("odp", 1, Document, "OpenDocument 演示"),
    spec!("odg", 1, Document, "OpenDocument 绘图"),
    spec!("pdf", 1, Document, "PDF 文档"),
    spec!("rtf", 1, Document, "RTF 富文本"),
    spec!("xml", 1, Document, "XML 文档"),
    spec!("epub", 1, MediaEbook, "EPUB 电子书"),
    // Database & Email (10)
    spec!("sqlite", 1, DatabaseMail, "SQLite 3 数据库"),
    spec!("mdb", 1, DatabaseMail, "Access Jet 数据库"),
    spec!("accdb", 1, DatabaseMail, "Access ACE 数据库"),
    spec!("dbf", 1, DatabaseMail, "dBASE/FoxPro 数据表"),
    spec!("pst", 1, DatabaseMail, "Outlook 邮件库 PST"),
    spec!("ost", 1, DatabaseMail, "Outlook 离线库 OST"),
    spec!("eml", 1, DatabaseMail, "RFC 5322 电子邮件"),
    spec!("mbox", 1, DatabaseMail, "Unix mbox 邮件归档"),
    spec!("parquet", 1, DatabaseMail, "Apache Parquet 列式库"),
    spec!("ldb", 1, DatabaseMail, "LevelDB/RocksDB SSTable"),
    // Engineering, CAD & 3D (6)
    spec!("dwg", 1, Engineering, "AutoCAD DWG 图纸"),
    spec!("dxf", 1, Engineering, "AutoCAD DXF 图纸"),
    spec!("stl", 1, Engineering, "STL 三维模型"),
    spec!("blend", 1, Engineering, "Blender 工程文件"),
    spec!("3mf", 1, Engineering, "3MF 三维打印模型"),
    spec!("step", 1, Engineering, "STEP (ISO 10303) CAD"),
    // Ebooks & Fonts under group 1 (7)
    spec!("mobi", 1, MediaEbook, "Kindle MOBI 电子书"),
    spec!("azw3", 1, MediaEbook, "Kindle KF8/AZW3 电子书"),
    spec!("djvu", 1, MediaEbook, "DjVu 扫描电子书"),
    spec!("chm", 1, MediaEbook, "CHM 编译帮助文档"),
    spec!("ttf", 1, Document, "TrueType 字体"),
    spec!("otf", 1, Document, "OpenType 字体"),
    spec!("woff2", 1, Document, "WOFF2 网页字体"),
    // Audio & Video (23)
    spec!("mp4", 2, MediaEbook, "MP4 视频"),
    spec!("mov", 2, MediaEbook, "QuickTime 视频"),
    spec!("3gp", 2, MediaEbook, "3GP 移动视频"),
    spec!("mkv", 2, MediaEbook, "Matroska 视频"),
    spec!("webm", 2, MediaEbook, "WebM 视频"),
    spec!("m4a", 2, MediaEbook, "M4A 音频"),
    spec!("avi", 2, MediaEbook, "AVI 视频"),
    spec!("wav", 2, MediaEbook, "WAV 无损音频"),
    spec!("ogg", 2, MediaEbook, "Ogg 音频"),
    spec!("flv", 2, MediaEbook, "FLV 流媒体视频"),
    spec!("mp3", 2, MediaEbook, "MP3 音频"),
    spec!("aac", 2, MediaEbook, "AAC ADTS 音频"),
    spec!("flac", 2, MediaEbook, "FLAC 无损音频"),
    spec!("opus", 2, MediaEbook, "Opus 音频"),
    spec!("aiff", 2, MediaEbook, "AIFF 音频"),
    spec!("ts", 2, MediaEbook, "MPEG-TS 传输流"),
    spec!("m2ts", 2, MediaEbook, "蓝光 M2TS 视频流"),
    spec!("asf", 2, MediaEbook, "ASF 流媒体容器"),
    spec!("wmv", 2, MediaEbook, "WMV 视频"),
    spec!("wma", 2, MediaEbook, "WMA 音频"),
    spec!("mid", 2, MediaEbook, "MIDI 音序文件"),
    spec!("ape", 2, MediaEbook, "Monkey's Audio 无损"),
    spec!("wv", 2, MediaEbook, "WavPack 无损音频"),
    // Archives & Disk Images (18)
    spec!("zip", 3, ArchiveImage, "ZIP 压缩包"),
    spec!("jar", 3, ArchiveImage, "Java JAR 归档"),
    spec!("apk", 3, ArchiveImage, "Android APK 安装包"),
    spec!("7z", 3, ArchiveImage, "7-Zip 压缩包"),
    spec!("rar", 3, ArchiveImage, "RAR/RAR5 压缩包"),
    spec!("gz", 3, ArchiveImage, "Gzip 压缩流"),
    spec!("tar", 3, ArchiveImage, "TAR 归档"),
    spec!("xz", 3, ArchiveImage, "XZ 压缩流"),
    spec!("bz2", 3, ArchiveImage, "Bzip2 压缩流"),
    spec!("zst", 3, ArchiveImage, "Zstandard 压缩流"),
    spec!("lz4", 3, ArchiveImage, "LZ4 压缩流"),
    spec!("cab", 3, ArchiveImage, "Windows CAB 安装包"),
    spec!("iso", 3, ArchiveImage, "ISO 9660 光盘镜像"),
    spec!("wim", 3, ArchiveImage, "Windows WIM 映像"),
    spec!("rpm", 3, ArchiveImage, "RPM 软件包"),
    spec!("deb", 3, ArchiveImage, "Debian DEB 软件包"),
    spec!("ar", 3, ArchiveImage, "Unix ar 静态归档"),
    spec!("cpio", 3, ArchiveImage, "CPIO 归档"),
];

pub fn format_specs() -> &'static [FormatSpec] {
    SPECS
}

pub fn format_count() -> usize {
    SPECS.len()
}

pub fn format_category(ext: &str) -> Option<FormatCategory> {
    SPECS.iter().find(|s| s.ext == ext).map(|s| s.category)
}

fn category(ext: &str) -> Option<usize> {
    TYPES
        .iter()
        .position(|s| s.split_ascii_whitespace().any(|v| v == ext))
}

pub fn type_list(s: &str) -> Result<Vec<String>> {
    ensure!(s.len() <= 1024, "指定类型的文本过长");
    let mut out = Vec::new();
    for token in s
        .split(|c: char| c.is_whitespace() || ",，、;；|".contains(c))
        .filter(|s| !s.is_empty())
    {
        let v = token.trim_start_matches('.').to_ascii_lowercase();
        let key = match v.as_str() {
            "jpeg" => "jpg",
            "tiff" => "tif",
            "gzip" => "gz",
            "heif" => "heic",
            "aif" | "aifc" => "aiff",
            "adts" => "aac",
            "stp" => "step",
            "midi" => "mid",
            "zstd" => "zst",
            "bzip2" => "bz2",
            "sst" => "ldb",
            "azw" => "azw3",
            _ => &v,
        };
        ensure!(
            category(key).is_some(),
            format!("暂未内置类型 {token}，可以使用自定义文件头与结尾")
        );
        if !out.iter().any(|x| x == key) {
            out.push(key.to_owned())
        }
    }
    Ok(out)
}

fn possible(kind: &str, ext: &str) -> bool {
    match kind {
        "tif" => matches!(ext, "tif" | "cr2" | "nef" | "arw" | "dng" | "pef"),
        "ole" => matches!(ext, "doc" | "xls" | "ppt" | "ole" | "vsd"),
        "mkv" => matches!(ext, "webm" | "mkv"),
        "id3" => matches!(ext, "mp3" | "aac"),
        "ogg" => matches!(ext, "opus" | "ogg"),
        "zip" => matches!(
            ext,
            "zip"
                | "docx"
                | "xlsx"
                | "pptx"
                | "jar"
                | "apk"
                | "epub"
                | "docm"
                | "xlsm"
                | "pptm"
                | "xlsb"
                | "vsdx"
                | "odt"
                | "ods"
                | "odp"
                | "odg"
                | "3mf"
        ),
        "riff" => matches!(ext, "wav" | "avi" | "webp"),
        "mp4" => matches!(ext, "mp4" | "mov" | "m4a" | "3gp" | "heic" | "avif" | "cr3"),
        "rar5" => ext == "rar",
        "xml" => matches!(ext, "xml" | "svg"),
        "pdf" => matches!(ext, "pdf" | "ai"),
        "eps" => matches!(ext, "eps" | "ai"),
        "pst" => matches!(ext, "pst" | "ost"),
        "ldb" | "ldb_rocks" => ext == "ldb",
        "stl" | "stl_bin" => ext == "stl",
        "ar" => matches!(ext, "ar" | "deb"),
        "asf" => matches!(ext, "asf" | "wmv" | "wma"),
        "mobi" => matches!(ext, "mobi" | "azw3"),
        "sfnt" => matches!(ext, "ttf" | "otf"),
        "ts" => matches!(ext, "ts" | "m2ts"),
        _ => kind == ext,
    }
}

/// Structural integrity classification for a carved hit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Integrity {
    /// Full container/directory/checksum/frame structure verified.
    Verified,
    /// Bounded by matched header/footer or synchronized stream.
    #[default]
    HeaderFooter,
    /// Extent estimated from internal page/directory/table metadata.
    Estimated,
    /// Structure incomplete or failed verification.
    Suspect,
}

impl Integrity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "结构完整",
            Self::HeaderFooter => "头尾完整",
            Self::Estimated => "目录估算",
            Self::Suspect => "结构异常",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub start: u64,
    pub len: u64,
    pub ext: String,
    pub confidence: String,
    #[serde(default)]
    pub integrity: Integrity,
    #[serde(default)]
    pub detail: String,
}

impl Hit {
    pub fn name(&self) -> String {
        format!("恢复_{:012X}.{}", self.start, self.ext)
    }
    pub fn category(&self) -> Option<FormatCategory> {
        format_category(&self.ext)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStats {
    pub total_hits: usize,
    pub verified: usize,
    pub header_footer: usize,
    pub estimated: usize,
    pub suspect: usize,
    pub bytes_scanned: u64,
    pub bytes_total: u64,
    pub complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default)]
    pub only: Vec<String>,
    pub groups: [bool; 4],
    pub max_file: u64,
    pub custom_start: Vec<u8>,
    pub custom_end: Vec<u8>,
    pub custom_len: u64,
}
impl Plan {
    fn accept(&self, ext: &str) -> bool {
        if ext == "bin" {
            return !self.custom_start.is_empty();
        }
        if !self.only.is_empty() {
            return self.only.iter().any(|x| x == ext);
        }
        category(ext).is_some_and(|i| self.groups[i])
    }
    fn include(&self, kind: &str) -> bool {
        if !self.only.is_empty() {
            return self.only.iter().any(|x| possible(kind, x));
        }
        TYPES.iter().enumerate().any(|(i, group)| {
            self.groups[i]
                && group
                    .split_ascii_whitespace()
                    .any(|key| possible(kind, key))
        })
    }
}
impl Default for Plan {
    fn default() -> Self {
        Self {
            only: vec![],
            groups: [true; 4],
            max_file: 128 << 20,
            custom_start: vec![],
            custom_end: vec![],
            custom_len: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    version: u32,
    pub span: Span,
    pub total: u64,
    pub fingerprint: String,
    pub plan: Plan,
    pub hits: Vec<Hit>,
    pub pos: u64,
    pub skipped: u64,
    pub candidates: u64,
    #[serde(default)]
    zip_end: u64,
    #[serde(default)]
    tar_end: u64,
    #[serde(default)]
    tif_end: u64,
    #[serde(default)]
    audio_end: u64,
    #[serde(default)]
    ts_end: u64,
    #[serde(default)]
    text_end: u64,
}

#[derive(Serialize, Deserialize)]
struct CheckedEnvelope {
    magic: String,
    sha256: String,
    stats: SessionStats,
    session: Session,
}

impl Session {
    pub fn new<R: Read + Seek>(r: &mut R, span: Span, total: u64, plan: Plan) -> Result<Self> {
        Ok(Self {
            version: 1,
            span,
            total,
            fingerprint: fingerprint(r, total)?,
            plan,
            hits: vec![],
            pos: 0,
            skipped: 0,
            candidates: 0,
            zip_end: 0,
            tar_end: 0,
            tif_end: 0,
            audio_end: 0,
            ts_end: 0,
            text_end: 0,
        })
    }
    pub fn stats(&self) -> SessionStats {
        let mut s = SessionStats {
            total_hits: self.hits.len(),
            bytes_scanned: self.pos,
            bytes_total: self.span.len,
            complete: self.complete(),
            ..Default::default()
        };
        for h in &self.hits {
            match h.integrity {
                Integrity::Verified => s.verified += 1,
                Integrity::HeaderFooter => s.header_footer += 1,
                Integrity::Estimated => s.estimated += 1,
                Integrity::Suspect => s.suspect += 1,
            }
        }
        s
    }
    /// Save a tamper-evident `.scan` progress file carrying a SHA-256 digest and stats.
    pub fn save_checked(&self, path: &Path) -> Result<()> {
        let payload = serde_json::to_vec(self)?;
        let sha256 = hex(&Sha256::digest(&payload));
        let env = CheckedEnvelope {
            magic: "STRSCAN02".into(),
            sha256,
            stats: self.stats(),
            session: self.clone(),
        };
        let bytes = serde_json::to_vec(&env)?;
        ensure!(bytes.len() <= 64 << 20, "扫描进度文件超过 64 MiB 上限");
        new_file(path, |w| {
            w.write_all(&bytes)?;
            Ok(())
        })
    }
    /// Load either a tamper-evident `STRSCAN02` `.scan` file or a legacy raw JSON `.scan` file.
    pub fn load_checked(path: &Path) -> Result<Self> {
        let raw = read_limited(path, 64 << 20)?;
        if let Ok(env) = serde_json::from_slice::<CheckedEnvelope>(&raw) {
            ensure!(env.magic == "STRSCAN02", "进度文件头标识无效");
            let canonical = serde_json::to_vec(&env.session)?;
            ensure!(
                hex(&Sha256::digest(&canonical)) == env.sha256,
                "扫描进度文件校验和失败，文件可能已损坏或被篡改"
            );
            return Ok(env.session);
        }
        Ok(serde_json::from_slice(&raw)?)
    }
    pub fn validate<R: Read + Seek>(&self, r: &mut R, total: u64) -> Result<()> {
        ensure!(
            self.version == 1 && total == self.total && self.fingerprint == fingerprint(r, total)?,
            "源容量或抽样指纹与进度文件不一致"
        );
        Span::new(self.span.start, self.span.len, total)?;
        ensure!(
            self.plan.only.len() <= 256 && self.plan.only.iter().all(|n| category(n).is_some()),
            "进度中的文件类型无效"
        );
        ensure!(
            self.pos <= self.span.len
                && self.hits.len() <= 100000
                && self.zip_end <= total
                && self.tar_end <= total
                && self.tif_end <= total
                && self.audio_end <= total
                && self.ts_end <= total
                && self.text_end <= total,
            "进度记录无效"
        );
        ensure!(
            (32..=32u64 << 30).contains(&self.plan.max_file)
                && self.plan.custom_start.len() <= 128
                && self.plan.custom_end.len() <= 128,
            "扫描参数超出限制"
        );
        ensure!(
            self.plan.custom_start.is_empty()
                || (!self.plan.custom_end.is_empty() || self.plan.custom_len > 0),
            "自定义文件头需设置结尾或固定长度"
        );
        for h in &self.hits {
            ensure!(
                h.start >= self.span.start
                    && h.len > 0
                    && h.start
                        .checked_add(h.len)
                        .is_some_and(|end| end <= self.span.start + self.span.len)
                    && (category(&h.ext).is_some() || h.ext == "bin")
                    && h.confidence.len() < 200,
                "进度内包含无效文件范围"
            )
        }
        Ok(())
    }
    pub fn complete(&self) -> bool {
        self.pos == self.span.len
    }
    pub fn run<R: Read + Seek>(&mut self, r: &mut R, total: u64, m: &Meter) -> Result<()> {
        self.validate(r, total)?;
        let mut patterns: Vec<(&str, &[u8])> = SIGS
            .iter()
            .filter(|t| self.plan.include(t.0))
            .map(|t| (t.0, t.1))
            .collect();
        if !self.plan.custom_start.is_empty() {
            patterns.push(("bin", &self.plan.custom_start))
        }
        let probe_dbf = self.plan.include("dbf");
        let probe_stl_bin = self.plan.include("stl_bin");
        let probe_ts_sec = self.plan.include("ts") || self.plan.include("m2ts");
        ensure!(
            !patterns.is_empty() || probe_dbf || probe_stl_bin || probe_ts_sec,
            "至少选择一组文件类型或输入自定义文件头"
        );
        let ac = if !patterns.is_empty() {
            Some(AhoCorasick::new(patterns.iter().map(|t| t.1))?)
        } else {
            None
        };
        let end = self.span.start + self.span.len;
        let mut block = vec![0u8; (2 << 20) + 8192 + 8];
        m.begin("按文件结构扫描", self.span.len, true);
        while self.pos < self.span.len {
            if m.stop.load(Ordering::Relaxed) || self.hits.len() >= 100000 {
                break;
            }
            let at = self.span.start + self.pos;
            let n = (end - at).min(2 << 20) as usize;
            let count = (end - at).min(block.len() as u64) as usize;
            r.seek(SeekFrom::Start(at))?;
            r.read_exact(&mut block[..count])
                .with_context(|| format!("读取失败，字节 {at}，建议先制作容错镜像"))?;
            let mut proposals = 0;

            if let Some(ac) = &ac {
                for mat in ac.find_overlapping_iter(&block[..count]) {
                    if mat.start() >= n {
                        continue;
                    }
                    let (ext, _) = patterns[mat.pattern().as_usize()];
                    let hit_at = at + mat.start() as u64;
                    let tail = &block[mat.start()..count];

                    if matches!(ext, "mp3" | "aac" | "id3" | "flac" | "wv")
                        && hit_at < self.audio_end
                    {
                        continue;
                    }
                    if matches!(ext, "mp3" | "aac") && !audio::plausible(tail) {
                        continue;
                    }
                    if ext == "sfnt" && !media_ext::sfnt_plausible(tail) {
                        continue;
                    }
                    if ext == "bz2" && !compress::bz2_plausible(tail) {
                        continue;
                    }
                    if ext == "pst" && (tail.len() < 10 || &tail[8..10] != b"SM") {
                        continue;
                    }
                    if ext == "mbox" && (!database::mbox_plausible(tail) || hit_at < self.text_end) {
                        continue;
                    }
                    if ext == "eml" && hit_at < self.text_end {
                        continue;
                    }
                    if ext == "ts" && hit_at < self.ts_end {
                        continue;
                    }
                    if ext == "zip" && hit_at < self.zip_end {
                        continue;
                    }
                    if matches!(ext, "tif" | "orf" | "rw2") && hit_at < self.tif_end {
                        continue;
                    }
                    if ext == "mp4" && hit_at - self.span.start < 4 {
                        continue;
                    }
                    if ext == "tar" && (hit_at - self.span.start < 257 || hit_at < self.tar_end) {
                        continue;
                    }
                    if ext == "iso" && hit_at - self.span.start < 32768 {
                        continue;
                    }
                    if ext == "mobi" && hit_at - self.span.start < 60 {
                        continue;
                    }
                    if proposals >= 20000 {
                        self.skipped += 1;
                        continue;
                    }
                    proposals += 1;
                    self.candidates += 1;
                    if m.stop.load(Ordering::Relaxed) {
                        self.pos = hit_at - self.span.start;
                        return Ok(());
                    }
                    let result = if matches!(ext, "ldb" | "ldb_rocks") {
                        database::ldb_from_footer(
                            r,
                            hit_at,
                            self.span.start,
                            self.plan.max_file,
                            ext == "ldb_rocks",
                        )
                    } else if ext == "ts" {
                        // Try M2TS (4-byte timestamp prefix) first if applicable, else 188B TS.
                        let mut got = None;
                        if hit_at >= self.span.start + 4 && self.plan.include("m2ts") {
                            got = media_ext::transport_stream(
                                r,
                                hit_at - 4,
                                (end - (hit_at - 4)).min(self.plan.max_file),
                                true,
                                m,
                            )?;
                        }
                        if got.is_none() && self.plan.include("ts") {
                            got = media_ext::transport_stream(
                                r,
                                hit_at,
                                (end - hit_at).min(self.plan.max_file),
                                false,
                                m,
                            )?;
                        }
                        Ok(got)
                    } else {
                        recognize(r, ext, hit_at, end, &self.plan, m)
                    };
                    if m.stop.load(Ordering::Relaxed) {
                        self.pos = hit_at - self.span.start;
                        return Ok(());
                    }
                    if let Some(h) = result? {
                        if matches!(ext, "mp3" | "aac" | "id3" | "flac" | "wv") {
                            self.audio_end = self.audio_end.max(h.start + h.len);
                        }
                        if ext == "zip" {
                            self.zip_end = self.zip_end.max(h.start + h.len);
                        }
                        if ext == "tar" {
                            self.tar_end = self.tar_end.max(h.start + h.len);
                        }
                        if matches!(ext, "tif" | "orf" | "rw2") {
                            self.tif_end = self.tif_end.max(h.start + h.len);
                        }
                        if ext == "ts" {
                            self.ts_end = self.ts_end.max(h.start + h.len);
                        }
                        if matches!(ext, "eml" | "mbox") {
                            self.text_end = self.text_end.max(h.start + h.len);
                        }
                        if !self.plan.accept(&h.ext) {
                            continue;
                        }
                        if self.hits.len() >= 100000 {
                            self.pos = hit_at - self.span.start;
                            return Ok(());
                        }
                        self.hits.push(h);
                    }
                }
            }

            // Lightweight sector-aligned probes for magic-less / sync-stride formats
            // (dBASE .dbf, Binary .stl, arbitrary-PID MPEG-TS / M2TS).
            if probe_dbf || probe_stl_bin || probe_ts_sec {
                let mut off = 0usize;
                while off < n {
                    let hit_at = at + off as u64;
                    let slice = &block[off..count];
                    if probe_dbf && database::dbf_plausible(slice) {
                        self.candidates += 1;
                        if let Some(h) = database::dbf(
                            r,
                            hit_at,
                            (end - hit_at).min(self.plan.max_file),
                            m,
                        )? {
                            if self.plan.accept(&h.ext) && self.hits.len() < 100000 {
                                self.hits.push(h);
                            }
                        }
                    }
                    if probe_stl_bin && database::binary_stl_plausible(slice) {
                        self.candidates += 1;
                        if let Some(h) = database::stl_binary(
                            r,
                            hit_at,
                            (end - hit_at).min(self.plan.max_file),
                        )? {
                            if self.plan.accept(&h.ext) && self.hits.len() < 100000 {
                                self.hits.push(h);
                            }
                        }
                    }
                    if probe_ts_sec && hit_at >= self.ts_end {
                        if self.plan.include("m2ts") && media_ext::ts_plausible(slice, 192, 4) {
                            self.candidates += 1;
                            if let Some(h) = media_ext::transport_stream(
                                r,
                                hit_at,
                                (end - hit_at).min(self.plan.max_file),
                                true,
                                m,
                            )? {
                                self.ts_end = self.ts_end.max(h.start + h.len);
                                if self.plan.accept(&h.ext) && self.hits.len() < 100000 {
                                    self.hits.push(h);
                                }
                            }
                        } else if self.plan.include("ts") && media_ext::ts_plausible(slice, 188, 0) {
                            self.candidates += 1;
                            if let Some(h) = media_ext::transport_stream(
                                r,
                                hit_at,
                                (end - hit_at).min(self.plan.max_file),
                                false,
                                m,
                            )? {
                                self.ts_end = self.ts_end.max(h.start + h.len);
                                if self.plan.accept(&h.ext) && self.hits.len() < 100000 {
                                    self.hits.push(h);
                                }
                            }
                        }
                    }
                    off += 512;
                }
            }

            self.pos += n as u64;
            m.progress(self.pos, self.span.len);
        }
        // Deduplicate exact (start, len, ext) collisions from AC + sector probes.
        self.hits
            .sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.ext.cmp(&b.ext)).then_with(|| b.len.cmp(&a.len)));
        self.hits
            .dedup_by(|a, b| a.start == b.start && a.ext == b.ext && a.len == b.len);
        Ok(())
    }
}

fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn be32(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn until<R: Read + Seek>(
    r: &mut R,
    lo: u64,
    hi: u64,
    needle: &[u8],
    m: &Meter,
) -> Result<Option<u64>> {
    if lo >= hi || needle.is_empty() {
        return Ok(None);
    }
    let mut data = vec![0; ((hi - lo).min(256 << 10)) as usize];
    let mut p = lo;
    while p + needle.len() as u64 <= hi {
        m.check()?;
        let n = (hi - p).min(data.len() as u64) as usize;
        r.seek(SeekFrom::Start(p))?;
        r.read_exact(&mut data[..n])?;
        if let Some(i) = memchr::memmem::find(&data[..n], needle) {
            return Ok(Some(p + i as u64 + needle.len() as u64));
        }
        p += (n + 1 - needle.len()) as u64
    }
    Ok(None)
}

pub(crate) fn recognize<R: Read + Seek>(
    r: &mut R,
    kind: &str,
    mut at: u64,
    end: u64,
    opt: &Plan,
    m: &Meter,
) -> Result<Option<Hit>> {
    let prefix = match kind {
        "mp4" => 4,
        "tar" => 257,
        "iso" => 32768,
        "mobi" => 60,
        _ => 0,
    };
    if at < prefix || at > end {
        return Ok(None);
    }
    at -= prefix;
    let max = (end - at).min(opt.max_file);
    match kind {
        "mp3" | "id3" | "aac" => return audio::hit(r, kind, at, max, m),
        "flac" => return flac::hit(r, at, max, m),
        "aiff" => return audio::aiff(r, at, max, m),
        "zip" => return archive::hit(r, at, max, m),
        "tar" | "rar5" | "mkv" | "ole" | "tif" | "orf" | "rw2" | "raf" => {
            return structured::hit(r, kind, at, max, m);
        }
        "mdb" => return database::mdb_accdb(r, at, max, false, m),
        "accdb" => return database::mdb_accdb(r, at, max, true, m),
        "dbf" => return database::dbf(r, at, max, m),
        "pst" => return database::pst_ost(r, at, max),
        "parquet" => return database::parquet(r, at, max, m),
        "eml" => return database::eml(r, at, max, m),
        "mbox" => return database::mbox(r, at, max, m),
        "dwg" => return database::dwg(r, at, max),
        "dxf" => return database::dxf(r, at, max, m),
        "svg" => return database::svg(r, at, max, m),
        "eps" => return database::eps_ai(r, at, max, m),
        "psb" => return database::psb(r, at, max),
        "stl" => return database::stl_ascii(r, at, max, m),
        "stl_bin" => return database::stl_binary(r, at, max),
        "blend" => return database::blend(r, at, max, m),
        "step" => return database::step(r, at, max, m),
        "xz" => return compress::xz(r, at, max, m),
        "bz2" => return compress::bz2(r, at, max, m),
        "zst" => return compress::zst(r, at, max, m),
        "lz4" => return compress::lz4(r, at, max, m),
        "cab" => return compress::cab(r, at, max),
        "iso" => return compress::iso(r, at, max),
        "wim" => return compress::wim(r, at, max),
        "rpm" => return compress::rpm(r, at, max, m),
        "ar" => return compress::ar_deb(r, at, max, m),
        "cpio" => return compress::cpio(r, at, max, m),
        "ts" => return media_ext::transport_stream(r, at, max, false, m),
        "m2ts" => return media_ext::transport_stream(r, at, max, true, m),
        "asf" => return media_ext::asf(r, at, max),
        "mid" => return media_ext::midi(r, at, max, m),
        "ape" => return media_ext::ape(r, at, max),
        "wv" => return media_ext::wv(r, at, max, m),
        "mobi" => return media_ext::mobi(r, at, max),
        "djvu" => return media_ext::djvu(r, at, max),
        "chm" => return media_ext::chm(r, at, max),
        "sfnt" => return media_ext::sfnt(r, at, max),
        "woff2" => return media_ext::woff2(r, at, max),
        _ => {}
    }

    let h = read_at(r, at, max.min(512) as usize)?;
    let mut ext = kind;
    let mut confidence = "结构匹配";
    let mut integrity = Integrity::Verified;
    let mut detail = String::new();
    let cut = at + max;
    macro_rules! guard {
        ($v:expr) => {
            if !($v) {
                return Ok(None);
            }
        };
    }
    macro_rules! footer {
        ($start:expr,$pat:expr) => {{
            let Some(last) = until(r, at + $start, cut, $pat, m)? else {
                return Ok(None);
            };
            last - at
        }};
    }
    let len = match kind {
        "png" => {
            guard!(
                h.len() >= 33
                    && &h[12..16] == b"IHDR"
                    && be32(&h, 8) == 13
                    && be32(&h, 16) > 0
                    && be32(&h, 20) > 0
            );
            detail = format!("{}x{}", be32(&h, 16), be32(&h, 20));
            let mut off = 8;
            let mut has_data = false;
            for _ in 0..65536 {
                m.check()?;
                guard!(off + 12 <= max);
                let ch = read_at(r, at + off, 8)?;
                let n = be32(&ch, 0) as u64;
                guard!(n <= max - off - 12 && ch[4..8].iter().all(|b| b.is_ascii_alphabetic()));
                if &ch[4..] == b"IDAT" {
                    has_data = true
                }
                off += 12 + n;
                if &ch[4..] == b"IEND" {
                    guard!(
                        n == 0 && has_data && read_at(r, at + off - 4, 4)? == [174, 66, 96, 130]
                    );
                    break;
                }
            }
            guard!(off <= max && read_at(r, at + off - 8, 4)? == b"IEND");
            off
        }
        "jpg" => {
            guard!(
                h.len() > 12 && matches!(h[3], 0xc0..=0xef | 0xfe) && h[3] != 0xd8 && h[3] != 0xd9
            );
            integrity = Integrity::HeaderFooter;
            let mut off = 2;
            for _ in 0..1000 {
                guard!(off + 4 <= max);
                let p = read_at(r, at + off, 4)?;
                guard!(p[0] == 255);
                let n = u16::from_be_bytes([p[2], p[3]]) as u64;
                guard!(n >= 2 && n + off + 2 < max);
                off += 2 + n;
                if p[1] == 0xda {
                    break;
                }
            }
            footer!(off, b"\xff\xd9")
        }
        "gif" => {
            guard!(h.len() >= 13 && u16le(&h, 6) > 0 && u16le(&h, 8) > 0);
            detail = format!("{}x{}", u16le(&h, 6), u16le(&h, 8));
            let mut p = 13
                + if h[10] & 128 != 0 {
                    6u64 << (h[10] & 7)
                } else {
                    0
                };
            let mut image = false;
            let mut ok = false;
            for _ in 0..100000 {
                guard!(p < max);
                let a = read_at(r, at + p, 1)?[0];
                p += 1;
                if a == 0x3b {
                    ok = image;
                    break;
                }
                if a == 0x21 {
                    p += 1
                } else if a == 0x2c {
                    guard!(p + 10 < max);
                    let i = read_at(r, at + p, 9)?[8];
                    p += 10;
                    if i & 128 != 0 {
                        p += 6u64 << (i & 7)
                    }
                    image = true
                } else {
                    return Ok(None);
                }
                loop {
                    m.check()?;
                    guard!(p < max);
                    let n = read_at(r, at + p, 1)?[0];
                    p += 1 + n as u64;
                    if n == 0 {
                        break;
                    }
                }
            }
            guard!(ok);
            p
        }
        "bmp" => {
            guard!(
                h.len() >= 30
                    && u32le(&h, 6) == 0
                    && matches!(u32le(&h, 14), 12 | 40 | 52 | 56 | 64 | 108 | 124)
                    && u32le(&h, 10) < u32le(&h, 2)
                    && u32le(&h, 10) >= 26
            );
            u32le(&h, 2) as u64
        }
        "pdf" => {
            guard!(h.len() >= 8 && matches!(h[5], b'1' | b'2') && h[6] == b'.');
            confidence = "头尾匹配";
            integrity = Integrity::HeaderFooter;
            let mut n = footer!(8, b"%%EOF");
            if n < max {
                for c in read_at(r, at + n, (max - n).min(2) as usize)? {
                    if matches!(c, 10 | 13) { n += 1 } else { break }
                }
            }
            // Detect PDF-compatible Adobe Illustrator (.ai) documents via /AIMetaData.
            let probe = read_at(r, at, n.min(8192) as usize)?;
            if memchr::memmem::find(&probe, b"/AIMetaData").is_some()
                || memchr::memmem::find(&probe, b"%%Creator: Adobe Illustrator").is_some()
            {
                ext = "ai";
                detail = "Adobe Illustrator (PDF 兼容)".into();
            }
            n
        }
        "sqlite" => {
            guard!(h.len() >= 100);
            let page = u16::from_be_bytes([h[16], h[17]]);
            let page = if page == 1 { 65536 } else { page as u64 };
            guard!(page >= 512 && page.is_power_of_two() && matches!(h[18], 1 | 2));
            let pages = be32(&h, 28) as u64;
            detail = format!("{pages} 页 · {page} B/页");
            page * pages
        }
        "riff" => {
            guard!(h.len() >= 12);
            ext = match &h[8..12] {
                b"WEBP" => "webp",
                b"WAVE" => "wav",
                b"AVI " => "avi",
                _ => return Ok(None),
            };
            8 + u32le(&h, 4) as u64
        }
        "jp2" | "jxl" => {
            let Some(n) = photo::extent(r, at, max, kind == "jp2", m)? else {
                return Ok(None);
            };
            n
        }
        "mp4" => {
            guard!(h.len() >= 16 && be32(&h, 0) >= 12 && be32(&h, 0) <= 4096);
            ext = match &h[8..12] {
                b"qt  " => "mov",
                b"avif" | b"avis" => "avif",
                b"heic" | b"heix" | b"mif1" => "heic",
                b"M4A " => "m4a",
                b"3gp4" | b"3gp5" => "3gp",
                b"crx " => {
                    detail = "Canon RAW v3".into();
                    "cr3"
                }
                b"jxl " | b"jp2 " => return Ok(None),
                _ => "mp4",
            };
            let mut p = 0u64;
            let mut media = false;
            let mut catalog = false;
            for _ in 0..100000 {
                m.check()?;
                if p + 8 > max {
                    break;
                }
                let k = read_at(r, at + p, 8)?;
                let name = &k[4..8];
                if !matches!(
                    name,
                    b"ftyp"
                        | b"mdat"
                        | b"moov"
                        | b"wide"
                        | b"free"
                        | b"skip"
                        | b"meta"
                        | b"moof"
                        | b"sidx"
                        | b"mfra"
                        | b"uuid"
                        | b"styp"
                        | b"Exif"
                        | b"xml "
                ) {
                    break;
                }
                let mut n = be32(&k, 0) as u64;
                if n == 1 && p + 16 <= max {
                    n = u64::from_be_bytes(read_at(r, at + p + 8, 8)?.try_into().unwrap());
                    if n < 16 {
                        break;
                    }
                }
                if p != 0 && name == b"ftyp" {
                    break;
                }
                if n < 8 || n > max - p {
                    break;
                }
                p += n;
                if name == b"mdat" {
                    media = true
                }
                if matches!(name, b"moov" | b"meta") {
                    catalog = true
                }
            }
            guard!(media && catalog);
            p
        }
        "ogg" => {
            guard!(h.len() >= 27 && h[5] & 2 != 0);
            if h.get(27 + h[26] as usize..)
                .is_some_and(|p| p.starts_with(b"OpusHead"))
            {
                ext = "opus";
            }
            let mut p = 0;
            let mut ok = false;
            for _ in 0..1_000_000 {
                m.check()?;
                guard!(p + 27 <= max);
                let head = read_at(r, at + p, 27)?;
                guard!(&head[..5] == b"OggS\0" && head[14..18] == h[14..18]);
                p += 27;
                let sz = head[26] as u64;
                guard!(p + sz <= max);
                p += sz
                    + read_at(r, at + p, sz as usize)?
                        .iter()
                        .map(|&v| v as u64)
                        .sum::<u64>();
                if head[5] & 4 != 0 {
                    ok = true;
                    break;
                }
            }
            guard!(ok);
            p
        }
        "flv" => {
            guard!(h.len() >= 13 && be32(&h, 5) == 9 && be32(&h, 9) == 0);
            let mut p = 13;
            for _ in 0..2_000_000 {
                m.check()?;
                if p + 15 > max {
                    break;
                }
                let tag = read_at(r, at + p, 11)?;
                if !matches!(tag[0], 8 | 9 | 18) {
                    break;
                }
                let n = (be32(&tag, 0) & 0xffffff) as u64;
                if p + n + 15 > max {
                    break;
                }
                if be32(&read_at(r, at + p + n + 11, 4)?, 0) as u64 != n + 11 {
                    break;
                }
                p += 15 + n;
            }
            guard!(p > 13);
            confidence = "连续数据块";
            integrity = Integrity::HeaderFooter;
            p
        }
        "7z" => {
            guard!(h.len() >= 32 && crc32fast::hash(&h[12..32]) == u32le(&h, 8));
            let mut n = 32u64;
            for p in [12, 20] {
                let k = u64::from_le_bytes(h[p..p + 8].try_into()?);
                guard!(k <= max);
                n += k
            }
            n
        }
        "rar" => {
            confidence = "头尾匹配";
            integrity = Integrity::HeaderFooter;
            footer!(8, b"\xc4\x3d\x7b\x00\x40\x07\x00")
        }
        "gz" => {
            guard!(h.len() > 16 && h[3] & 0xe0 == 0);
            r.seek(SeekFrom::Start(at))?;
            let mut limited = r.take(max);
            let mut z = flate2::bufread::GzDecoder::new(std::io::BufReader::new(&mut limited));
            let mut buf = [0u8; 65536];
            let mut n = 0u64;
            loop {
                m.check()?;
                let Ok(k) = z.read(&mut buf) else {
                    return Ok(None);
                };
                if k == 0 {
                    break;
                }
                n += k as u64;
                guard!(n <= 256 << 20)
            }
            let buffered = z.into_inner().buffer().len();
            max - limited.limit() - buffered as u64
        }
        "rtf" => {
            guard!(h.len() > 7 && h[5].is_ascii_digit());
            let mut level = 0i32;
            let mut escape = false;
            let mut n = 0;
            let mut v = [0; 8192];
            r.seek(SeekFrom::Start(at))?;
            'read: while n < max {
                m.check()?;
                let k = (max - n).min(8192) as usize;
                r.read_exact(&mut v[..k])?;
                for &c in &v[..k] {
                    n += 1;
                    if escape {
                        escape = false;
                        continue;
                    }
                    match c {
                        92 => escape = true,
                        123 => level += 1,
                        125 => {
                            level -= 1;
                            if level == 0 {
                                break 'read;
                            }
                        }
                        _ => {}
                    }
                }
            }
            guard!(level == 0);
            confidence = "括号匹配";
            integrity = Integrity::HeaderFooter;
            n
        }
        "xml" => {
            let Some(a) = memchr::memmem::find(&h, b"?>") else {
                return Ok(None);
            };
            let Some(p) = h[a + 2..].iter().position(|&c| c == b'<') else {
                return Ok(None);
            };
            let name = &h[a + 3 + p..];
            let n = name
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric() || b"_:.-".contains(c))
                .count();
            guard!(n > 0 && n <= 64);
            let root_tag = &name[..n];
            if root_tag.eq_ignore_ascii_case(b"svg") {
                ext = "svg";
                detail = "XML SVG 矢量图".into();
            }
            let close = [b"</", root_tag, b">"].concat();
            confidence = "根标签匹配";
            integrity = Integrity::HeaderFooter;
            footer!(a as u64 + 2, &close)
        }
        "psd" => {
            guard!(h.len() > 26 && h[6..12] == [0; 6]);
            let mut p = 26;
            for _ in 0..3 {
                guard!(p + 4 <= max);
                p += 4 + be32(&read_at(r, at + p, 4)?, 0) as u64
            }
            guard!(p + 2 <= max);
            let compression = u16::from_be_bytes(read_at(r, at + p, 2)?.try_into().unwrap());
            p += 2;
            let rows = be32(&h, 14) as u64;
            let cols = be32(&h, 18) as u64;
            let channels = u16::from_be_bytes([h[12], h[13]]) as u64;
            guard!(
                (1..=56).contains(&channels)
                    && (1..=30000).contains(&rows)
                    && (1..=30000).contains(&cols)
            );
            let bits = u16::from_be_bytes([h[22], h[23]]) as u64;
            guard!(matches!(bits, 1 | 8 | 16 | 32));
            detail = format!("{cols}x{rows} · {channels} 通道");
            if compression == 0 {
                p += rows * channels * (cols * bits).div_ceil(8)
            } else if compression == 1 {
                let n = rows * channels * 2;
                guard!(p + n <= max);
                let v = read_at(r, at + p, n as usize)?;
                p += n + v
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|s| u16::from_be_bytes([s[0], s[1]]) as u64)
                    .sum::<u64>();
            } else {
                return Ok(None);
            }
            p
        }
        "bin" => {
            confidence = "自定义规则";
            integrity = Integrity::HeaderFooter;
            if opt.custom_end.is_empty() {
                opt.custom_len
            } else {
                footer!(opt.custom_start.len() as u64, &opt.custom_end)
            }
        }
        _ => return Ok(None),
    };
    guard!(len > 0 && len <= max);
    Ok(Some(Hit {
        start: at,
        len,
        ext: ext.into(),
        confidence: confidence.into(),
        integrity,
        detail,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn resume_and_boundary() {
        let mut v = vec![0; (2 << 20) - 2];
        let p = v.len();
        v.extend_from_slice(b"%PDF-1.5\ntext\n%%EOF\n");
        v.extend_from_slice(b"\0begin123end");
        let size = v.len() as u64;
        let mut c = Cursor::new(v);
        let m = Meter::default();
        let mut s = Session::new(
            &mut c,
            Span {
                start: 0,
                len: size,
            },
            size,
            Plan {
                custom_start: b"begin".to_vec(),
                custom_end: b"end".to_vec(),
                ..Default::default()
            },
        )
        .unwrap();
        m.stop.store(true, Ordering::Relaxed);
        s.run(&mut c, size, &m).unwrap();
        assert!(!s.complete());
        let mut loaded: Session = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        loaded.run(&mut c, size, &Meter::default()).unwrap();
        assert!(loaded.complete());
        assert_eq!(loaded.hits.len(), 2);
        assert_eq!(loaded.hits[0].start, p as u64);
        assert_eq!(loaded.hits[1].len, 11);
        c.get_mut()[1] = 1;
        assert!(loaded.validate(&mut c, size).is_err());
    }
    #[test]
    fn types_are_reachable() {
        let all_types: Vec<&str> = TYPES
            .iter()
            .flat_map(|s| s.split_ascii_whitespace())
            .collect();
        assert!(all_types.len() >= 100, "got {}", all_types.len());
        assert_eq!(all_types.len(), format_count());
        for ext in &all_types {
            assert!(
                format_category(ext).is_some(),
                "missing FormatSpec for {ext}"
            );
            let p = Plan {
                only: type_list(ext).unwrap(),
                ..Default::default()
            };
            assert!(
                SIGS.iter().any(|v| p.include(v.0))
                    || matches!(*ext, "dbf" | "stl" | "ts" | "m2ts"),
                "{ext}"
            );
            assert!(p.accept(ext));
            assert!(!p.accept("bin"));
        }
        assert_eq!(
            type_list(".JPEG，jpg TIFF ; DOCX .stp .MIDI .zstd").unwrap(),
            ["jpg", "tif", "docx", "step", "mid", "zst"]
        );
        assert!(type_list("exe").is_err());
        let p = Plan {
            groups: [false, true, false, false],
            ..Default::default()
        };
        assert!(p.include("zip") && p.accept("docx") && !p.accept("zip"));
        let p = Plan {
            groups: [true, false, false, false],
            ..Default::default()
        };
        assert!(p.include("riff") && p.include("mp4") && p.accept("webp") && !p.accept("wav"));
    }
    #[test]
    fn range_errors() {
        for (ext, h, _) in SIGS {
            for len in [0, 1, 3, 12, 15, 30, 52, 128, 512, 4096] {
                let mut v = h.to_vec();
                v.resize(len, 255);
                let mut r = Cursor::new(v);
                let _ = recognize(
                    &mut r,
                    ext,
                    match *ext {
                        "mp4" => 4,
                        "tar" => 257,
                        "iso" => 32768,
                        "mobi" => 60,
                        _ => 0,
                    },
                    len.max(4) as u64,
                    &Plan::default(),
                    &Meter::default(),
                );
            }
        }
    }
}
