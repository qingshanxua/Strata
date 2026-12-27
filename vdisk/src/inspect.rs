//! Offline virtual disk metadata inspection, snapshot table decoding,
//! user-supplied differencing chain resolution, and chain flattening.
//!
//! Security boundary: embedded parent/backing paths inside container headers
//! are NEVER opened from the host filesystem. Chain resolution operates solely
//! over file handles explicitly supplied by the caller.
use crate::{mapped::Source, util::*, writer, Disk, Format};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub vm_state_size: u64,
    pub date_sec: u32,
    pub date_nsec: u32,
    pub vm_clock_nsec: u64,
    pub l1_offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInfo {
    pub format: Format,
    pub virtual_size: u64,
    pub physical_size: u64,
    pub sector_size: u32,
    pub is_differencing: bool,
    pub self_id: Option<String>,
    pub parent_id: Option<String>,
    /// Additional linkage IDs accepted when matching a parent (e.g. VHDX parent_linkage2).
    pub alt_parent_ids: Vec<String>,
    /// Display-only hint stripped to a safe filename component; never opened automatically.
    pub parent_hint: Option<String>,
    pub backing_format: Option<String>,
    pub snapshots: Vec<SnapshotInfo>,
    pub description: String,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainNode {
    pub input_index: usize,
    pub label: String,
    pub info: ContainerInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedChain {
    /// Ordered from oldest base (index 0) to newest differencing leaf (last).
    pub ordered: Vec<ChainNode>,
    pub depth: usize,
    pub format: Format,
    pub virtual_size: u64,
    pub sector_size: u32,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlattenReport {
    pub source_layers: usize,
    pub source_format: Format,
    pub output_format: Format,
    pub virtual_size: u64,
    pub output_bytes: u64,
    pub sector_size: u32,
}

fn sanitize_hint(raw: &str) -> Option<String> {
    let base = raw
        .trim()
        .trim_matches('\0')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    if base.is_empty() {
        None
    } else {
        Some(base)
    }
}

fn fmt_uuid_be(raw: &[u8]) -> Option<String> {
    if raw.len() != 16 || zeros(raw) {
        return None;
    }
    Some(Uuid::from_bytes(raw.try_into().ok()?).to_string())
}

fn fmt_uuid_le(raw: &[u8]) -> Option<String> {
    if raw.len() != 16 || zeros(raw) {
        return None;
    }
    Some(Uuid::from_bytes_le(raw.try_into().ok()?).to_string())
}

fn decode_utf16_be(raw: &[u8]) -> String {
    let words: Vec<u16> = raw
        .chunks_exact(2)
        .map(|b| be16(b, 0))
        .take_while(|&w| w != 0)
        .collect();
    String::from_utf16_lossy(&words)
}

fn decode_utf16_le(raw: &[u8]) -> String {
    let words: Vec<u16> = raw
        .chunks_exact(2)
        .map(|b| le16(b, 0))
        .take_while(|&w| w != 0)
        .collect();
    String::from_utf16_lossy(&words)
}

fn xml_tag_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let after_open = &xml[start + open.len()..];
    let gt = after_open.find('>')?;
    let body = &after_open[gt + 1..];
    let end = body.find(&close)?;
    Some(body[..end].trim())
}

fn inspect_parallels_xml(text: &str, physical_size: u64) -> io::Result<ContainerInfo> {
    let sectors = xml_tag_value(text, "Disk_size")
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| bad("Parallels DiskDescriptor.xml 缺少有效 Disk_size"))?;
    let sector_size = xml_tag_value(text, "LogicSectorSize")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&s| matches!(s, 512 | 4096))
        .unwrap_or(512);
    let block_sectors = xml_tag_value(text, "Blocksize")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(2048);
    let virtual_size = times(sectors, u64::from(sector_size))?;

    let mut snapshots = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("<Shot>") {
        let after = &rest[pos + 6..];
        let Some(end) = after.find("</Shot>") else {
            break;
        };
        let block = &after[..end];
        let guid = xml_tag_value(block, "GUID")
            .unwrap_or("")
            .trim_matches(['{', '}'])
            .to_string();
        let parent = xml_tag_value(block, "ParentGUID")
            .map(|s| s.trim_matches(['{', '}']).to_string())
            .filter(|s| !s.is_empty() && !s.chars().all(|c| c == '0' || c == '-'));
        let name = xml_tag_value(block, "Name")
            .unwrap_or(&guid)
            .to_string();
        if !guid.is_empty() && snapshots.len() < 256 {
            snapshots.push(SnapshotInfo {
                id: guid,
                name,
                parent_id: parent,
                vm_state_size: 0,
                date_sec: 0,
                date_nsec: 0,
                vm_clock_nsec: 0,
                l1_offset: 0,
            });
        }
        rest = &after[end + 7..];
    }

    let mut notes = vec![
        format!("Parallels DiskDescriptor.xml · 块大小 {} KiB", block_sectors / 2),
        "仅解析只读描述符与快照拓扑，不自动打开外部数据文件".into(),
    ];
    if !snapshots.is_empty() {
        notes.push(format!("描述符记录 {} 个快照节点", snapshots.len()));
    }
    Ok(ContainerInfo {
        format: Format::Parallels,
        virtual_size,
        physical_size,
        sector_size,
        is_differencing: snapshots.len() > 1,
        self_id: snapshots.last().map(|s| s.id.clone()),
        parent_id: snapshots.last().and_then(|s| s.parent_id.clone()),
        alt_parent_ids: Vec::new(),
        parent_hint: None,
        backing_format: None,
        snapshots,
        description: format!(
            "Parallels DiskDescriptor.xml · {} B · {} B/扇区",
            virtual_size, sector_size
        ),
        notes,
    })
}

fn inspect_vhd(src: &mut Source, footer: &[u8]) -> io::Result<ContainerInfo> {
    let size = be64(footer, 48);
    let kind = be32(footer, 60);
    let self_id = fmt_uuid_be(&footer[68..84]);
    let format = if kind == 2 {
        Format::VhdFixed
    } else {
        Format::VhdDynamic
    };
    let mut is_differencing = kind == 4;
    let mut parent_id = None;
    let mut parent_hint = None;
    let mut notes = Vec::new();
    let description = match kind {
        2 => "VHD · 固定分配".to_string(),
        3 | 4 => {
            let header_at = be64(footer, 16);
            if header_at >= 512 && header_at + 1024 <= src.len {
                let header = src.get(header_at, 1024)?;
                if &header[..8] == b"cxsparse" {
                    let block = u64::from(be32(&header, 32));
                    if kind == 4 {
                        is_differencing = true;
                        parent_id = fmt_uuid_be(&header[40..56]);
                        parent_hint = sanitize_hint(&decode_utf16_be(&header[64..576]));
                        notes.push("差分 VHD，按 Parent Unique ID 匹配父盘".into());
                    }
                    format!(
                        "VHD · {} · {} KiB/块",
                        if kind == 4 { "差分" } else { "动态" },
                        block / KIB
                    )
                } else {
                    "VHD · 动态头异常".to_string()
                }
            } else {
                "VHD · 动态头越界".to_string()
            }
        }
        _ => "VHD · 未知类型".to_string(),
    };
    Ok(ContainerInfo {
        format,
        virtual_size: size,
        physical_size: src.len,
        sector_size: 512,
        is_differencing,
        self_id,
        parent_id,
        alt_parent_ids: Vec::new(),
        parent_hint,
        backing_format: None,
        snapshots: Vec::new(),
        description,
        notes,
    })
}

fn vhdx_crc_valid(buf: &mut [u8], magic: &[u8; 4]) -> bool {
    if buf.len() < 8 || &buf[..4] != magic {
        return false;
    }
    let old = le32(buf, 4);
    p32(buf, 4, 0);
    let ok = crc32c(buf) == old;
    p32(buf, 4, old);
    ok
}

fn inspect_vhdx(src: &mut Source) -> io::Result<ContainerInfo> {
    const SLOT: u64 = 64 * KIB;
    let mut h1 = src.get(SLOT, 4096)?;
    let mut h2 = src.get(2 * SLOT, 4096)?;
    let header = match (
        vhdx_crc_valid(&mut h1, b"head"),
        vhdx_crc_valid(&mut h2, b"head"),
    ) {
        (true, true) => {
            if le64(&h1, 8) >= le64(&h2, 8) {
                h1
            } else {
                h2
            }
        }
        (true, false) => h1,
        (false, true) => h2,
        (false, false) => return Err(bad("VHDX 两个文件头均校验失败")),
    };
    let self_id = fmt_uuid_le(&header[32..48]);
    let mut notes = Vec::new();
    if !zeros(&header[48..64]) {
        notes.push("检测到未回放的 VHDX 日志（LogGuid 非零），只读打开将被拒绝".into());
    }
    let mut r1 = src.get(3 * SLOT, SLOT)?;
    let mut r2 = src.get(4 * SLOT, SLOT)?;
    let rtable = if vhdx_crc_valid(&mut r1, b"regi") {
        r1
    } else if vhdx_crc_valid(&mut r2, b"regi") {
        r2
    } else {
        return Err(bad("VHDX 区域表校验失败"));
    };
    let meta_guid = Uuid::from_u128(0x8b7ca206_4790_4b9a_b8fe_575f050f886e).to_bytes_le();
    let count = (le32(&rtable, 8) as usize).min(2047);
    let mut meta_region = None;
    for entry in rtable[16..].chunks_exact(32).take(count) {
        if entry[..16] == meta_guid {
            meta_region = Some((le64(entry, 16), u64::from(le32(entry, 24))));
            break;
        }
    }
    let (meta_off, meta_len) = meta_region.ok_or_else(|| bad("VHDX 缺少元数据区域"))?;
    let mtable = src.get(meta_off, SLOT)?;
    ensure(&mtable[..8] == b"metadata", "VHDX 元数据表签名无效")?;
    let mcount = (le16(&mtable, 10) as usize).min(2047);

    let g_param = Uuid::from_u128(0xcaa16737_fa36_4d43_b3b6_33f0aa44e76b).to_bytes_le();
    let g_size = Uuid::from_u128(0x2fa54224_cd1b_4876_b211_5dbed83bf4b8).to_bytes_le();
    let g_lss = Uuid::from_u128(0x8141bf1d_a96f_4709_ba47_f233a8faab5f).to_bytes_le();
    let g_parent = Uuid::from_u128(0xa8d35f2d_b30b_454d_abf7_d3d84834ab0c).to_bytes_le();

    let (mut block, mut size, mut sector, mut fixed, mut child) = (0u64, 0u64, 512u32, false, false);
    let mut parent_id = None;
    let mut alt_parent_ids = Vec::new();
    let mut parent_hint = None;

    for entry in mtable[32..].chunks_exact(32).take(mcount) {
        let item = &entry[..16];
        let start = u64::from(le32(entry, 16));
        let len = u64::from(le32(entry, 20));
        if len == 0 || start.saturating_add(len) > meta_len || len > MIB {
            continue;
        }
        let val = src.get(meta_off + start, len)?;
        if item == g_param && val.len() >= 8 {
            block = u64::from(le32(&val, 0));
            fixed = le32(&val, 4) & 1 != 0;
            child = le32(&val, 4) & 2 != 0;
        } else if item == g_size && val.len() >= 8 {
            size = le64(&val, 0);
        } else if item == g_lss && val.len() >= 4 {
            sector = le32(&val, 0);
        } else if item == g_parent && val.len() >= 20 {
            let pcount = le16(&val, 18) as usize;
            let tend = 20 + pcount * 12;
            if tend <= val.len() {
                for i in 0..pcount {
                    let e = 20 + i * 12;
                    let ks = le32(&val, e) as usize;
                    let vs = le32(&val, e + 4) as usize;
                    let kl = le16(&val, e + 8) as usize;
                    let vl = le16(&val, e + 10) as usize;
                    if ks + kl > val.len() || vs + vl > val.len() {
                        continue;
                    }
                    let k = decode_utf16_le(&val[ks..ks + kl]);
                    let v = decode_utf16_le(&val[vs..vs + vl]);
                    match k.as_str() {
                        "parent_linkage" => {
                            if let Ok(u) = Uuid::parse_str(v.trim()) {
                                if !u.is_nil() {
                                    parent_id = Some(u.to_string());
                                }
                            }
                        }
                        "parent_linkage2" => {
                            if let Ok(u) = Uuid::parse_str(v.trim()) {
                                if !u.is_nil() {
                                    alt_parent_ids.push(u.to_string());
                                }
                            }
                        }
                        "relative_path" | "absolute_win32_path" if parent_hint.is_none() => {
                            parent_hint = sanitize_hint(&v);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let kind = if child {
        "差分"
    } else if fixed {
        "固定"
    } else {
        "动态"
    };
    Ok(ContainerInfo {
        format: Format::Vhdx,
        virtual_size: size,
        physical_size: src.len,
        sector_size: sector,
        is_differencing: child,
        self_id,
        parent_id,
        alt_parent_ids,
        parent_hint,
        backing_format: None,
        snapshots: Vec::new(),
        description: format!("VHDX · {kind} · {} MiB/块 · {sector} B/扇区", block / MIB),
        notes,
    })
}

fn inspect_qcow2(src: &mut Source) -> io::Result<ContainerInfo> {
    let h = src.get(0, src.len.min(104))?;
    ensure(h.len() >= 72, "QCOW2 文件头截断")?;
    let ver = be32(&h, 4);
    let backing_off = be64(&h, 8);
    let backing_len = be32(&h, 16);
    let cluster = 1u64 << be32(&h, 20).min(24);
    let size = be64(&h, 24);
    let crypt = be32(&h, 32);
    let nb_snapshots = be32(&h, 60) as usize;
    let snap_off = be64(&h, 64);
    let is_differencing = backing_off != 0 || backing_len != 0;
    let mut notes = Vec::new();
    if crypt != 0 {
        notes.push("QCOW2 已启用加密，需先解锁导出".into());
    }
    let header_len = if ver >= 3 && h.len() >= 104 {
        u64::from(be32(&h, 100))
    } else {
        72
    };
    let mut parent_hint = None;
    let mut backing_format = None;
    if is_differencing && backing_len > 0 && backing_len <= 1024 && backing_off + u64::from(backing_len) <= src.len {
        let raw_name = src.get(backing_off, u64::from(backing_len))?;
        parent_hint = sanitize_hint(&String::from_utf8_lossy(&raw_name));
        if backing_off > header_len && backing_off - header_len <= 65536 {
            let ext = src.get(header_len, backing_off - header_len)?;
            let mut cur = 0usize;
            while cur + 8 <= ext.len() {
                let kind = be32(&ext, cur);
                let len = be32(&ext, cur + 4) as usize;
                if kind == 0 {
                    break;
                }
                cur += 8;
                if cur + len > ext.len() {
                    break;
                }
                if kind == 0xe2792aca {
                    backing_format = Some(String::from_utf8_lossy(&ext[cur..cur + len]).into_owned());
                }
                cur += len.next_multiple_of(8);
            }
        }
        notes.push("QCOW2 格式不记录父盘 UUID，差分链匹配需核对父盘内容".into());
    }

    // Parse internal QCOW2 snapshot table when present.
    let mut snapshots = Vec::new();
    if nb_snapshots > 0 && snap_off >= cluster && snap_off < src.len {
        let mut cursor = snap_off;
        for _ in 0..nb_snapshots.min(256) {
            if cursor + 40 > src.len {
                notes.push("QCOW2 内部快照表提前截断".into());
                break;
            }
            let sh = src.get(cursor, 40)?;
            let l1_offset = be64(&sh, 0);
            let id_len = be16(&sh, 12) as u64;
            let name_len = be16(&sh, 14) as u64;
            let date_sec = be32(&sh, 16);
            let date_nsec = be32(&sh, 20);
            let vm_clock_nsec = be64(&sh, 24);
            let vm_state_size_32 = u64::from(be32(&sh, 32));
            let extra_len = u64::from(be32(&sh, 36));
            let total_entry = 40u64
                .saturating_add(extra_len)
                .saturating_add(id_len)
                .saturating_add(name_len);
            if total_entry > 65536 || cursor + total_entry > src.len {
                notes.push("QCOW2 内部快照条目长度越界".into());
                break;
            }
            let vm_state_size = if extra_len >= 8 {
                let extra = src.get(cursor + 40, 8)?;
                be64(&extra, 0)
            } else {
                vm_state_size_32
            };
            let id_bytes = if id_len > 0 {
                src.get(cursor + 40 + extra_len, id_len)?
            } else {
                Vec::new()
            };
            let name_bytes = if name_len > 0 {
                src.get(cursor + 40 + extra_len + id_len, name_len)?
            } else {
                Vec::new()
            };
            snapshots.push(SnapshotInfo {
                id: String::from_utf8_lossy(&id_bytes).into_owned(),
                name: String::from_utf8_lossy(&name_bytes).into_owned(),
                parent_id: None,
                vm_state_size,
                date_sec,
                date_nsec,
                vm_clock_nsec,
                l1_offset,
            });
            cursor = cursor.saturating_add(total_entry.next_multiple_of(8));
        }
    }

    Ok(ContainerInfo {
        format: Format::Qcow2,
        virtual_size: size,
        physical_size: src.len,
        sector_size: 512,
        is_differencing,
        self_id: None,
        parent_id: None,
        alt_parent_ids: Vec::new(),
        parent_hint,
        backing_format,
        snapshots,
        description: format!("QCOW2 v{ver} · {cluster} B/簇"),
        notes,
    })
}

fn parse_vmdk_descriptor_text(text: &str) -> (Option<String>, Option<String>, Option<String>, Option<String>, u64, usize) {
    let mut cid = None;
    let mut parent_cid = None;
    let mut parent_hint = None;
    let mut create_type = None;
    let mut total_sectors = 0u64;
    let mut extents = 0usize;
    for raw_line in text.lines() {
        let line = raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let k = key.trim();
            let v = val.trim().trim_matches('"');
            if k.eq_ignore_ascii_case("CID") {
                if let Ok(id) = u32::from_str_radix(v, 16) {
                    cid = Some(format!("{id:08x}"));
                }
            } else if k.eq_ignore_ascii_case("parentCID") {
                if let Ok(id) = u32::from_str_radix(v, 16) {
                    if id != u32::MAX {
                        parent_cid = Some(format!("{id:08x}"));
                    }
                }
            } else if k.eq_ignore_ascii_case("parentFileNameHint") {
                parent_hint = sanitize_hint(v);
            } else if k.eq_ignore_ascii_case("createType") {
                create_type = Some(v.to_string());
            }
        } else {
            let mut words = line.split_ascii_whitespace();
            if matches!(words.next(), Some("RW" | "RDONLY")) {
                if let Some(secs) = words.next().and_then(|s| s.parse::<u64>().ok()) {
                    total_sectors = total_sectors.saturating_add(secs);
                    extents += 1;
                }
            }
        }
    }
    (cid, parent_cid, parent_hint, create_type, total_sectors, extents)
}

fn inspect_vmdk_sparse(src: &mut Source) -> io::Result<ContainerInfo> {
    let mut h = src.get(0, 512)?;
    if le64(&h, 56) == u64::MAX && src.len >= 1536 {
        let f = src.get(src.len - 1024, 512)?;
        if &f[..4] == b"KDMV" {
            h = f;
        }
    }
    let total = times(le64(&h, 12), 512)?;
    let grain = times(le64(&h, 20), 512)?;
    let desc_off = times(le64(&h, 28), 512)?;
    let desc_len = times(le64(&h, 36), 512)?;
    let compression = le16(&h, 77);
    let mut cid = None;
    let mut parent_cid = None;
    let mut parent_hint = None;
    let mut create_type = None;
    if desc_off > 0 && desc_len > 0 && desc_len <= MIB && desc_off + desc_len <= src.len {
        let raw = src.get(desc_off, desc_len)?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let text = String::from_utf8_lossy(&raw[..end]);
        let parsed = parse_vmdk_descriptor_text(&text);
        cid = parsed.0;
        parent_cid = parsed.1;
        parent_hint = parsed.2;
        create_type = parsed.3;
    }
    let mut notes = Vec::new();
    if let Some(ct) = create_type {
        notes.push(format!("createType={ct}"));
    }
    let mode = if compression == 1 { "流式压缩" } else { "稀疏" };
    Ok(ContainerInfo {
        format: Format::Vmdk,
        virtual_size: total,
        physical_size: src.len,
        sector_size: 512,
        is_differencing: parent_cid.is_some(),
        self_id: cid,
        parent_id: parent_cid,
        alt_parent_ids: Vec::new(),
        parent_hint,
        backing_format: None,
        snapshots: Vec::new(),
        description: format!("VMDK · {mode} · {} KiB/粒度", grain / KIB),
        notes,
    })
}

fn inspect_vmdk_descriptor(src: &mut Source) -> io::Result<ContainerInfo> {
    ensure(src.len <= MIB, "VMDK 文本描述符超过 1 MiB")?;
    let raw = src.get(0, src.len)?;
    let text = String::from_utf8_lossy(&raw);
    let (cid, parent_cid, parent_hint, create_type, sectors, extents) =
        parse_vmdk_descriptor_text(&text);
    let ct = create_type.unwrap_or_else(|| "descriptor".into());
    Ok(ContainerInfo {
        format: Format::Vmdk,
        virtual_size: sectors.saturating_mul(512),
        physical_size: src.len,
        sector_size: 512,
        is_differencing: parent_cid.is_some(),
        self_id: cid,
        parent_id: parent_cid,
        alt_parent_ids: Vec::new(),
        parent_hint,
        backing_format: None,
        snapshots: Vec::new(),
        description: format!("VMDK 描述符 · {ct} · {extents} 个区段"),
        notes: vec!["文本描述符需要配合显式数据分片打开".into()],
    })
}

fn inspect_vdi(src: &mut Source) -> io::Result<ContainerInfo> {
    let h = src.get(0, 456)?;
    let typ = le32(&h, 76);
    let sector = le32(&h, 360);
    let size = le64(&h, 368);
    let entries = le32(&h, 384);
    let allocated = le32(&h, 388);
    let is_differencing = matches!(typ, 3 | 4);
    let base_uuid = fmt_uuid_le(&h[392..408]);
    let mod_uuid = fmt_uuid_le(&h[408..424]);
    let self_id = match (base_uuid, mod_uuid) {
        (Some(b), Some(m)) => Some(format!("{b}/{m}")),
        (Some(b), None) => Some(b),
        _ => None,
    };
    let p_base = fmt_uuid_le(&h[424..440]);
    let p_mod = fmt_uuid_le(&h[440..456]);
    let parent_id = match (p_base.clone(), p_mod) {
        (Some(b), Some(m)) => Some(format!("{b}/{m}")),
        (Some(b), None) => Some(b),
        _ => None,
    };
    let mut alt_parent_ids = Vec::new();
    if let Some(b) = p_base {
        if parent_id.as_deref() != Some(b.as_str()) {
            alt_parent_ids.push(b);
        }
    }
    let kind = match typ {
        1 => "动态分配",
        2 => "固定分配",
        3 | 4 => "差分",
        _ => "未知",
    };
    Ok(ContainerInfo {
        format: Format::Vdi,
        virtual_size: size,
        physical_size: src.len,
        sector_size: if matches!(sector, 512 | 4096) { sector } else { 512 },
        is_differencing,
        self_id,
        parent_id,
        alt_parent_ids,
        parent_hint: None,
        backing_format: None,
        snapshots: Vec::new(),
        description: format!("VDI · {kind} · {allocated}/{entries} 块已分配"),
        notes: Vec::new(),
    })
}

fn inspect_parallels_hds(src: &mut Source) -> io::Result<ContainerInfo> {
    let h = src.get(0, 64)?;
    let extended = &h[..16] == b"WithouFreSpacExt";
    let block = u64::from(le32(&h, 28)) * 512;
    let sectors = if extended {
        le64(&h, 36)
    } else {
        u64::from(le32(&h, 36))
    };
    let size = times(sectors, 512)?;
    Ok(ContainerInfo {
        format: Format::Parallels,
        virtual_size: size,
        physical_size: src.len,
        sector_size: 512,
        is_differencing: false,
        self_id: None,
        parent_id: None,
        alt_parent_ids: Vec::new(),
        parent_hint: None,
        backing_format: None,
        snapshots: Vec::new(),
        description: format!("Parallels · 单文件 · {} KiB/块", block / KIB),
        notes: Vec::new(),
    })
}

/// Inspect a virtual disk container (or Parallels DiskDescriptor.xml / VMDK descriptor)
/// without following any external paths. Restores the file cursor to offset 0.
pub fn inspect_file(file: &mut File) -> io::Result<ContainerInfo> {
    file.seek(SeekFrom::Start(0))?;
    let cloned = file.try_clone()?;
    let mut src = Source::new(cloned)?;
    let front = src.get(0, src.len.min(512))?;
    let end = if src.len >= 512 {
        src.get(src.len - 512, 512)?
    } else {
        Vec::new()
    };
    let res = if end.starts_with(b"conectix") && crate::vhd::valid_footer(&end) {
        inspect_vhd(&mut src, &end)
    } else if front.starts_with(b"vhdxfile") {
        inspect_vhdx(&mut src)
    } else if front.starts_with(b"QFI\xfb") {
        inspect_qcow2(&mut src)
    } else if front.starts_with(b"KDMV") {
        inspect_vmdk_sparse(&mut src)
    } else if front.starts_with(b"# Disk DescriptorFile") {
        inspect_vmdk_descriptor(&mut src)
    } else if front.starts_with(b"WithouFreSpacExt") || front.starts_with(b"WithoutFreeSpace") {
        inspect_parallels_hds(&mut src)
    } else if front.len() >= 68 && le32(&front, 64) == 0xbeda107f {
        inspect_vdi(&mut src)
    } else if front.starts_with(b"conectix") && crate::vhd::valid_footer(&front) {
        inspect_vhd(&mut src, &front)
    } else if src.len <= MIB
        && (front.starts_with(b"<?xml") || front.starts_with(b"<Parallels_disk_image"))
    {
        let raw = src.get(0, src.len)?;
        let text = String::from_utf8_lossy(&raw);
        if text.contains("<Parallels_disk_image") {
            inspect_parallels_xml(&text, src.len)
        } else {
            Ok(ContainerInfo {
                format: Format::Raw,
                virtual_size: src.len,
                physical_size: src.len,
                sector_size: 512,
                is_differencing: false,
                self_id: None,
                parent_id: None,
                alt_parent_ids: Vec::new(),
                parent_hint: None,
                backing_format: None,
                snapshots: Vec::new(),
                description: "原始扇区镜像".into(),
                notes: Vec::new(),
            })
        }
    } else {
        Ok(ContainerInfo {
            format: Format::Raw,
            virtual_size: src.len,
            physical_size: src.len,
            sector_size: 512,
            is_differencing: false,
            self_id: None,
            parent_id: None,
            alt_parent_ids: Vec::new(),
            parent_hint: None,
            backing_format: None,
            snapshots: Vec::new(),
            description: "原始扇区镜像".into(),
            notes: Vec::new(),
        })
    };
    file.seek(SeekFrom::Start(0))?;
    res
}

fn match_parent_index(
    child_idx: usize,
    nodes: &[ChainNode],
    warnings: &mut Vec<String>,
) -> io::Result<usize> {
    let child = &nodes[child_idx].info;
    // 1. Strong cryptographic/UUID/CID identity match (VHD / VHDX / VMDK / VDI).
    if let Some(pid) = &child.parent_id {
        let mut matches = Vec::new();
        for (i, cand) in nodes.iter().enumerate() {
            if i == child_idx {
                continue;
            }
            let Some(sid) = &cand.info.self_id else {
                continue;
            };
            let direct = sid == pid
                || child.alt_parent_ids.iter().any(|alt| alt == sid)
                // VDI parent with zeroed modification UUID matches base UUID prefix.
                || (child.format == Format::Vdi
                    && !pid.contains('/')
                    && sid.split('/').next() == Some(pid.as_str()));
            if direct {
                matches.push(i);
            }
        }
        return match matches.len() {
            1 => Ok(matches[0]),
            0 => Err(bad(format!(
                "差分盘「{}」缺少匹配的父盘（需要父盘标识 {pid}{}）",
                nodes[child_idx].label,
                child
                    .parent_hint
                    .as_deref()
                    .map(|h| format!("，提示名 {h}"))
                    .unwrap_or_default()
            ))),
            _ => Err(bad(format!(
                "差分盘「{}」匹配到多个相同标识的候选父盘，请去除重复文件",
                nodes[child_idx].label
            ))),
        };
    }

    // 2. QCOW2 backing hint match strictly inside caller-provided candidates.
    if child.format == Format::Qcow2 {
        let mut matches = Vec::new();
        if let Some(hint) = &child.parent_hint {
            for (i, cand) in nodes.iter().enumerate() {
                if i == child_idx {
                    continue;
                }
                let cand_base = sanitize_hint(&cand.label).unwrap_or_default();
                if cand_base.eq_ignore_ascii_case(hint) {
                    matches.push(i);
                }
            }
        }
        if matches.len() == 1 {
            warnings.push(format!(
                "QCOW2「{}」不含父盘指纹，已在候选集合内按文件名提示匹配「{}」",
                nodes[child_idx].label, nodes[matches[0]].label
            ));
            return Ok(matches[0]);
        }
        // Fallback for 2-file QCOW2 chain with exactly one non-differencing base.
        if nodes.len() == 2 {
            let other = 1 - child_idx;
            if !nodes[other].info.is_differencing {
                warnings.push(format!(
                    "QCOW2「{}」按唯一基准盘匹配「{}」，请人工核对内容",
                    nodes[child_idx].label, nodes[other].label
                ));
                return Ok(other);
            }
        }
        return Err(bad(format!(
            "QCOW2 差分盘「{}」无法在候选文件中唯一确定父盘{}",
            nodes[child_idx].label,
            child
                .parent_hint
                .as_deref()
                .map(|h| format!("（提示名 {h}）"))
                .unwrap_or_default()
        )));
    }

    Err(bad(format!(
        "差分盘「{}」缺少可用的父盘标识信息",
        nodes[child_idx].label
    )))
}

/// Automatically order and open a differencing chain from a caller-supplied
/// set of local image files (in any order). Never opens external paths.
pub fn resolve_chain(candidates: Vec<(String, File)>) -> io::Result<(ResolvedChain, Disk)> {
    ensure(
        (1..=32).contains(&candidates.len()),
        "差分链候选文件数量应为 1 至 32 个",
    )?;
    let mut files: Vec<Option<File>> = Vec::with_capacity(candidates.len());
    let mut nodes: Vec<ChainNode> = Vec::with_capacity(candidates.len());
    for (idx, (label, mut file)) in candidates.into_iter().enumerate() {
        let info = inspect_file(&mut file)?;
        nodes.push(ChainNode {
            input_index: idx,
            label,
            info,
        });
        files.push(Some(file));
    }

    let roots: Vec<usize> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| !n.info.is_differencing)
        .map(|(i, _)| i)
        .collect();
    ensure(
        roots.len() == 1,
        if roots.is_empty() {
            "候选集合中缺少独立的基础父盘（全部为差分盘）"
        } else {
            "候选集合中存在多个独立基础父盘，请只选择同一条差分链的文件"
        },
    )?;
    let root = roots[0];
    let mut warnings = Vec::new();
    let mut child_of: HashMap<usize, usize> = HashMap::new();
    for i in 0..nodes.len() {
        if i == root {
            continue;
        }
        let parent = match_parent_index(i, &nodes, &mut warnings)?;
        ensure(
            child_of.insert(parent, i).is_none(),
            "检测到差分链分叉（同一父盘有多个子盘），请仅选择单条线性快照链",
        )?;
    }

    // Walk from base root down to leaf, guaranteeing acyclicity and full coverage.
    let mut order = Vec::with_capacity(nodes.len());
    let mut seen = HashSet::new();
    let mut cur = root;
    loop {
        ensure(seen.insert(cur), "检测到差分链循环引用")?;
        order.push(cur);
        match child_of.get(&cur) {
            Some(&next) => cur = next,
            None => break,
        }
    }
    ensure(
        order.len() == nodes.len(),
        "存在未接入主差分链的孤立差分镜像，请检查候选文件",
    )?;

    let mut disk = Disk::from_file(files[order[0]].take().unwrap())?;
    for &idx in &order[1..] {
        disk = Disk::with_parent(files[idx].take().unwrap(), disk)?;
    }
    let ordered: Vec<ChainNode> = order.into_iter().map(|i| nodes[i].clone()).collect();
    let chain = ResolvedChain {
        depth: ordered.len().saturating_sub(1),
        format: disk.format(),
        virtual_size: disk.len(),
        sector_size: disk.sector_size(),
        ordered,
        warnings,
    };
    Ok((chain, disk))
}

/// Resolve an unordered differencing chain and flatten it into a standalone
/// target virtual disk file of the chosen format.
pub fn flatten_chain(
    candidates: Vec<(String, File)>,
    out: &mut File,
    format: Format,
    name: &str,
    progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<FlattenReport> {
    let (chain, mut disk) = resolve_chain(candidates)?;
    let len = disk.len();
    let sector = disk.sector_size();
    writer::convert_with_sector(&mut disk, len, out, format, name, sector, progress)?;
    let output_bytes = out.metadata()?.len();
    Ok(FlattenReport {
        source_layers: chain.ordered.len(),
        source_format: chain.format,
        output_format: format,
        virtual_size: len,
        output_bytes,
        sector_size: sector,
    })
}
