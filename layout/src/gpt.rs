//! UEFI 2.11 §5.3. Only trust checksummed headers and checksummed entry arrays.
use crate::{Disk, ENTRY_CAP, MAX_PARTITIONS, Partition, Scheme, util::*};
use crc32fast::hash;
use std::io::{Read, Result, Seek, Write};

const MAGIC: &[u8] = b"EFI PART";

#[derive(Debug, Clone)]
pub(crate) struct Geometry {
    pub count: u32,
    pub stride: u32,
    pub arrays: [u64; 2],
}
impl Geometry {
    pub fn new(n: u64, ss: u32) -> Self {
        let len = 16_384 / u64::from(ss);
        Self {
            count: 128,
            stride: 128,
            arrays: [2, n.saturating_sub(1 + len)],
        }
    }
    pub fn array_sectors(&self, ss: u32) -> u64 {
        (u64::from(self.count) * u64::from(self.stride)).div_ceil(u64::from(ss))
    }
    pub fn check(&self, d: &Disk) -> Result<()> {
        let n = d.sectors();
        let [a, b] = self.arrays;
        let len = self.array_sectors(d.sector_size);
        let reserved = len.max(16_384 / u64::from(d.sector_size));
        ensure(
            a >= 2
                && a <= d.first_usable
                && d.first_usable - a >= len
                && d.first_usable >= 2 + reserved,
            "主 GPT 分区表区域不足或与数据重叠",
        )?;
        ensure(
            b > d.last_usable && b < n && n - 1 - b >= len && n - 1 - d.last_usable > reserved,
            "备份 GPT 分区表区域不足或与数据重叠",
        )?;
        Ok(())
    }
}

struct Table {
    disk_id: String,
    first: u64,
    last: u64,
    alt: u64,
    array: u64,
    count: u32,
    stride: u32,
    entries: Vec<u8>,
    extended: bool,
}

fn parse(r: &mut (impl Read + Seek), n: u64, ss: u32, pos: u64, sector: &[u8]) -> Result<Table> {
    ensure(sector.starts_with(MAGIC), "缺少签名")?;
    let header_size = u32le(sector, 12) as usize;
    ensure((92..=sector.len()).contains(&header_size), "头长度越界")?;
    let mut header = sector[..header_size].to_vec();
    w32(&mut header, 16, 0);
    ensure(hash(&header) == u32le(sector, 16), "表头 CRC32 不匹配")?;
    ensure(u64le(sector, 24) == pos, "表头 LBA 与位置不符")?;
    let alt = u64le(sector, 32);
    ensure(
        alt != pos && ((pos == 1 && alt >= 2) || (pos != 1 && alt == 1)),
        "主副表头互指错误",
    )?;
    let first = u64le(sector, 40);
    let last = u64le(sector, 48);
    let array = u64le(sector, 72);
    let count = u32le(sector, 80);
    let stride = u32le(sector, 84);
    ensure(
        (1..=MAX_PARTITIONS).contains(&count) && stride >= 128 && stride.is_power_of_two(),
        "条目数或条目长度无效",
    )?;
    let bytes = u64::from(count) * u64::from(stride);
    ensure(bytes <= ENTRY_CAP, "条目数组超出安全内存上限")?;
    let span = bytes.div_ceil(u64::from(ss));
    ensure(
        first >= 2 && first <= last && last < n - 1,
        "声明的数据区越界",
    )?;
    ensure(
        array >= 2 && array < n - 1 && span <= n - 1 - array,
        "条目数组超出镜像",
    )?;
    if pos == 1 {
        ensure(array + span <= first, "主 GPT 数组与数据区重叠")?;
    } else {
        ensure(
            array > last && array + span <= pos,
            "备份 GPT 数组与数据区重叠",
        )?;
    }
    let mut entries = get(r, array * u64::from(ss), (span * u64::from(ss)) as usize)?;
    entries.truncate(bytes as usize);
    ensure(hash(&entries) == u32le(sector, 88), "条目数组 CRC32 不匹配")?;
    let extended = header_size != 92
        || u32le(sector, 8) != 0x0001_0000
        || entries
            .chunks_exact(stride as usize)
            .any(|e| e[128..].iter().any(|&x| x != 0));
    Ok(Table {
        disk_id: guid(sector, 56),
        first,
        last,
        alt,
        array,
        count,
        stride,
        entries,
        extended,
    })
}

pub(crate) fn load(
    r: &mut (impl Read + Seek),
    size: u64,
    ss: u32,
    mbr: &[u8],
    protective: bool,
    normal: bool,
) -> Result<Option<Disk>> {
    let s = u64::from(ss);
    let n = size / s;
    if n < 4 {
        return Ok(None);
    }
    let header = get(r, s, ss as usize);
    let has_primary = header.as_ref().is_ok_and(|v| v.starts_with(MAGIC));
    if !protective && normal && !has_primary {
        return Ok(None);
    }
    let primary = header.and_then(|v| parse(r, n, ss, 1, &v));
    let backup = get(r, (n - 1) * s, ss as usize).and_then(|v| parse(r, n, ss, n - 1, &v));
    let Some(tab) = primary.as_ref().ok().or_else(|| backup.as_ref().ok()) else {
        if protective || has_primary {
            let mut d = Disk::new(size, ss, Scheme::Raw)?;
            d.read_only = true;
            if let Err(e) = primary {
                d.issues.push(format!("主 GPT 无效，{e}"))
            }
            if let Err(e) = backup {
                d.issues.push(format!("备份 GPT 无效，{e}"))
            }
            d.issues
                .push("两张表均未通过校验，可扫描文件系统后在新镜像重建".to_owned());
            return Ok(Some(d));
        }
        return Ok(None);
    };
    let mut d = Disk::new(size, ss, Scheme::Gpt)?;
    d.primary_valid = primary.is_ok();
    d.backup_valid = backup.is_ok();
    d.using_backup = !d.primary_valid;
    d.disk_id = tab.disk_id.clone();
    d.first_usable = tab.first;
    d.last_usable = tab.last;
    d.gpt.count = tab.count;
    d.gpt.stride = tab.stride;
    let span = d.gpt.array_sectors(ss);
    d.gpt.arrays = [2, n - 1 - span];
    if let Ok(p) = &primary {
        d.gpt.arrays[0] = p.array;
        if p.alt != n - 1 {
            d.issues.push(format!(
                "主 GPT 仍指向旧备份位置 LBA {}，当前末扇区为 {}",
                p.alt,
                n - 1
            ))
        }
    }
    if let Ok(b) = &backup {
        if let Ok(p) = &primary
            && (p.disk_id != b.disk_id
                || p.entries != b.entries
                || p.first != b.first
                || p.last != b.last
                || p.count != b.count
                || p.stride != b.stride)
        {
            d.issues
                .push("两份 GPT 的内容冲突，当前显示主表。请核实后单独重建".to_owned());
            d.read_only = true;
        } else {
            d.gpt.arrays[1] = b.array;
        }
    }
    if let Err(e) = &primary {
        d.issues.push(format!("主 GPT 无效，{e}。已读取备份表"))
    }
    if let Err(e) = &backup {
        d.issues.push(format!("备份 GPT 无效，{e}。已读取主表"))
    }
    if normal {
        d.issues
            .push("发现混合 MBR/GPT，请保留两个映射，当前只读".to_owned());
        d.read_only = true;
    }
    let protective_count = mbr[446..510]
        .as_chunks::<16>()
        .0
        .iter()
        .filter(|e| e[4] == 0xee)
        .count();
    if !protective
        || protective_count != 1
        || mbr[446..510].as_chunks::<16>().0.iter().any(|e| {
            e[4] == 0xee
                && (u32le(e, 8) != 1 || u64::from(u32le(e, 12)) != (n - 1).min(u64::from(u32::MAX)))
        })
    {
        d.issues
            .push("保护 MBR 缺失或长度不符，保存时会重新生成".to_owned())
    }
    if tab.extended {
        d.read_only = true;
        d.issues
            .push("GPT 含当前版本未识别的扩展字段，保留只读".to_owned())
    }
    for (i, entry) in tab.entries.chunks_exact(tab.stride as usize).enumerate() {
        if entry[..16].iter().all(|&x| x == 0) {
            continue;
        }
        let start = u64le(entry, 32);
        let end = u64le(entry, 40);
        let sectors = end
            .checked_sub(start)
            .and_then(|x| x.checked_add(1))
            .unwrap_or_default();
        let name = utf16(&entry[56..128]);
        if name.contains(char::REPLACEMENT_CHARACTER) {
            let units: Vec<_> = entry[56..128]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|w| u16le(w, 0))
                .take_while(|&x| x != 0)
                .collect();
            if String::from_utf16(&units).is_err() {
                d.read_only = true;
                d.issues
                    .push(format!("分区 {} 的名称含损坏的 UTF-16 字符", i + 1))
            }
        }
        d.partitions.push(Partition {
            number: i as u32 + 1,
            start,
            sectors,
            name,
            kind: guid(entry, 0),
            id: guid(entry, 16),
            attrs: u64le(entry, 48),
            ..Default::default()
        })
    }
    d.partitions.sort_by_key(|p| p.start);
    Ok(Some(d))
}

pub(crate) fn save(d: &Disk, rw: &mut (impl Read + Write + Seek)) -> Result<()> {
    let ss = d.sector_size as usize;
    let s = ss as u64;
    let n = d.sectors();
    let g = &d.gpt;
    let stride = g.stride as usize;
    let mut entries = vec![0; g.array_sectors(d.sector_size) as usize * ss];
    for p in &d.partitions {
        let base = (p.number as usize - 1) * stride;
        let e = &mut entries[base..base + stride];
        e[..16].copy_from_slice(&parse_guid(&p.kind)?);
        e[16..32].copy_from_slice(&parse_guid(&p.id)?);
        w64(e, 32, p.start);
        w64(e, 40, p.end());
        w64(e, 48, p.attrs);
        for (i, unit) in p.name.encode_utf16().enumerate() {
            w16(e, 56 + i * 2, unit)
        }
    }
    let crc = hash(&entries[..g.count as usize * stride]);
    let mut mbr = get(rw, 0, ss)?;
    // A deliberately repartitioned superfloppy must not advertise its old
    // volume boot record in front of the newly written partition table.
    if crate::probe::is_vbr(&mbr) {
        mbr[..446].fill(0)
    }
    // Preserve boot software and the NT disk signature, not stale MBR partitions.
    mbr[446..510].fill(0);
    mbr[447..450].copy_from_slice(&[0, 2, 0]);
    mbr[450] = 0xee;
    mbr[451..454].fill(0xff);
    w32(&mut mbr, 454, 1);
    w32(&mut mbr, 458, (n - 1).min(u32::MAX as u64) as u32);
    w16(&mut mbr, 510, 0xaa55);
    let mut h = vec![0; ss];
    h[..8].copy_from_slice(MAGIC);
    w32(&mut h, 8, 0x0001_0000);
    w32(&mut h, 12, 92);
    w64(&mut h, 40, d.first_usable);
    w64(&mut h, 48, d.last_usable);
    h[56..72].copy_from_slice(&parse_guid(&d.disk_id)?);
    w32(&mut h, 80, g.count);
    w32(&mut h, 84, g.stride);
    w32(&mut h, 88, crc);
    // When primary repair is requested keep the known-good backup until the new primary is flushed.
    let order = if d.using_backup {
        [0usize, 1]
    } else {
        [1usize, 0]
    };
    for idx in order {
        let pos = if idx == 0 { 1 } else { n - 1 };
        w64(&mut h, 24, pos);
        w64(&mut h, 32, n - pos);
        w64(&mut h, 72, g.arrays[idx]);
        w32(&mut h, 16, 0);
        let hcrc = hash(&h[..92]);
        w32(&mut h, 16, hcrc);
        put(rw, g.arrays[idx] * s, &entries)?;
        put(rw, pos * s, &h)?;
        rw.flush()?;
    }
    put(rw, 0, &mbr)
}

/// GPT 修复模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GptRepairMode {
    /// 单侧有效时自动用有效侧重构损坏侧；若主备完好但保护性 MBR 异常则修复 PMBR；
    /// 若磁盘扩容导致备份 GPT 偏移但主表完好，则按主表迁移备份至新盘尾并保留原 usable 边界。
    Auto,
    /// 以有效主 GPT 为准重构备份 GPT 与保护性 MBR；`expand_usable` 为真时同步将 `last_usable` 扩展至新盘尾。
    FromPrimary { expand_usable: bool },
    /// 以有效备份 GPT（位于盘尾或旧位置）为准重构主 GPT、盘尾备份 GPT 与保护性 MBR。
    FromBackup,
    /// 仅修正 LBA 0 保护性 MBR（0xEE 条目、长度封顶 0xFFFFFFFF 适配 >2TiB 与 4Kn）。
    FixProtectiveMbrOnly,
}

/// 分区表健康与主备一致性诊断报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDiagnosis {
    pub scheme: Scheme,
    pub primary_valid: bool,
    pub backup_valid: bool,
    /// 磁盘扩容后旧备份 GPT 实际所在 LBA（若不同于当前末扇区 `n - 1` 且可解析）。
    pub backup_relocated: Option<u64>,
    pub conflict: bool,
    pub protective_mbr_valid: bool,
    /// 若磁盘扩容，扩展 `last_usable` 至新盘尾可额外释放的可用扇区数。
    pub usable_expandable_sectors: u64,
    pub can_auto_repair: bool,
    pub issues: Vec<String>,
    pub recommendations: Vec<String>,
}

fn protective_mbr_ok(mbr: &[u8], n: u64) -> bool {
    if mbr.len() < 512 || u16le(mbr, 510) != 0xaa55 {
        return false;
    }
    let slots = mbr[446..510].as_chunks::<16>().0;
    let mut ee_count = 0usize;
    let expected_len = (n - 1).min(u64::from(u32::MAX)) as u32;
    for e in slots {
        if e[4] == 0 {
            continue;
        }
        if e[4] == 0xee {
            ee_count += 1;
            if e[0] != 0 || u32le(e, 8) != 1 || u32le(e, 12) != expected_len {
                return false;
            }
        } else {
            return false;
        }
    }
    ee_count == 1
}

fn disk_from_table(size: u64, ss: u32, tab: &Table, using_backup: bool) -> Result<Disk> {
    let n = size / u64::from(ss);
    let mut d = Disk::new(size, ss, Scheme::Gpt)?;
    d.primary_valid = !using_backup;
    d.backup_valid = using_backup;
    d.using_backup = using_backup;
    d.disk_id = tab.disk_id.clone();
    d.first_usable = tab.first;
    d.last_usable = tab.last;
    d.gpt.count = tab.count;
    d.gpt.stride = tab.stride;
    let span = d.gpt.array_sectors(ss);
    d.gpt.arrays = [2, n.saturating_sub(1 + span)];
    if !using_backup {
        d.gpt.arrays[0] = tab.array;
    }
    for (i, entry) in tab.entries.chunks_exact(tab.stride as usize).enumerate() {
        if entry[..16].iter().all(|&x| x == 0) {
            continue;
        }
        let start = u64le(entry, 32);
        let end = u64le(entry, 40);
        let sectors = end
            .checked_sub(start)
            .and_then(|x| x.checked_add(1))
            .unwrap_or_default();
        let name = utf16(&entry[56..128]);
        d.partitions.push(Partition {
            number: i as u32 + 1,
            start,
            sectors,
            name,
            kind: guid(entry, 0),
            id: guid(entry, 16),
            attrs: u64le(entry, 48),
            ..Default::default()
        });
    }
    d.partitions.sort_by_key(|p| p.start);
    Ok(d)
}

/// 深度诊断 GPT/MBR 分区表（含主备表校验、扩容偏移检测、保护性 MBR 校验及修复建议）。
pub fn diagnose_table(
    r: &mut (impl Read + Seek),
    size: u64,
    sector_size: u32,
) -> Result<TableDiagnosis> {
    let n = geometry(size, sector_size)?;
    let s = u64::from(sector_size);
    let mbr = get(r, 0, sector_size as usize)?;
    let signed = u16le(&mbr, 510) == 0xaa55;
    let entries = &mbr[446..510];
    let protective = signed && entries.as_chunks::<16>().0.iter().any(|e| e[4] == 0xee);
    let normal = signed
        && entries
            .as_chunks::<16>()
            .0
            .iter()
            .any(|e| !matches!(e[4], 0 | 0xee) && matches!(e[0], 0 | 0x80) && u32le(e, 12) > 0);
    let primary = if n >= 4 {
        get(r, s, sector_size as usize).and_then(|v| parse(r, n, sector_size, 1, &v))
    } else {
        Err(bad("镜像过小"))
    };
    let tail_backup = if n >= 4 {
        get(r, (n - 1) * s, sector_size as usize).and_then(|v| parse(r, n, sector_size, n - 1, &v))
    } else {
        Err(bad("镜像过小"))
    };

    let has_gpt_hint = protective
        || primary.is_ok()
        || tail_backup.is_ok()
        || (n >= 4 && get(r, s, sector_size as usize).is_ok_and(|v| v.starts_with(MAGIC)));

    if !has_gpt_hint {
        let d = crate::read_table(r, size, sector_size)?;
        let mut recommendations = Vec::new();
        if d.scheme == Scheme::Mbr && !d.issues.is_empty() {
            recommendations.push("建议检查 MBR/EBR 链并从分区表备份还原或搜索丢失分区".into());
        } else if d.scheme == Scheme::Raw {
            recommendations.push("未检测到分区表，可初始化 GPT/MBR 或执行丢失分区搜索".into());
        }
        return Ok(TableDiagnosis {
            scheme: d.scheme,
            primary_valid: d.primary_valid,
            backup_valid: d.backup_valid,
            backup_relocated: None,
            conflict: d.read_only,
            protective_mbr_valid: false,
            usable_expandable_sectors: 0,
            can_auto_repair: false,
            issues: d.issues,
            recommendations,
        });
    }

    let mut issues = Vec::new();
    let mut recommendations = Vec::new();
    let pmbr_ok = protective_mbr_ok(&mbr, n);

    let mut backup_relocated = None;
    if let Ok(p) = &primary
        && p.alt != n - 1
        && p.alt >= 2
        && p.alt < n - 1
    {
        if get(r, p.alt * s, sector_size as usize)
            .and_then(|v| parse(r, n, sector_size, p.alt, &v))
            .is_ok()
        {
            backup_relocated = Some(p.alt);
            issues.push(format!(
                "检测到磁盘已扩容：旧备份 GPT 位于 LBA {}，当前末扇区为 LBA {}",
                p.alt,
                n - 1
            ));
        } else {
            issues.push(format!(
                "主 GPT 指向的旧备份位置 LBA {} 无效，且盘尾 LBA {} 缺少备份 GPT",
                p.alt,
                n - 1
            ));
        }
    }

    if let Err(e) = &primary {
        issues.push(format!("主 GPT 校验失败：{e}"));
    }
    if let Err(e) = &tail_backup
        && backup_relocated.is_none()
    {
        issues.push(format!("盘尾备份 GPT 校验失败：{e}"));
    }

    let mut conflict = false;
    if let (Ok(p), Ok(b)) = (&primary, &tail_backup)
        && (p.disk_id != b.disk_id
            || p.entries != b.entries
            || p.first != b.first
            || p.last != b.last
            || p.count != b.count
            || p.stride != b.stride)
    {
        conflict = true;
        issues.push("主 GPT 与备份 GPT 内容不一致（存在冲突）".into());
        recommendations.push("请核对分区后显式选择以主表为准或以备表为准执行修复".into());
    }
    if normal {
        conflict = true;
        issues.push("检测到混合 MBR/GPT 条目，自动修复不会覆盖非保护性 MBR 分区项".into());
        recommendations.push("确认不需要混合 MBR 后，可使用显式主/备表修复重建标准保护性 MBR".into());
    }
    if !pmbr_ok {
        issues.push(format!(
            "保护性 MBR 缺失或边界不规范（期望 0xEE 起点 LBA 1，长度 {}）",
            (n - 1).min(u64::from(u32::MAX))
        ));
    }

    let mut usable_expandable_sectors = 0u64;
    if let Some(tab) = primary.as_ref().ok().or(tail_backup.as_ref().ok()) {
        let span = (u64::from(tab.count) * u64::from(tab.stride)).div_ceil(s);
        let reserved = span.max(16_384 / s);
        let max_last = n.saturating_sub(2 + reserved);
        if max_last > tab.last {
            usable_expandable_sectors = max_last - tab.last;
            recommendations.push(format!(
                "磁盘末尾有 {usable_expandable_sectors} 扇区未纳入 GPT 可用范围，可使用 FromPrimary(expand_usable=true) 扩展"
            ));
        }
    }

    let primary_valid = primary.is_ok();
    let backup_valid = tail_backup.is_ok();
    let needs_repair =
        !primary_valid || !backup_valid || !pmbr_ok || backup_relocated.is_some();
    let can_auto_repair =
        !conflict && needs_repair && (primary_valid || backup_valid);

    if can_auto_repair {
        if !primary_valid && backup_valid {
            recommendations.push("可自动从盘尾备份 GPT 重构主 GPT 与保护性 MBR".into());
        } else if primary_valid && (!backup_valid || backup_relocated.is_some()) {
            recommendations.push("可自动从主 GPT 重构盘尾备份 GPT 并清理旧位置签名".into());
        } else if !pmbr_ok {
            recommendations.push("主备 GPT 完好，可自动修正保护性 MBR".into());
        }
    } else if !primary_valid && !backup_valid {
        recommendations.push("主备 GPT 均损坏，建议使用丢失分区搜索重建分区表或从备份文件还原".into());
    }

    Ok(TableDiagnosis {
        scheme: Scheme::Gpt,
        primary_valid,
        backup_valid,
        backup_relocated,
        conflict,
        protective_mbr_valid: pmbr_ok,
        usable_expandable_sectors,
        can_auto_repair,
        issues,
        recommendations,
    })
}

/// 在隔离副本上执行 GPT 主备表深度修复，自动重算 CRC32、修正保护性 MBR 并回读验证。
pub fn repair_gpt(
    rw: &mut (impl Read + Write + Seek),
    size: u64,
    sector_size: u32,
    mode: GptRepairMode,
) -> Result<Disk> {
    let n = geometry(size, sector_size)?;
    ensure(
        size.is_multiple_of(u64::from(sector_size)),
        "镜像末尾存在不完整扇区，禁止修复 GPT",
    )?;
    ensure(n >= 4, "镜像过小，无法容纳 GPT")?;
    let s = u64::from(sector_size);
    let ss = sector_size as usize;
    let mbr = get(rw, 0, ss)?;
    let primary = get(rw, s, ss).and_then(|v| parse(rw, n, sector_size, 1, &v));
    let tail_backup = get(rw, (n - 1) * s, ss).and_then(|v| parse(rw, n, sector_size, n - 1, &v));
    let diag = diagnose_table(rw, size, sector_size)?;

    if mode == GptRepairMode::FixProtectiveMbrOnly {
        ensure(
            primary.is_ok() || tail_backup.is_ok(),
            "未检测到有效 GPT，拒绝仅修复保护性 MBR",
        )?;
        let mut new_mbr = mbr;
        if crate::probe::is_vbr(&new_mbr) {
            new_mbr[..446].fill(0);
        }
        new_mbr[446..510].fill(0);
        new_mbr[447..450].copy_from_slice(&[0, 2, 0]);
        new_mbr[450] = 0xee;
        new_mbr[451..454].fill(0xff);
        w32(&mut new_mbr, 454, 1);
        w32(&mut new_mbr, 458, (n - 1).min(u64::from(u32::MAX)) as u32);
        w16(&mut new_mbr, 510, 0xaa55);
        put(rw, 0, &new_mbr)?;
        rw.flush()?;
        return crate::read(rw, size, sector_size);
    }

    let (mut disk, stale_backup_lba) = match mode {
        GptRepairMode::Auto => {
            ensure(
                !diag.conflict,
                "主备 GPT 存在内容冲突或混合 MBR，请显式指定以主表或备表为准修复",
            )?;
            if let Ok(p) = &primary {
                ensure(!p.extended, "主 GPT 含未识别的扩展字段，保留只读")?;
                let stale = (p.alt != n - 1 && p.alt >= 2 && p.alt < n - 1).then_some(p.alt);
                (disk_from_table(size, sector_size, p, false)?, stale)
            } else if let Ok(b) = &tail_backup {
                ensure(!b.extended, "备份 GPT 含未识别的扩展字段，保留只读")?;
                (disk_from_table(size, sector_size, b, true)?, None)
            } else {
                return Err(bad("主备 GPT 均损坏，无法自动重构，请先搜索丢失分区"));
            }
        }
        GptRepairMode::FromPrimary { expand_usable } => {
            let p = primary.map_err(|e| bad(format!("主 GPT 无效，无法作为修复基准：{e}")))?;
            ensure(!p.extended, "主 GPT 含未识别的扩展字段，保留只读")?;
            let stale = (p.alt != n - 1 && p.alt >= 2 && p.alt < n - 1).then_some(p.alt);
            let mut d = disk_from_table(size, sector_size, &p, false)?;
            if expand_usable {
                let span = d.gpt.array_sectors(sector_size);
                let reserved = span.max(16_384 / s);
                let max_last = n.saturating_sub(2 + reserved);
                if max_last > d.last_usable {
                    d.last_usable = max_last;
                }
            }
            (d, stale)
        }
        GptRepairMode::FromBackup => {
            if let Ok(b) = &tail_backup {
                ensure(!b.extended, "备份 GPT 含未识别的扩展字段，保留只读")?;
                (disk_from_table(size, sector_size, b, true)?, None)
            } else if let Some(old_alt) = diag.backup_relocated {
                let raw = get(rw, old_alt * s, ss)?;
                let b = parse(rw, n, sector_size, old_alt, &raw)?;
                ensure(!b.extended, "旧备份 GPT 含未识别的扩展字段，保留只读")?;
                (disk_from_table(size, sector_size, &b, true)?, Some(old_alt))
            } else {
                return Err(bad("未找到有效的备份 GPT"));
            }
        }
        GptRepairMode::FixProtectiveMbrOnly => unreachable!(),
    };

    // 确保备份数组置于新盘尾，并校验整体几何合法性。
    let span = disk.gpt.array_sectors(sector_size);
    disk.gpt.arrays[1] = n
        .checked_sub(1 + span)
        .ok_or_else(|| bad("镜像容量不足以容纳备份 GPT 条目数组"))?;
    disk.validate()?;
    disk.save(rw)?;

    // 若磁盘扩容导致旧备份位置存在残留 "EFI PART" 签名，且该扇区不在任何分区范围内，则安全清除签名。
    if let Some(old_lba) = stale_backup_lba
        && old_lba != 1
        && old_lba != n - 1
        && !disk
            .partitions
            .iter()
            .any(|p| p.start <= old_lba && p.end() >= old_lba)
    {
        let mut old_sec = get(rw, old_lba * s, ss)?;
        if old_sec.starts_with(MAGIC) {
            old_sec[..8].fill(0);
            put(rw, old_lba * s, &old_sec)?;
            rw.flush()?;
        }
    }

    let verified = crate::read(rw, size, sector_size)?;
    ensure(
        verified.scheme == Scheme::Gpt
            && verified.primary_valid
            && verified.backup_valid
            && !verified.read_only,
        "GPT 修复后回读校验未通过",
    )?;
    Ok(verified)
}
