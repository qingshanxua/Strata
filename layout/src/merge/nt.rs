//! NTFS joins are limited to clean, simple data trees. Compare every
//! live file with the MFT before trusting any directory listing. Unsupported
//! streams, links, metadata and security policies stop the whole operation.
use super::*;
use crate::format::NtDisk;
use fs_ntfs::{
    attr_io::{self, AttrType},
    block_io::BlockIo,
    mft_inventory::{self, InventoryCursor},
    mft_io::read_mft_record_io,
    read, sds, write,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Details {
    flags: u32,
    times: [u64; 4],
}

struct Access<'a, T> {
    r: &'a mut T,
    bytes: u64,
}
impl<T: Read + Seek> BlockIo for Access<'_, T> {
    fn read_exact_at(&mut self, start: u64, b: &mut [u8]) -> std::result::Result<(), String> {
        if start > self.bytes || b.len() as u64 > self.bytes - start {
            return Err("NTFS 读取越界".into());
        }
        self.r
            .seek(SeekFrom::Start(start))
            .and_then(|_| self.r.read_exact(b))
            .map_err(|e| e.to_string())
    }
    fn size(&self) -> u64 {
        self.bytes
    }
    fn write_all_at(&mut self, _: u64, _: &[u8]) -> std::result::Result<(), String> {
        Err("目录核查为只读".into())
    }
    fn can_sync(&self) -> bool {
        false
    }
}

// Compare actual descriptor bytes between volumes. Even the same numerical
// security id on two different volumes could name unrelated permissions.
pub(super) fn check(
    rw: &mut (impl Read + Write + Seek),
    offset: u64,
    bytes: u64,
    ss: u32,
    done: u64,
    total: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<Vec<u8>> {
    let mut r = Region::new(rw, offset, bytes);
    crate::ntfs::verify(&mut r, bytes, ss, done, total, cb)?;
    let mut dev = Access { r: &mut r, bytes };
    let sds =
        read::attribute_allocation_io(&mut dev, 9, AttrType::Data, Some("$SDS")).map_err(fail)?;
    ensure(
        sds.is_some_and(|v| v.data_size <= 16 << 20),
        "安全描述符表过大或缺失",
    )?;
    let sd = sds::file_descriptor_io(&mut dev, "/").map_err(fail)?;
    ensure(
        !sd.is_empty() && sd.len() <= 65536,
        "根目录权限记录长度异常",
    )?;
    Ok(sd)
}
fn records(dev: &mut impl BlockIo) -> Result<BTreeMap<u64, (u64, String, bool)>> {
    let mut table = BTreeMap::new();
    let mut cursor = InventoryCursor::START;
    let mut names = 0usize;
    loop {
        let entries = mft_inventory::inventory_batch_io(dev, cursor, 256).map_err(fail)?;
        ensure(entries.damaged_records.is_empty(), "文件记录存在损坏")?;
        for e in entries.entries {
            let id = e.record_number;
            if id < 16 {
                continue;
            }
            ensure(
                e.base_reference == 0 && !e.links_damaged && e.links.len() == 1,
                "有硬链接、短名称、扩展属性记录或目录异常，停止合并",
            )?;
            let link = &e.links[0];
            let parent = link.parent_reference & 0x0000_ffff_ffff_ffff;
            let name = String::from_utf16(&link.name).map_err(fail)?;
            if parent == 11 && matches!(name.as_str(), "$ObjId" | "$Quota" | "$Reparse") {
                continue;
            }
            ensure(
                link.namespace != 2
                    && !name.is_empty()
                    && !name.starts_with('$')
                    && !name.contains(['/', '\\']),
                "含特殊 NTFS 记录或保留名称",
            )?;
            names += name.len();
            ensure(
                names <= MAX_PATH_BYTES && table.len() < MAX_ITEMS,
                "目录过大",
            )?;
            ensure(
                table.insert(id, (parent, name, e.is_directory)).is_none(),
                "重复的文件记录",
            )?;
        }
        let Some(next) = entries.next else { break };
        ensure(
            next.next_record > cursor.next_record && next.next_record <= 2097152,
            "文件记录数量异常",
        )?;
        cursor = next;
    }
    Ok(table)
}

pub(super) fn walk(
    r: &mut (impl Read + Seek),
    bytes: u64,
    mut visit: impl FnMut(Vec<u8>, Item, &mut dyn FnMut(u64, &mut [u8]) -> Result<usize>) -> Result<()>,
) -> Result<()> {
    let mut dev = Access { r, bytes };
    let root = write::read_security_id_io(&mut dev, "/")
        .map_err(fail)?
        .filter(|id| *id != 0)
        .ok_or_else(|| bad("根目录没有有效权限引用"))?;
    let mut records = records(&mut dev)?;
    let mut dirs = vec![(read::ROOT_RECORD_NUMBER, String::new())];
    let mut path_bytes = 0;
    while let Some((parent, base)) = dirs.pop() {
        for entry in read::read_dir_entries(&mut dev, parent).map_err(fail)? {
            let id = entry.record_number;
            if id < 16 && parent == read::ROOT_RECORD_NUMBER {
                continue;
            }
            let (p, name, dir) = records
                .remove(&id)
                .ok_or_else(|| bad(format!("目录引用异常，记录 {id}")))?;
            ensure(
                p == parent && entry.name == name && dir == entry.is_dir,
                "目录与主文件表不匹配",
            )?;
            if parent == read::ROOT_RECORD_NUMBER {
                ensure(
                    !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "windows"
                            | "boot"
                            | "bootmgr"
                            | "efi"
                            | "hiberfil.sys"
                            | "pagefile.sys"
                            | "system volume information"
                            | "recovery"
                            | "program files"
                    ),
                    "存在系统目录或启动文件，请保留该卷",
                )?;
            }
            let path = format!("{base}/{name}");
            path_bytes += path.len();
            ensure(
                path_bytes <= MAX_PATH_BYTES && normalize(&path)? == path,
                "目录过深或存在非法路径",
            )?;
            let stat = read::read_stat(&mut dev, id).map_err(fail)?;
            ensure(
                stat.link_count == 1 && stat.is_dir == dir,
                "存在多个链接或文件类型冲突",
            )?;
            let si = write::read_si_full_io(&mut dev, &path).map_err(fail)?;
            let meta = si.v3.ok_or_else(|| bad("请使用标准 NTFS 3 数据卷"))?;
            ensure(
                si.maximum_versions == 0
                    && si.version_number == 0
                    && si.class_id == 0
                    && meta.owner_id == 0
                    && meta.security_id == root
                    && meta.quota == 0
                    && meta.usn == 0,
                "附加版本、权限、配额或更改日志存在差异",
            )?;
            let flags = stat.file_attributes;
            let transferable = write::file_attr::SETTABLE & !write::file_attr::OFFLINE;
            ensure(
                flags & !(transferable | if dir { 0x1000_0010 } else { 0 }) == 0,
                format!("非常规文件属性，{path}"),
            )?;
            let (_, rec) = read_mft_record_io(&mut dev, id).map_err(fail)?;
            let mut data = 0;
            for loc in attr_io::iter_attributes(&rec) {
                ensure(
                    attr_io::attribute_flags(&rec, &loc) == Some(0),
                    "存在加密、压缩或稀疏属性",
                )?;
                match loc.type_code {
                    0x10 | 0x30 if loc.name_length == 0 => (),
                    0x80 if !dir && loc.name_length == 0 => data += 1,
                    0x90 | 0xa0 | 0xb0 if dir && attr_io::attr_name_equals(&rec, &loc, "$I30") => {
                        ()
                    }
                    _ => return Err(bad(format!("有额外数据流、链接或不支持的属性，{path}"))),
                }
            }
            ensure(data == usize::from(!dir), "文件默认数据流数量异常")?;
            if dir {
                dirs.push((id, path.clone()));
            }
            let item = Item {
                directory: dir,
                size: if dir { 0 } else { stat.size },
                crc: 0,
                offset: 0,
                metadata: Metadata::default(),
                nt: Some(Details {
                    flags,
                    times: [
                        stat.created_nt,
                        stat.modified_nt,
                        stat.mft_modified_nt,
                        stat.accessed_nt,
                    ],
                }),
            };
            visit(path.into_bytes(), item, &mut |pos, out| {
                let value =
                    read::read_attribute_range(&mut dev, id, AttrType::Data, None, pos, out.len())
                        .map_err(fail)?;
                ensure(value.len() <= out.len(), "数据流长度异常")?;
                out[..value.len()].copy_from_slice(&value);
                Ok(value.len())
            })?;
        }
    }
    ensure(records.is_empty(), "存在目录树以外的 MFT 记录")
}

pub(super) fn apply(
    rw: &mut (impl Read + Write + Seek),
    offset: u64,
    bytes: u64,
    items: &Index,
    mut cb: impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let mut dev = NtDisk {
        region: Region::new(rw, offset, bytes),
        bytes,
    };
    for (i, (path, item)) in items.iter().rev().enumerate() {
        progress(&mut cb, i as u64, items.len() as u64)?;
        let meta = item.nt.ok_or_else(|| bad("缺少 NTFS 时间信息"))?;
        let attrs = write::file_attr::SETTABLE;
        let before = write::read_si_full_io(&mut dev, path)
            .map_err(fail)?
            .file_attributes;
        let diff = (before ^ meta.flags) & attrs;
        if diff != 0 {
            write::set_file_attributes_io(
                &mut dev,
                path,
                write::FileAttributesChange {
                    add: diff & meta.flags,
                    remove: diff & before,
                },
            )
            .map_err(fail)?;
        }
        let [creation, modification, change, access] = meta.times;
        write::set_times_io(
            &mut dev,
            path,
            write::FileTimes {
                creation: Some(creation),
                modification: Some(modification),
                mft_record_modification: Some(change),
                access: Some(access),
            },
        )
        .map_err(fail)?;
    }
    Ok(())
}
