//! A text descriptor can name multiple extents. Only the explicitly supplied
//! handles are used. Neither the descriptor nor its hints can trigger a file open.
use super::*;
use std::fs::File;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmdkPart {
    pub kind: String,
    /// Display only; stripped to the last component.
    pub hint: String,
    pub offset: u64,
    pub len: u64,
}
impl VmdkPart {
    pub fn needs_file(&self) -> bool {
        self.kind != "ZERO"
    }
}

fn parse(input: &[u8]) -> io::Result<(Vec<VmdkPart>, Option<u32>)> {
    let desc = descriptor(input)?;
    if desc.parent.is_some() {
        return Err(unsupported("多片差分 VMDK 暂未支持"));
    }
    let text = String::from_utf8_lossy(input);
    let text = text.trim_end_matches('\0');
    ensure(!text.contains('\0'), "VMDK 描述符包含异常空字符")?;
    let mut capacity = 0;
    let mut parts = Vec::new();
    for full in text.lines() {
        let line = full.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_ascii_whitespace();
        if !matches!(words.next(), Some("RW" | "RDONLY")) {
            if line.contains('=') {
                continue;
            }
            return Err(unsupported("VMDK 描述符含未知或不可读的区段"));
        }
        let sectors = words
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| bad("VMDK 区段长度无效"))?;
        ensure(sectors > 0 && parts.len() < 2048, "VMDK 区段数量或长度无效")?;
        let len = times(sectors, 512)?;
        capacity = plus(capacity, len)?;
        ensure(capacity <= i64::MAX as u64, "VMDK 分片总容量溢出")?;
        let kind = words.next().ok_or_else(|| bad("VMDK 缺少区段类型"))?;
        let (offset, hint) = match kind {
            "ZERO" => (0, String::new()),
            "SPARSE" | "FLAT" | "VMFS" => {
                let first = line.find('"').ok_or_else(|| bad("VMDK 区段缺少文件名"))?;
                let (only_name, tail) = line[first + 1..]
                    .split_once('"')
                    .ok_or_else(|| bad("VMDK 文件名引号不完整"))?;
                let hint = only_name
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or("")
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                let tail = tail.split('#').next().unwrap_or("").trim();
                let offset = if tail.is_empty() {
                    0
                } else {
                    times(tail.parse().map_err(|_| bad("VMDK 区段起点异常"))?, 512)?
                };
                range(offset, len, i64::MAX as u64)?;
                ensure(offset == 0 || kind != "SPARSE", "稀疏 VMDK 不应含额外偏移")?;
                (offset, hint)
            }
            _ => return Err(unsupported(format!("暂未支持 VMDK 区段类型 {kind}"))),
        };
        parts.push(VmdkPart {
            kind: kind.to_owned(),
            offset,
            hint,
            len,
        });
    }
    ensure(!parts.is_empty(), "描述符中没有可读的 VMDK 区段")?;
    Ok((parts, desc.cid))
}

fn read(descriptor: File) -> io::Result<(Vec<VmdkPart>, Option<u32>)> {
    let mut src = Source::new(descriptor)?;
    ensure(src.len <= MIB, "请选择不超过 1 MiB 的 VMDK 文本描述符")?;
    parse(&src.get(0, src.len)?)
}
/// Analyze the extent hints without opening any of them.
pub fn vmdk_parts(descriptor: File) -> io::Result<Vec<VmdkPart>> {
    read(descriptor).map(|(items, _)| items)
}

impl Disk {
    /// Caller provides precisely one open file per non-ZERO extent, in order.
    pub fn from_vmdk_parts(descriptor: File, parts: Vec<File>) -> io::Result<Self> {
        let (extents, cid) = read(descriptor)?;
        ensure(
            extents.iter().filter(|p| p.needs_file()).count() == parts.len(),
            "VMDK 选择的分片数量与描述符不符",
        )?;
        let mut files = parts.into_iter();
        let mut views = Vec::new();
        let mut size = 0;
        for e in extents {
            let child = if e.needs_file() {
                let f = files.next().ok_or_else(|| bad("缺少指定的 VMDK 数据片"))?;
                let disk = if e.kind == "SPARSE" {
                    let d = Disk::from_file(f)?;
                    ensure(
                        d.kind == Format::Vmdk && d.len() == e.len,
                        "VMDK 分片格式或容量与描述符不符",
                    )?;
                    d
                } else {
                    Disk::raw(f)?.slice(e.offset, e.len)?
                };
                Some(disk)
            } else {
                None
            };
            size = plus(size, e.len)?;
            views.push((size, e.len, child));
        }
        let about = format!("VMDK · {} 个显式区段 · 已禁用自动路径解析", views.len());
        let mut disk = Disk::new(Format::Vmdk, size, 512, about, move |mut pos, mut out| {
            while !out.is_empty() {
                let i = views.partition_point(|(end, _, _)| *end <= pos);
                let (end, len, part) = views.get_mut(i).ok_or_else(|| bad("VMDK 区段位置越界"))?;
                let n = (*end - pos).min(out.len() as u64) as usize;
                if let Some(d) = part {
                    d.exact(pos - (*end - *len), &mut out[..n])?
                } else {
                    out[..n].fill(0)
                }
                out = &mut out[n..];
                pos += n as u64;
            }
            Ok(())
        })?;
        disk.identity = cid.map(crate::Identity::Vmdk);
        Ok(disk)
    }
}
