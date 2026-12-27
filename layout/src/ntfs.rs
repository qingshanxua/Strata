//! Offline, copy-only NTFS growth or shrink. Ordinary, fully initialized user
//! extents, $Bitmap, $MFTMirr and a clean single-run $LogFile may move.
//! Nonempty $BadClus, pending journals or nontrivial system runs stop the job.
mod tail;
use crate::{
    ResizeAssessment, ResizeBlocker,
    allocation::{LIMIT, Map},
    format::{NtDisk, fail},
    util::*,
};
use fs_ntfs::{
    attr_io::{AttrLocation, AttrType, find_attribute, iter_attributes},
    attr_resize::replace_attribute,
    block_io::BlockIo,
    data_runs::{DataRun, decode_runs, encode_runs},
    fsck,
    mft_bitmap::{self, MftBitmapLayout},
    mft_io::{read_boot_params_io, read_mft_record_io, update_mft_record_io},
};
use std::io::{Read, Result, Seek, Write};

/// Read-only adapter used during preflight and postflight. Cap metadata work
/// independently from the declared image length, with cancellation checkpoints.
struct Audit<'a, T, F> {
    inner: &'a mut T,
    cb: &'a mut F,
    done: u64,
    total: u64,
    reads: u64,
    aborted: bool,
}
impl<T: BlockIo, F: FnMut(u64, u64) -> bool> BlockIo for Audit<'_, T, F> {
    fn read_exact_at(&mut self, off: u64, b: &mut [u8]) -> std::result::Result<(), String> {
        self.reads += 1;
        if self.aborted
            || self.reads > 32_000_000
            || (self.reads.is_multiple_of(256) && !(self.cb)(self.done, self.total))
        {
            self.aborted = true;
            return Err("卷校验已取消或超出读取预算".into());
        }
        if off > self.inner.size() || b.len() as u64 > self.inner.size() - off {
            return Err("NTFS 元数据越界".into());
        }
        self.inner.read_exact_at(off, b)
    }
    fn write_all_at(&mut self, _: u64, _: &[u8]) -> std::result::Result<(), String> {
        Err("只读校验".into())
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn can_sync(&self) -> bool {
        false
    }
}

fn validate(
    device: &mut impl BlockIo,
    count: u64,
    done: u64,
    total: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    progress(cb, done, total)?;
    let mut io = Audit {
        inner: device,
        cb,
        done,
        total,
        reads: 0,
        aborted: false,
    };
    let m = mft_bitmap::locate_io(&mut io).map_err(fail)?;
    let bits = match m.layout {
        MftBitmapLayout::Resident { total_bits, .. }
        | MftBitmapLayout::NonResident { total_bits, .. } => total_bits,
    };
    ensure(
        bits <= 2_097_152 && m.records <= 2_097_152,
        "NTFS 文件记录表超过本次离线校验预算",
    )?;
    fsck::refuse_hibernated_io(&mut io, "editing a volume copy").map_err(fail)?;
    let report = fsck::check_io(&mut io).map_err(fail)?;
    ensure(!io.aborted, "卷校验已取消或读取过多")?;
    ensure(
        !report.dirty && !report.logfile.needs_replay(),
        "NTFS 卷未正常卸载或日志尚待重放",
    )?;
    if let Some(first) = report.findings.first() {
        return Err(bad(format!("NTFS 一致性检查发现问题：{first:?}")));
    }
    ensure(
        report.clusters_scanned == count,
        "NTFS 已核对簇数与声明不一致",
    )
}

/// Quick read-only checks for file and label operations. Never replay a log
/// or clear an unclean volume flag on behalf of the caller.
pub(crate) fn check_edit<R: Read + Write + Seek>(dev: &mut NtDisk<'_, R>, ss: u32) -> Result<()> {
    let bytes = dev.bytes;
    boot(dev, bytes, ss)?;
    fsck::refuse_hibernated_io(dev, "editing a volume copy").map_err(fail)?;
    ensure(
        !fsck::is_dirty_io(dev).map_err(fail)?
            && !fsck::logfile_state_io(dev).map_err(fail)?.needs_replay(),
        "NTFS 卷未正常卸载或日志尚待重放",
    )
}

/// Verify the boot mirror and the complete allocation map before relocating
/// NTFS data. The check is also run after the copy and offset update.
pub(crate) fn verify(
    rw: &mut (impl Read + Write + Seek),
    len: u64,
    ss: u32,
    done: u64,
    total: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let mut disk = NtDisk {
        region: Region::new(rw, 0, len),
        bytes: len,
    };
    let (count, _) = boot(&mut disk, len, ss)?;
    validate(&mut disk, count, done, total, cb)
}

fn boot<R: Read + Write + Seek>(dev: &mut NtDisk<'_, R>, len: u64, ss: u32) -> Result<(u64, u64)> {
    let bp = read_boot_params_io(dev).map_err(fail)?;
    ensure(
        &bp.oem_id == b"NTFS    "
            && u32::from(bp.bytes_per_sector) == ss
            && (512..=65536).contains(&bp.cluster_size)
            && bp.cluster_size.is_power_of_two()
            && (512..=16384).contains(&bp.file_record_size)
            && bp.file_record_size.is_power_of_two()
            && bp.sectors_per_cluster > 0,
        "NTFS 启动参数无效",
    )?;
    let clusters = bp.total_sectors / bp.sectors_per_cluster;
    ensure(
        clusters > 0 && clusters.div_ceil(8) <= LIMIT,
        "NTFS 位图超出校验预算",
    )?;
    let s = u64::from(ss);
    ensure(
        bp.total_sectors < len / s && len - (bp.total_sectors + 1) * s < bp.cluster_size,
        "NTFS 启动扇区与分区长度不一致",
    )?;
    let first = get(&mut dev.region, 0, ss as usize)?;
    let mirror = get(&mut dev.region, bp.total_sectors * s, ss as usize)?;
    ensure(
        first == mirror && u16le(&first, 510) == 0xaa55,
        "NTFS 主备引导扇区不一致",
    )?;
    ensure(
        u32le(&first, 80) == 0,
        "检测到带引导校验和的非标准 NTFS 版本",
    )?;
    Ok((clusters, bp.cluster_size))
}

struct Stream {
    record: Vec<u8>,
    attr: AttrLocation,
    runs: Vec<DataRun>,
    size: u64,
    init: u64,
}
impl Stream {
    fn open(dev: &mut impl BlockIo, rec: u64, name: Option<&str>) -> Result<Self> {
        let (_, record) = read_mft_record_io(dev, rec).map_err(fail)?;
        ensure(
            find_attribute(&record, AttrType::AttributeList, None).is_none(),
            "NTFS 系统流存在扩展记录",
        )?;
        let attr =
            find_attribute(&record, AttrType::Data, name).ok_or_else(|| bad("NTFS 系统流缺失"))?;
        let base = attr.attr_offset;
        let end = base + attr.attr_length;
        let runs_at = base + usize::from(attr.non_resident_mapping_pairs_offset.unwrap_or(0));
        ensure(
            !attr.is_resident
                && attr.attr_length >= 64
                && end <= record.len()
                && runs_at >= base + 64
                && runs_at < end
                && u64le(&record, base + 16) == 0,
            "NTFS 系统流映射偏移无效",
        )?;
        let runs = decode_runs(&record[runs_at..end]).map_err(fail)?;
        let size = u64le(&record, base + 48);
        let init = u64le(&record, base + 56);
        ensure(!runs.is_empty() && init <= size, "NTFS 系统流长度无效")?;
        Ok(Self {
            record,
            attr,
            runs,
            size,
            init,
        })
    }
    fn rewrite(
        mut self,
        run: DataRun,
        cluster: u64,
        logical: u64,
        initialized: u64,
        refresh_names: bool,
    ) -> Result<Vec<u8>> {
        let mapped = encode_runs(&[run]).map_err(fail)?;
        let start = self.attr.attr_offset;
        let head = usize::from(self.attr.non_resident_mapping_pairs_offset.unwrap());
        let mut new = self.record[start..start + head].to_vec();
        new.extend(mapped);
        let len = new.len().next_multiple_of(8);
        new.resize(len, 0);
        let alloc = run.length * cluster;
        w32(&mut new, 4, len as u32);
        w64(&mut new, 24, run.length - 1);
        w64(&mut new, 40, alloc);
        w64(&mut new, 48, logical);
        w64(&mut new, 56, initialized);
        replace_attribute(&mut self.record, start, &new).map_err(fail)?;
        if refresh_names {
            let names: Vec<_> = iter_attributes(&self.record)
                .filter(|a| a.type_code == 0x30)
                .collect();
            for a in names {
                let off = a.attr_offset + usize::from(a.resident_value_offset.unwrap_or(0));
                ensure(
                    a.is_resident
                        && a.resident_value_length.is_some_and(|v| v >= 66)
                        && off + 66 <= a.attr_offset + a.attr_length
                        && a.attr_offset + a.attr_length <= self.record.len(),
                    "NTFS 文件名属性损坏",
                )?;
                w64(&mut self.record, off + 40, alloc);
                w64(&mut self.record, off + 48, logical);
            }
        }
        Ok(self.record)
    }
}
fn replace(dev: &mut impl BlockIo, num: u64, data: &[u8]) -> Result<()> {
    update_mft_record_io(dev, num, |record| {
        if record.len() != data.len() {
            return Err(fs_ntfs::error::Error::io("NTFS record size changed"));
        }
        record.copy_from_slice(data);
        Ok(())
    })
    .map_err(fail)
}

fn one(lcn: Option<u64>, length: u64) -> DataRun {
    DataRun {
        starting_vcn: 0,
        lcn,
        length,
    }
}

pub(crate) fn resize(
    rw: &mut (impl Read + Write + Seek),
    ss: u32,
    old: u64,
    new: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    ensure(ss == 512, "NTFS 容量调整暂支持 512 字节逻辑扇区")?;
    let s = u64::from(ss);
    let total = old.max(new);
    let mut dev = NtDisk {
        region: Region::new(rw, 0, total),
        bytes: old,
    };
    let (old_count, cluster) = boot(&mut dev, old, ss)?;
    let new_count = (new - s) / cluster;
    ensure(
        new_count >= 1024 && new_count.div_ceil(8) <= LIMIT,
        "NTFS 目标容量过小或超过位图限制",
    )?;
    validate(&mut dev, old_count, total / 20, total, cb)?;
    progress(cb, total / 3, total)?;
    let mut sector = get(&mut dev.region, 0, ss as usize)?;
    let old_backup = u64le(&sector, 40) * s;
    let bitmap = Stream::open(&mut dev, 6, None)?;
    let badclus = Stream::open(&mut dev, 8, Some("$Bad"))?;
    ensure(
        badclus.runs.len() == 1
            && badclus.runs[0].lcn.is_none()
            && badclus.runs[0].length == old_count
            && badclus.size == old_count * cluster
            && badclus.init == 0,
        "$BadClus 含实际坏簇或非标准映射，保留原卷范围",
    )?;
    ensure(
        bitmap.size >= old_count.div_ceil(8)
            && bitmap.size <= align(old_count.div_ceil(8) + 1, 8)
            && bitmap.init == bitmap.size,
        "NTFS 分配位图逻辑长度不符",
    )?;
    let mut bytes = vec![0; bitmap.size as usize];
    let mut mapped = 0u64;
    for run in &bitmap.runs {
        let lcn = run.lcn.ok_or_else(|| bad("NTFS 分配位图包含空洞"))?;
        ensure(
            lcn < old_count
                && run.length > 0
                && run.length <= old_count - lcn
                && run.starting_vcn == mapped
                && mapped <= old_count - run.length,
            "NTFS 位图映射无效",
        )?;
        let off = (mapped * cluster).min(bitmap.size) as usize;
        mapped += run.length;
        let end = (mapped * cluster).min(bitmap.size) as usize;
        dev.region.seek(std::io::SeekFrom::Start(lcn * cluster))?;
        dev.region.read_exact(&mut bytes[off..end])?;
    }
    ensure(
        mapped == bitmap.size.div_ceil(cluster),
        "NTFS 分配位图含额外预留簇",
    )?;
    let mut bits = Map::load(bytes, old_count)?;
    // Reserve room for ordinary files before releasing any metadata. The old
    // map, mirror and journal stay readable throughout preflight.
    let users = tail::Plan::collect(
        &mut dev, &mut bits, old_count, new_count, cluster, total, cb,
    )?;
    for run in &bitmap.runs {
        bits.free(run.lcn.unwrap(), run.length)?
    }
    let old_mirr = u64le(&sector, 56);
    let mirror = Stream::open(&mut dev, 1, None)?;
    ensure(
        mirror.runs.len() == 1
            && mirror.runs[0].lcn == Some(old_mirr)
            && mirror.runs[0].length <= 128
            && mirror.size.div_ceil(cluster) == mirror.runs[0].length,
        "NTFS 文件表镜像映射不受支持",
    )?;
    let mirr_len = mirror.runs[0].length;
    ensure(
        old_mirr > 0
            && old_mirr < old_count
            && mirr_len > 0
            && mirr_len <= old_count - old_mirr
            && mirror.size == mirror.init,
        "NTFS 文件表镜像位置或长度无效",
    )?;
    let relocating = old_mirr + mirr_len > new_count;
    if relocating {
        bits.free(old_mirr, mirr_len)?
    }
    // 允许搬移已完整初始化且无空洞的单段或多段干净 $LogFile（MFT #2）。
    let log = Stream::open(&mut dev, 2, None)?;
    let relocate_log = log.runs.iter().any(|r| {
        r.lcn
            .and_then(|x| x.checked_add(r.length))
            .is_none_or(|end| end > new_count)
    });
    let mut log_move = None;
    if relocate_log {
        let mut total_log_clusters = 0u64;
        let mut src_runs = Vec::with_capacity(log.runs.len());
        for run in &log.runs {
            let source = run.lcn.ok_or_else(|| bad("NTFS 日志存在空洞，无法搬移"))?;
            ensure(
                run.length > 0
                    && source < old_count
                    && run.length <= old_count - source
                    && run.starting_vcn == total_log_clusters,
                "NTFS 日志映射不完整或越界",
            )?;
            total_log_clusters = total_log_clusters
                .checked_add(run.length)
                .ok_or_else(|| bad("NTFS 日志长度溢出"))?;
            src_runs.push((source, run.length));
        }
        ensure(
            total_log_clusters * cluster == log.size && log.init == log.size,
            "仅可搬移已完整初始化的 NTFS 日志",
        )?;
        for &(src, len) in &src_runs {
            bits.free(src, len)?;
        }
        log_move = Some((src_runs, total_log_clusters));
    }
    // 支持搬移位于卷尾的 $UpCase（MFT #10，通常为 128 KiB 只读大写转换表）。
    let upcase_stream = Stream::open(&mut dev, 10, None).ok();
    let mut upcase_move = None;
    if let Some(upcase) = upcase_stream
        && upcase.runs.iter().any(|r| {
            r.lcn
                .and_then(|x| x.checked_add(r.length))
                .is_none_or(|end| end > new_count)
        })
    {
        let mut total_up = 0u64;
        let mut src_runs = Vec::with_capacity(upcase.runs.len());
        for run in &upcase.runs {
            let source = run.lcn.ok_or_else(|| bad("$UpCase 存在空洞，无法搬移"))?;
            ensure(
                run.length > 0
                    && source < old_count
                    && run.length <= old_count - source
                    && run.starting_vcn == total_up,
                "$UpCase 映射无效",
            )?;
            total_up = total_up
                .checked_add(run.length)
                .ok_or_else(|| bad("$UpCase 长度溢出"))?;
            src_runs.push((source, run.length));
        }
        ensure(
            total_up == upcase.size.div_ceil(cluster) && upcase.init == upcase.size,
            "仅可搬移已完整初始化的 $UpCase 表",
        )?;
        for &(src, len) in &src_runs {
            bits.free(src, len)?;
        }
        upcase_move = Some((upcase, src_runs, total_up));
    }
    bits.resize(new_count)?;
    let target_mirr = if relocating {
        bits.allocate(new_count / 2, mirr_len)?
    } else {
        old_mirr
    };
    let new_log = if let Some((src_runs, count)) = log_move {
        let pref = src_runs[0].0.min(new_count.saturating_sub(count));
        let dst = bits.allocate(pref, count)?;
        let (len, init) = (log.size, log.init);
        Some((
            src_runs,
            dst,
            count,
            log.rewrite(one(Some(dst), count), cluster, len, init, false)?,
        ))
    } else {
        None
    };
    let new_upcase = if let Some((upcase, src_runs, count)) = upcase_move {
        let pref = src_runs[0].0.min(new_count.saturating_sub(count));
        let dst = bits.allocate(pref, count)?;
        let (len, init) = (upcase.size, upcase.init);
        Some((
            src_runs,
            dst,
            count,
            upcase.rewrite(one(Some(dst), count), cluster, len, init, true)?,
        ))
    } else {
        None
    };
    let value_len = new_count.div_ceil(64) * 8;
    let spans = value_len.div_ceil(cluster);
    let lcn = bits.allocate(bitmap.runs[0].lcn.unwrap(), spans)?;
    ensure(lcn > 0 && target_mirr > 0, "分配结果与引导区冲突")?;
    let mut raw = bits.finish(value_len, true)?;
    raw.resize((spans * cluster) as usize, 0);
    let rec6 = bitmap.rewrite(one(Some(lcn), spans), cluster, value_len, value_len, true)?;
    let rec8 = badclus.rewrite(one(None, new_count), cluster, new_count * cluster, 0, false)?;
    let rec1 = if relocating {
        let (size, init) = (mirror.size, mirror.init);
        Some(mirror.rewrite(one(Some(target_mirr), mirr_len), cluster, size, init, false)?)
    } else {
        None
    };
    progress(cb, total / 2, total)?;
    // The original stream remains untouched by the caller. Commit only into
    // the disposable copy after both replacement records and maps fit.
    users.copy(&mut dev, total, cb)?;
    if let Some((src_runs, dst, count, record)) = new_log {
        // 先收集或流式拷贝全部日志段（支持源与目标重叠时的安全缓冲）
        let total_bytes = (count * cluster) as usize;
        if total_bytes <= 64 << 20 {
            let mut staged = Vec::with_capacity(total_bytes);
            for (src, len) in src_runs {
                staged.extend_from_slice(&get(
                    &mut dev.region,
                    src * cluster,
                    (len * cluster) as usize,
                )?);
            }
            put(&mut dev.region, dst * cluster, &staged)?;
            ensure(
                get(&mut dev.region, dst * cluster, staged.len())? == staged,
                "搬移 $LogFile 后回读不一致",
            )?;
        } else {
            ensure(src_runs.len() == 1, "超大碎片化 $LogFile 超过暂存预算")?;
            let (src, len) = src_runs[0];
            crate::change::relocate(
                &mut dev.region,
                src * cluster,
                dst * cluster,
                len * cluster,
                &mut |a, b| cb(crate::change::pct(a, b, total, 60, 5), total),
            )?;
        }
        replace(&mut dev, 2, &record)?;
    }
    let upcase_moved = new_upcase.is_some();
    if let Some((src_runs, dst, count, record)) = new_upcase {
        let total_bytes = (count * cluster) as usize;
        let mut staged = Vec::with_capacity(total_bytes);
        for (src, len) in src_runs {
            staged.extend_from_slice(&get(
                &mut dev.region,
                src * cluster,
                (len * cluster) as usize,
            )?);
        }
        put(&mut dev.region, dst * cluster, &staged)?;
        ensure(
            get(&mut dev.region, dst * cluster, staged.len())? == staged,
            "搬移 $UpCase 后回读不一致",
        )?;
        replace(&mut dev, 10, &record)?;
    }
    if old_backup < new - s {
        put(&mut dev.region, old_backup, &vec![0; ss as usize])?
    }
    put(&mut dev.region, lcn * cluster, &raw)?;
    replace(&mut dev, 6, &rec6)?;
    replace(&mut dev, 8, &rec8)?;
    if let Some(rec) = rec1 {
        replace(&mut dev, 1, &rec)?;
        // 直接从当前主 $MFT 重建全部镜像记录，避免当 target_mirr 与 old_mirr 部分重叠时产生脏读。
        let params = read_boot_params_io(&mut dev).map_err(fail)?;
        let mut image = vec![0u8; (mirr_len * cluster) as usize];
        let rec_bytes = params.file_record_size as usize;
        for (i, out) in image.chunks_exact_mut(rec_bytes).enumerate() {
            let pos =
                fs_ntfs::mft_io::mft_record_offset_io(&mut dev, &params, i as u64).map_err(fail)?;
            out.copy_from_slice(&get(&mut dev.region, pos, rec_bytes)?)
        }
        put(&mut dev.region, target_mirr * cluster, &image)?;
        w64(&mut sector, 56, target_mirr)
    }
    w64(&mut sector, 40, new / s - 1);
    put(&mut dev.region, new - s, &sector)?;
    put(&mut dev.region, 0, &sector)?;
    dev.bytes = new;
    fs_ntfs::write::refresh_directory_entry_sizes_io(&mut dev, 6).map_err(fail)?;
    if upcase_moved {
        let _ = fs_ntfs::write::refresh_directory_entry_sizes_io(&mut dev, 10);
    }
    dev.region.flush()?;
    let (again, _) = boot(&mut dev, new, ss)?;
    ensure(again == new_count, "NTFS 写回容量复核失败")?;
    users.verify(&mut dev)?;
    validate(&mut dev, new_count, total / 4 * 3, total, cb)
}

struct ReadOnlyNt<'a, R> {
    region: Region<'a, R>,
    bytes: u64,
}
impl<R: Read + Seek> BlockIo for ReadOnlyNt<'_, R> {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> std::result::Result<(), String> {
        if offset > self.bytes || buf.len() as u64 > self.bytes - offset {
            return Err("NTFS 读取越界".into());
        }
        self.region
            .seek(std::io::SeekFrom::Start(offset))
            .and_then(|_| self.region.read_exact(buf))
            .map_err(|e| e.to_string())
    }
    fn write_all_at(&mut self, _: u64, _: &[u8]) -> std::result::Result<(), String> {
        Err("只读评估".into())
    }
    fn size(&self) -> u64 {
        self.bytes
    }
    fn can_sync(&self) -> bool {
        false
    }
}

/// 调整 NTFS 分区前的只读可行性评估：计算最小可收缩扇区数、待搬移数据量与精确阻塞项。
pub(crate) fn assess_resize(
    r: &mut (impl Read + Seek),
    partition: u32,
    ss: u32,
    current_sectors: u64,
    target_sectors: u64,
    max_sectors: u64,
) -> Result<ResizeAssessment> {
    let s = u64::from(ss);
    let len = current_sectors * s;
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    if ss != 512 {
        blockers.push(ResizeBlocker {
            code: "NTFS_4KN_UNSUPPORTED".into(),
            detail: format!("当前 NTFS 在线无损调整仅支持 512 字节逻辑扇区（当前为 {ss} 字节 4Kn）"),
            blocking_sector: None,
        });
        return Ok(ResizeAssessment {
            partition,
            fs: "NTFS".into(),
            current_sectors,
            target_sectors,
            min_sectors: current_sectors,
            max_sectors,
            feasible: false,
            relocation_bytes: 0,
            warnings,
            blockers,
        });
    }

    let mut dev = ReadOnlyNt {
        region: Region::new(r, 0, len),
        bytes: len,
    };
    let bp = match read_boot_params_io(&mut dev) {
        Ok(v) => v,
        Err(e) => {
            blockers.push(ResizeBlocker {
                code: "NTFS_BOOT_INVALID".into(),
                detail: format!("NTFS 引导参数无效：{e}"),
                blocking_sector: Some(0),
            });
            return Ok(ResizeAssessment {
                partition,
                fs: "NTFS".into(),
                current_sectors,
                target_sectors,
                min_sectors: current_sectors,
                max_sectors,
                feasible: false,
                relocation_bytes: 0,
                warnings,
                blockers,
            });
        }
    };
    let cluster = bp.cluster_size;
    let spc = bp.sectors_per_cluster;
    let old_count = bp.total_sectors / spc;
    let first = get(&mut dev.region, 0, ss as usize)?;
    let mirror = get(&mut dev.region, bp.total_sectors * s, ss as usize)?;
    if first != mirror {
        blockers.push(ResizeBlocker {
            code: "NTFS_BOOT_MIRROR_MISMATCH".into(),
            detail: "NTFS 主备引导扇区不一致，请先使用引导区修复".into(),
            blocking_sector: Some(bp.total_sectors),
        });
    }
    if fsck::refuse_hibernated_io(&mut dev, "assessing resize").is_err() {
        blockers.push(ResizeBlocker {
            code: "NTFS_HIBERNATED".into(),
            detail: "卷处于休眠或快速启动状态，禁止调整大小".into(),
            blocking_sector: None,
        });
    }
    if fsck::is_dirty_io(&mut dev).unwrap_or(true) {
        blockers.push(ResizeBlocker {
            code: "NTFS_DIRTY".into(),
            detail: "NTFS 卷未正常卸载（脏标志置位）".into(),
            blocking_sector: None,
        });
    }
    if fsck::logfile_state_io(&mut dev)
        .map(|st| st.needs_replay())
        .unwrap_or(true)
    {
        blockers.push(ResizeBlocker {
            code: "NTFS_LOGFILE_PENDING".into(),
            detail: "$LogFile 存在未重放的事务日志".into(),
            blocking_sector: None,
        });
    }

    if let Ok(badclus) = Stream::open(&mut dev, 8, Some("$Bad"))
        && !(badclus.runs.len() == 1
            && badclus.runs[0].lcn.is_none()
            && badclus.runs[0].length == old_count
            && badclus.init == 0)
    {
        blockers.push(ResizeBlocker {
            code: "NTFS_BADCLUS_NONEMPTY".into(),
            detail: "$BadClus 包含物理坏簇或非标准映射，已停止调整".into(),
            blocking_sector: None,
        });
    }

    let mut used_clusters = 0u64;
    if let Ok(bitmap) = Stream::open(&mut dev, 6, None)
        && bitmap.size <= LIMIT
    {
        let mut bytes = vec![0u8; bitmap.size as usize];
        let mut mapped = 0u64;
        for run in &bitmap.runs {
            if let Some(lcn) = run.lcn
                && lcn < old_count
                && run.length <= old_count - lcn
            {
                let off = (mapped * cluster).min(bitmap.size) as usize;
                mapped += run.length;
                let end = (mapped * cluster).min(bitmap.size) as usize;
                if dev.read_exact_at(lcn * cluster, &mut bytes[off..end]).is_ok() {
                    continue;
                }
            }
        }
        if let Ok(map) = Map::load(bytes, old_count) {
            used_clusters = map.count();
        }
    }

    let target_count = target_sectors.saturating_sub(1) / spc;
    let tail_info = tail::assess_tail(&mut dev, old_count, target_count, cluster, ss)?;
    blockers.extend(tail_info.blockers);

    // 最小可收缩簇数 = max(1024, 不可搬移固定边界, 已用簇数 + 元数据重组余量 64 簇)
    let min_clusters = 1024u64
        .max(tail_info.fixed_end_cluster)
        .max(used_clusters.saturating_add(64));
    let min_sectors = min_clusters
        .saturating_mul(spc)
        .saturating_add(1)
        .min(current_sectors);

    if target_sectors < min_sectors {
        blockers.push(ResizeBlocker {
            code: "NTFS_TARGET_BELOW_MIN".into(),
            detail: format!(
                "目标容量 {target_sectors} 扇区低于安全最小下限 {min_sectors} 扇区（已用 {used_clusters} 簇，固定边界 {} 簇）",
                tail_info.fixed_end_cluster
            ),
            blocking_sector: Some(min_sectors),
        });
    }
    if target_sectors > max_sectors {
        blockers.push(ResizeBlocker {
            code: "TARGET_EXCEEDS_MAX".into(),
            detail: format!("目标容量 {target_sectors} 扇区超出右侧可用最大空间 {max_sectors} 扇区"),
            blocking_sector: Some(max_sectors),
        });
    }
    if tail_info.relocation_bytes > 0 {
        warnings.push(format!(
            "缩小卷预计需要安全搬移约 {} 字节尾部数据与元数据",
            tail_info.relocation_bytes
        ));
    }

    Ok(ResizeAssessment {
        partition,
        fs: "NTFS".into(),
        current_sectors,
        target_sectors,
        min_sectors,
        max_sectors,
        feasible: blockers.is_empty(),
        relocation_bytes: tail_info.relocation_bytes,
        warnings,
        blockers,
    })
}
