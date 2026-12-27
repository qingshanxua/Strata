//! Preflight for shrinking a clean NTFS data volume. Only fully initialized,
//! ordinary user extents are eligible. Source and destination runs never overlap.
//! System streams, complex attributes or allocations unexplained by the plan
//! still block Map::resize, before the first write into the destination copy.
use super::*;
use crate::ResizeBlocker;
use fs_ntfs::{
    attr_io::attribute_flags,
    mft_inventory::{InventoryCursor, inventory_batch_io},
};

/// 判断一条 MFT 记录的文件名链接是否属于普通单链接用户文件（允许 Windows 常见的 Win32 + DOS 8.3 别名对）。
fn is_plain_user_links(links: &[fs_ntfs::mft_inventory::InventoryLink]) -> Option<String> {
    if links.is_empty() || links.len() > 2 {
        return None;
    }
    let mut primary = None;
    let mut parent = None;
    for link in links {
        let p = link.parent_reference & 0xffff_ffff_ffff;
        if p == 11 || link.name.is_empty() {
            return None;
        }
        if let Some(prev_p) = parent {
            if prev_p != p {
                return None;
            }
        } else {
            parent = Some(p);
        }
        if link.namespace != 2 {
            if primary.is_some() || link.name[0] == u16::from(b'$') {
                return None;
            }
            primary = Some(String::from_utf16_lossy(&link.name));
        }
    }
    primary
}

fn plain_user_record_eligible(record: &[u8]) -> bool {
    let attributes: Vec<_> = iter_attributes(record).collect();
    // 允许常见安全属性：$STANDARD_INFORMATION(0x10), $FILE_NAME(0x30), $OBJECT_ID(0x40),
    // $SECURITY_DESCRIPTOR(0x50), 以及唯一未命名非驻留默认 $DATA(0x80)。
    !attributes.iter().any(|a| {
        !matches!(a.type_code, 0x10 | 0x30 | 0x40 | 0x50 | 0x80)
            || a.name_length != 0
            || (a.type_code == 0x80 && attribute_flags(record, a) != Some(0))
    }) && attributes.iter().filter(|a| a.type_code == 0x80).count() == 1
        && attributes
            .iter()
            .any(|a| a.type_code == 0x80 && !a.is_resident)
}

pub(super) struct TailAssessment {
    pub fixed_end_cluster: u64,
    pub relocation_bytes: u64,
    pub blockers: Vec<ResizeBlocker>,
}

/// 只读扫描 NTFS 全部记录：识别不可搬移的固定边界、目标截断点之外待搬移字节数与阻塞项明细。
pub(super) fn assess_tail(
    dev: &mut impl BlockIo,
    old_count: u64,
    target_count: u64,
    cluster: u64,
    ss: u32,
) -> Result<TailAssessment> {
    let mut fixed_end_cluster = 1u64;
    let mut relocation_bytes = 0u64;
    let mut blockers = Vec::new();
    let spc = cluster / u64::from(ss);
    let mut cursor = InventoryCursor::START;
    loop {
        let batch = inventory_batch_io(dev, cursor, 256).map_err(fail)?;
        if !batch.damaged_records.is_empty() {
            blockers.push(ResizeBlocker {
                code: "NTFS_DAMAGED_MFT".into(),
                detail: format!("存在 {} 条损坏的 MFT 记录，无法安全收缩", batch.damaged_records.len()),
                blocking_sector: None,
            });
            break;
        }
        for file in batch.entries {
            let id = file.record_number;
            // 可搬移的系统流（$MFTMirr=1, $LogFile=2, $Bitmap=6, $BadClus=8, $UpCase=10）由主流程处理，其余系统记录视为固定边界
            let (_, record) = match read_mft_record_io(dev, id) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let is_movable_sys = matches!(id, 1 | 2 | 6 | 8 | 10);
            let mut max_end = 0u64;
            let mut tail_clusters = 0u64;
            for attr in iter_attributes(&record) {
                if attr.is_resident {
                    continue;
                }
                let Some(mp) = attr.non_resident_mapping_pairs_offset else {
                    continue;
                };
                let start = attr.attr_offset + usize::from(mp);
                let end = attr.attr_offset + attr.attr_length;
                if end > record.len() || start >= end {
                    continue;
                }
                if let Ok(runs) = decode_runs(&record[start..end]) {
                    for run in runs {
                        if let Some(lcn) = run.lcn {
                            let r_end = lcn.saturating_add(run.length).min(old_count);
                            if r_end > max_end {
                                max_end = r_end;
                            }
                            if r_end > target_count {
                                tail_clusters = tail_clusters
                                    .saturating_add(r_end - lcn.max(target_count));
                            }
                        }
                    }
                }
            }
            if max_end == 0 {
                continue;
            }
            if is_movable_sys {
                if tail_clusters > 0 && id != 8 {
                    relocation_bytes =
                        relocation_bytes.saturating_add(tail_clusters.saturating_mul(cluster));
                }
                continue;
            }
            // 判断是否属于可搬移的普通用户文件
            let mut movable_user = false;
            if id >= 16
                && file.base_reference == 0
                && !file.is_directory
                && !file.links_damaged
                && is_plain_user_links(&file.links).is_some()
                && plain_user_record_eligible(&record)
                && let Ok(stream) = Stream::open(dev, id, None)
                && let Ok(stat) = fs_ntfs::read::read_stat(dev, id)
                && stat.link_count == 1
                && stat.size == stream.size
                && stream.size == stream.init
                && stat.file_attributes & !0x21a3 == 0
                && stream.runs.iter().all(|r| r.lcn.is_some())
            {
                movable_user = true;
            }

            if movable_user {
                if tail_clusters > 0 {
                    relocation_bytes =
                        relocation_bytes.saturating_add(tail_clusters.saturating_mul(cluster));
                }
            } else {
                if max_end > fixed_end_cluster {
                    fixed_end_cluster = max_end;
                }
                if max_end > target_count && blockers.len() < 16 {
                    let name = file
                        .links
                        .first()
                        .map(|l| String::from_utf16_lossy(&l.name))
                        .unwrap_or_else(|| format!("MFT #{id}"));
                    let why = if id < 16 {
                        format!("系统元文件 {name} (MFT #{id}) 位于目标边界外，不可搬移")
                    } else if file.is_directory {
                        format!("目录「{name}」(MFT #{id}) 的索引分配块位于目标边界外")
                    } else if file.base_reference != 0 {
                        format!("扩展属性记录 MFT #{id} 位于目标边界外")
                    } else {
                        format!("含特殊属性/多链接/稀疏或压缩的文件「{name}」(MFT #{id}) 位于目标边界外")
                    };
                    blockers.push(ResizeBlocker {
                        code: if id < 16 {
                            "NTFS_FIXED_SYSTEM_RUN".into()
                        } else {
                            "NTFS_IMMOVABLE_FILE".into()
                        },
                        detail: why,
                        blocking_sector: Some(max_end.saturating_mul(spc)),
                    });
                }
            }
        }
        let Some(next) = batch.next else { break };
        if next.next_record <= cursor.next_record || next.next_record > 2_097_152 {
            break;
        }
        cursor = next;
    }
    Ok(TailAssessment {
        fixed_end_cluster,
        relocation_bytes,
        blockers,
    })
}

struct Chunk {
    source: u64,
    dest: u64,
    bytes: u64,
}
struct Record {
    number: u64,
    updated: Vec<u8>,
    mapping: Vec<DataRun>,
    size: u64,
}
#[derive(Default)]
pub(super) struct Plan {
    moves: Vec<Chunk>,
    records: Vec<Record>,
    bytes: u64,
}
impl Plan {
    pub(super) fn collect(
        dev: &mut impl BlockIo,
        bits: &mut Map,
        old: u64,
        new: u64,
        cluster: u64,
        total: u64,
        cb: &mut impl FnMut(u64, u64) -> bool,
    ) -> Result<Self> {
        let mut plan = Self::default();
        if old <= new || !bits.occupied_from(new) {
            return Ok(plan);
        }
        let mut cursor = InventoryCursor::START;
        let mut low = 1u64;
        let mut memory = 0;
        loop {
            progress(cb, total / 3, total)?;
            let batch = inventory_batch_io(dev, cursor, 256).map_err(fail)?;
            ensure(
                batch.damaged_records.is_empty(),
                "文件记录损坏，停止缩小 NTFS",
            )?;
            for file in batch.entries {
                let id = file.record_number;
                if id < 16
                    || file.base_reference != 0
                    || file.is_directory
                    || file.links_damaged
                    || is_plain_user_links(&file.links).is_none()
                {
                    continue;
                }
                let (_, record) = read_mft_record_io(dev, id).map_err(fail)?;
                if !plain_user_record_eligible(&record) {
                    continue;
                }
                let mut file = Stream::open(dev, id, None)?;
                if file.runs.iter().all(|r| {
                    r.lcn
                        .is_none_or(|l| l.checked_add(r.length).is_some_and(|end| end <= new))
                }) {
                    continue;
                }
                let stat = fs_ntfs::read::read_stat(dev, id).map_err(fail)?;
                ensure(
                    stat.link_count == 1
                        && stat.size == file.size
                        && file.size == file.init
                        && stat.file_attributes & !0x21a3 == 0,
                    "尾部文件带有特殊属性，未搬移",
                )?;
                let mut result = Vec::new();
                let mut vcn = 0;
                for run in &file.runs {
                    let l = run.lcn.ok_or_else(|| bad("尾部文件存在空洞"))?;
                    ensure(
                        l > 0
                            && l < old
                            && run.length > 0
                            && run.length <= old - l
                            && run.starting_vcn == vcn
                            && run.length <= old - vcn,
                        "文件范围超出分配表",
                    )?;
                    let keep = new.saturating_sub(l).min(run.length);
                    if keep > 0 {
                        result.push(DataRun {
                            starting_vcn: vcn,
                            lcn: Some(l),
                            length: keep,
                        });
                        vcn += keep;
                    }
                    let mut moved = keep;
                    while moved < run.length {
                        ensure(
                            plan.moves.len() < 65536 && result.len() < 4096,
                            "尾部文件过于碎片化",
                        )?;
                        let (to, count) = bits.take_low(&mut low, new, run.length - moved)?;
                        let from = l + moved;
                        ensure(from >= new && to + count <= new, "内部搬移边界错误")?;
                        bits.free(from, count)?;
                        result.push(DataRun {
                            starting_vcn: vcn,
                            lcn: Some(to),
                            length: count,
                        });
                        let bytes = count * cluster;
                        plan.moves.push(Chunk {
                            source: from * cluster,
                            dest: to * cluster,
                            bytes,
                        });
                        plan.bytes = plan
                            .bytes
                            .checked_add(bytes)
                            .ok_or_else(|| bad("累计搬移大小溢出"))?;
                        moved += count;
                        vcn += count;
                    }
                }
                let base = file.attr.attr_offset;
                ensure(
                    vcn != 0
                        && vcn == file.size.div_ceil(cluster)
                        && u64le(&file.record, base + 24) == vcn - 1
                        && u64le(&file.record, base + 40) == vcn * cluster,
                    "用户流的分配长度异常",
                )?;
                let mapping = encode_runs(&result).map_err(fail)?;
                ensure(
                    decode_runs(&mapping).map_err(fail)? == result,
                    "映射回读不一致",
                )?;
                let head = usize::from(file.attr.non_resident_mapping_pairs_offset.unwrap());
                let mut value = file.record[base..base + head].to_vec();
                value.extend(mapping);
                let n = value.len().next_multiple_of(8);
                value.resize(n, 0);
                w32(&mut value, 4, n as u32);
                replace_attribute(&mut file.record, base, &value).map_err(fail)?;
                memory += file.record.len() + result.len() * std::mem::size_of::<DataRun>();
                ensure(
                    memory <= 64 << 20 && plan.records.len() < 16384,
                    "搬移计划超过内存限制",
                )?;
                plan.records.push(Record {
                    number: id,
                    updated: file.record,
                    mapping: result,
                    size: file.size,
                });
            }
            let Some(next) = batch.next else { break };
            ensure(
                next.next_record > cursor.next_record && next.next_record <= 2_097_152,
                "文件记录数量异常",
            )?;
            cursor = next;
        }
        Ok(plan)
    }
    pub(super) fn copy<R: Read + Write + Seek>(
        &self,
        dev: &mut NtDisk<'_, R>,
        total: u64,
        cb: &mut impl FnMut(u64, u64) -> bool,
    ) -> Result<()> {
        if self.moves.is_empty() {
            return Ok(());
        }
        let mut copied = 0;
        let mut data = vec![0; 1 << 20];
        let mut check = vec![0; data.len()];
        for item in &self.moves {
            let mut off = 0;
            while off < item.bytes {
                progress(
                    cb,
                    crate::change::pct(copied, self.bytes, total, 50, 10),
                    total,
                )?;
                let n = (item.bytes - off).min(data.len() as u64) as usize;
                dev.read_exact_at(item.source + off, &mut data[..n])
                    .map_err(fail)?;
                dev.write_all_at(item.dest + off, &data[..n])
                    .map_err(fail)?;
                dev.read_exact_at(item.dest + off, &mut check[..n])
                    .map_err(fail)?;
                ensure(data[..n] == check[..n], "搬移用户数据后回读不一致")?;
                off += n as u64;
                copied += n as u64;
            }
        }
        ensure(copied == self.bytes, "搬移字节数不符")?;
        for file in &self.records {
            progress(cb, total / 10 * 6, total)?;
            replace(dev, file.number, &file.updated)?;
        }
        Ok(())
    }
    pub(super) fn verify(&self, dev: &mut impl BlockIo) -> Result<()> {
        for file in &self.records {
            let stream = Stream::open(dev, file.number, None)?;
            ensure(
                stream.runs == file.mapping && stream.size == file.size && stream.init == file.size,
                "搬移后文件记录核对失败",
            )?;
        }
        Ok(())
    }
}
