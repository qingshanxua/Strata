//! ISO 9660 and Joliet logical sectors (non-raw CD images).
use super::*;
pub(super) struct Iso {
    block: u64,
    root: u64,
    size: u64,
    joliet: bool,
}
fn both32(b: &[u8], i: usize) -> io::Result<u64> {
    let v = le32(b, i);
    require(
        v == u32::from_be_bytes(b[i + 4..i + 8].try_into().unwrap()),
        "ISO 字段双端序数值不匹配",
    )?;
    Ok(v as u64)
}
fn text(b: &[u8], joliet: bool) -> String {
    if !joliet {
        return utf8(b).trim_end().to_string();
    }
    let units: Vec<_> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|v| u16::from_be_bytes([v[0], v[1]]))
        .take_while(|v| *v != 0)
        .collect();
    String::from_utf16_lossy(&units).trim_end().to_string()
}
fn record(b: &[u8], block: u64) -> io::Result<(u64, u64)> {
    require(
        b.len() >= 34 && b[0] >= 34 && b[0] as usize <= b.len(),
        "ISO 目录记录损坏",
    )?;
    Ok(((both32(b, 2)? + b[1] as u64) * block, both32(b, 10)?))
}
pub(super) fn open<R: Read + Seek>(s: &mut Source<'_, R>) -> io::Result<(Iso, VolumeInfo)> {
    let mut selected = None;
    let mut joliet = false;
    for n in 16..80 {
        if (n + 1) * 2048 > s.part.len {
            break;
        }
        let v = s.read(n * 2048, 2048)?;
        if &v[1..6] != b"CD001" || v[0] == 255 {
            break;
        }
        if v[0] == 2 && matches!(&v[88..91], b"%/@" | b"%/C" | b"%/E") {
            joliet = true;
            selected = Some(v);
            break;
        }
        if v[0] == 1 {
            selected = Some(v);
        }
    }
    let v = selected.ok_or_else(|| invalid("ISO 主卷描述符缺失"))?;
    let block = le16(&v, 128) as u64;
    require(matches!(block, 512 | 1024 | 2048), "ISO 逻辑块大小异常")?;
    let bytes = both32(&v, 80)? * block;
    s.part = s.part.within(bytes)?;
    let (root, size) = record(&v[156..], block)?;
    s.part.abs(root, size)?;
    let info = VolumeInfo {
        fs: if joliet {
            "ISO 9660 / Joliet"
        } else {
            "ISO 9660"
        }
        .into(),
        label: text(&v[40..72], joliet),
        bytes,
        block_size: block as u32,
        details: vec![
            ("根目录位置（卷内）".into(), root.to_string()),
            ("逻辑块数".into(), (bytes / block).to_string()),
        ],
    };
    Ok((
        Iso {
            block,
            root,
            size,
            joliet,
        },
        info,
    ))
}

impl Iso {
    pub fn scan<R: Read + Seek>(&mut self, s: &mut Source<'_, R>) -> io::Result<()> {
        if s.opt.include_deleted {
            s.warn("ISO 9660 仅浏览现有目录，无删除标记");
        }
        let mut pending = VecDeque::from([(self.root, self.size, String::new(), 0usize)]);
        let mut seen = HashSet::new();
        while let Some((start, size, path, depth)) = pending.pop_front() {
            if !seen.insert(start) {
                continue;
            }
            let mut pos = 0;
            let mut previous: Option<(String, Map)> = None;
            while pos < size {
                let n = (size - pos).min(2048) as usize;
                let raw = s.read(start + pos, n)?;
                let mut i = 0;
                while i < n && raw[i] != 0 {
                    let len = raw[i] as usize;
                    if len < 34 || i + len > n {
                        s.truncate("ISO 目录槽长度异常");
                        break;
                    }
                    let b = &raw[i..i + len];
                    let meta = s.part.abs(start + pos + i as u64, len as u64)?;
                    i += len;
                    let name_len = b[32] as usize;
                    if name_len == 0 || name_len + 33 > len || (name_len == 1 && b[33] <= 1) {
                        continue;
                    }
                    let id = text(&b[33..33 + name_len], self.joliet);
                    let id = id
                        .rsplit_once(';')
                        .filter(|(_, n)| n.parse::<u16>().is_ok())
                        .map_or(id.as_str(), |(a, _)| a);
                    let Some(name) = component(id.trim_end_matches('.')) else {
                        continue;
                    };
                    let (off, bytes) = match record(b, self.block) {
                        Ok(v) => v,
                        Err(e) => {
                            s.skip("ISO 目录", e)?;
                            continue;
                        }
                    };
                    if let Err(e) = s.part.abs(off, bytes) {
                        s.skip(&name, e)?;
                        continue;
                    }
                    let dir = b[25] & 2 != 0;
                    let mut map = Map::new(s.opt.max_fragments);
                    if let Some((last, cont)) = previous.take() {
                        if last != name || dir {
                            s.truncate("ISO 多段文件的后续记录缺失");
                        } else {
                            map = cont;
                        }
                    }
                    if b[26] != 0 || b[27] != 0 {
                        s.truncate("ISO 交错存储记录已跳过");
                        continue;
                    }
                    map.disk(s.part, off, bytes)?;
                    if b[25] & 128 != 0 {
                        previous = Some((name, map));
                        continue;
                    }
                    let full = format!("{path}/{name}");
                    let total = map.mapped;
                    let mut entry = Entry::new(
                        full.clone(),
                        dir,
                        false,
                        if dir { 0 } else { total },
                        Some(meta),
                    );
                    entry.attributes =
                        dos_attributes((b[25] & 1) as u32 * 2 + if dir { 0x10 } else { 0 });
                    entry.modified = date(
                        1900 + b[18] as i64,
                        b[19] as u32,
                        b[20] as u32,
                        b[21] as u32,
                        b[22] as u32,
                        b[23] as u32,
                    );
                    if dir {
                        entry.offset = Some(s.part.abs(off, bytes)?);
                        if s.depth(depth + 1) {
                            pending.push_back((off, bytes, full, depth + 1));
                        }
                    } else {
                        entry.set_data(map.finish(total)?);
                    }
                    s.push(entry)?;
                }
                pos += n as u64;
            }
            if previous.is_some() {
                s.truncate("ISO 多段文件记录未闭合");
            }
        }
        Ok(())
    }
}
