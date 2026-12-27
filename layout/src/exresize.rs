//! exFAT growth and shrink with safe tail-file cluster relocation.
use crate::{
    ResizeAssessment, ResizeBlocker,
    allocation::{LIMIT, Map},
    change::{pct, relocate},
    format::{exfat_checksum, fail, zero},
    util::*,
};
use std::collections::HashSet;
use std::io::{Read, Result, Seek, SeekFrom, Write};

struct Meter<'a, R, F> {
    rw: &'a mut R,
    cb: &'a mut F,
    n: u64,
    at: u64,
    total: u64,
    stopped: bool,
}
impl<R: Read, F: FnMut(u64, u64) -> bool> Read for Meter<'_, R, F> {
    fn read(&mut self, b: &mut [u8]) -> Result<usize> {
        self.n += 1;
        if self.stopped
            || self.n > 32_000_000
            || (self.n.is_multiple_of(256) && !(self.cb)(self.at, self.total))
        {
            self.stopped = true;
            return Err(std::io::Error::other("卷校验已取消或超过读取预算"));
        }
        self.rw.read(b)
    }
}
impl<R: Seek, F> Seek for Meter<'_, R, F> {
    fn seek(&mut self, p: SeekFrom) -> Result<u64> {
        self.rw.seek(p)
    }
}

fn audit(
    rw: &mut (impl Read + Seek),
    bytes: u64,
    at: u64,
    total: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    progress(cb, at, total)?;
    let mut meter = Meter {
        rw,
        cb,
        n: 0,
        at,
        total,
        stopped: false,
    };
    let mut reader =
        ferrosys::exfat::Reader::open(Region::new(&mut meter, 0, bytes)).map_err(fail)?;
    let check = reader.scan();
    ensure(
        !meter.stopped && check.source_failures().is_empty() && !check.is_truncated(),
        "exFAT 元数据未完成校验",
    )?;
    if let Some(a) = check.anomalies().first() {
        return Err(bad(format!("exFAT 一致性检查出现异常，{}", a.detail)));
    }
    Ok(())
}

fn boot_copy(rw: &mut (impl Read + Seek), s: u64, at: u64) -> Result<Vec<u8>> {
    let data = get(rw, at, (12 * s) as usize)?;
    let (body, crc) = data.split_at((11 * s) as usize);
    let expected = exfat_checksum(body);
    ensure(
        crc.as_chunks::<4>()
            .0
            .iter()
            .all(|b| u32le(b, 0) == expected)
            && &body[3..11] == b"EXFAT   "
            && u16le(body, 510) == 0xaa55,
        "exFAT 引导校验失败",
    )?;
    Ok(data)
}

/// Require two coherent boot areas before changing metadata or position.
pub(crate) fn boot_pair(
    rw: &mut (impl Read + Seek),
    len: u64,
    ss: u32,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let s = u64::from(ss);
    let main = boot_copy(rw, s, 0)?;
    let mirror = boot_copy(rw, s, 12 * s)?;
    let clusters = u64::from(u32le(&main, 92));
    ensure(
        main[108] == ss.trailing_zeros() as u8
            && main[109] <= 25 - main[108]
            && main[110] == 1
            && u16le(&main, 106) == 0
            && main[..106] == mirror[..106]
            && main[108..112] == mirror[108..112]
            && main[113..] == mirror[113..]
            && u64le(&main, 72) <= len / s
            && clusters > 0
            && clusters.div_ceil(8) <= LIMIT,
        "exFAT 引导信息、簇位图或卸载状态异常",
    )?;
    Ok((main, mirror))
}

pub(crate) fn verify(
    rw: &mut (impl Read + Seek),
    len: u64,
    ss: u32,
    at: u64,
    total: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    boot_pair(rw, len, ss)?;
    audit(rw, len, at, total, cb)
}

pub(crate) fn resize(
    rw: &mut (impl Read + Write + Seek),
    ss: u32,
    old: u64,
    new: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let s = u64::from(ss);
    let total = old.max(new);
    let (mut boot, mut second) = boot_pair(rw, old, ss)?;
    let spc = 1u64 << boot[109];
    let cluster = spc * s;
    let sectors = u64le(&boot, 72);
    let fat = u64::from(u32le(&boot, 80));
    let fat_len = u64::from(u32le(&boot, 84));
    let heap = u64::from(u32le(&boot, 88));
    let count = u64::from(u32le(&boot, 92));
    let root = u64::from(u32le(&boot, 96));
    ensure(
        sectors <= old / s
            && heap < sectors
            && count == (sectors - heap) / spc
            && count > 0
            && count.div_ceil(8) <= LIMIT
            && fat >= 24
            && fat + fat_len <= heap
            && fat_len * s >= (count + 2) * 4
            && (2..count + 2).contains(&root),
        "exFAT 分区和簇堆几何不一致",
    )?;
    let new_sectors = new / s;
    ensure(
        new >= 1_048_576 && new_sectors > heap,
        "新容量不足以存放 exFAT 元数据",
    )?;
    let capacity = (new_sectors - heap) / spc;
    ensure(capacity.div_ceil(8) <= LIMIT, "exFAT 位图超过 128 MiB")?;
    let new_fat_len = fat_len.max(((capacity + 2) * 4).div_ceil(s));
    let new_heap = if fat + new_fat_len <= heap {
        heap
    } else {
        align(fat + new_fat_len, spc)
    };
    ensure(
        new_heap < new_sectors && new_heap <= u64::from(u32::MAX),
        "exFAT 簇堆起点越界",
    )?;
    let new_count = (new_sectors - new_heap) / spc;
    ensure(
        new_count > 0 && new_count <= 0xfffffff5 && (new_heap == heap || new_count >= count),
        "无法为扩展 FAT 表保留数据空间",
    )?;
    audit(rw, old, total / 50, total, cb)?;

    let root_pos = heap * s + (root - 2) * cluster;
    let directory = get(rw, root_pos, cluster.min(65536) as usize)?;
    let mut entries = directory
        .as_chunks::<32>()
        .0
        .iter()
        .enumerate()
        .take_while(|(_, e)| e[0] != 0)
        .filter(|(_, e)| e[0] == 0x81);
    let (slot, entry) = entries
        .next()
        .ok_or_else(|| bad("首个根目录簇中未找到分配位图"))?;
    ensure(
        entries.next().is_none() && entry[1] == 0,
        "发现多份分配位图",
    )?;
    let first = u64::from(u32le(entry, 20));
    let bitmap_len = u64le(entry, 24);
    ensure(
        bitmap_len == count.div_ceil(8) && first >= 2 && first - 2 < count,
        "exFAT 位图长度或起点异常",
    )?;
    let bitmap_clusters = bitmap_len.div_ceil(cluster);
    ensure(bitmap_clusters <= count - (first - 2), "exFAT 位图簇链越界")?;
    let chain = get(rw, fat * s + first * 4, (bitmap_clusters * 4) as usize)?;
    for (i, word) in chain.as_chunks::<4>().0.iter().enumerate() {
        let next = u64::from(u32le(word, 0));
        let valid = if i + 1 == bitmap_clusters as usize {
            next == 0xffffffff
        } else {
            next == first + i as u64 + 1
        };
        ensure(valid, "暂不调整分配位图本身碎片化的 exFAT")?;
    }
    let bytes = get(rw, heap * s + (first - 2) * cluster, bitmap_len as usize)?;
    let mut map = Map::load(bytes, count)?;
    map.free(first - 2, bitmap_clusters)?;

    // 若缩小且尾部仍有已分配簇（除已释放的旧分配位图外），规划并执行普通文件数据簇无损搬移。
    let mut tail_plan = None;
    if new_count < count && map.occupied_from(new_count) {
        let plan = plan_exfat_tail(
            rw, &mut map, s, fat, heap, cluster, count, new_count, root,
        )?;
        tail_plan = Some(plan);
    }

    map.resize(new_count)?;
    let new_bitmap_len = new_count.div_ceil(8);
    let new_bitmap_clusters = new_bitmap_len.div_ceil(cluster);
    let placement = map.allocate(first - 2, new_bitmap_clusters)? + 2;
    let percent = (map.count() * 100 / new_count) as u8;
    let mut raw = map.finish(new_bitmap_len, false)?;
    raw.resize((new_bitmap_clusters * cluster) as usize, 0);
    ensure(root < new_count + 2, "缩小后根目录将超出数据区")?;
    let mut new_chain = Vec::with_capacity(new_bitmap_clusters as usize * 4);
    for i in 0..new_bitmap_clusters {
        let next = if i + 1 == new_bitmap_clusters {
            u32::MAX
        } else {
            (placement + i + 1) as u32
        };
        new_chain.extend_from_slice(&next.to_le_bytes())
    }

    progress(cb, total / 10, total)?;
    if let Some(plan) = tail_plan {
        execute_exfat_tail(rw, &plan, s, fat, heap, cluster, total, cb)?;
    }
    if new_heap > heap {
        relocate(rw, heap * s, new_heap * s, count * cluster, &mut |a, b| {
            cb(pct(a, b, total, 10, 65), total)
        })?;
    }
    zero(rw, fat * s + first * 4, bitmap_clusters * 4, &mut |_, _| {
        true
    })?;
    let valid = (new_count.min(count) + 2) * 4;
    zero(rw, fat * s + valid, new_fat_len * s - valid, &mut |a, b| {
        cb(pct(a, b, total, 75, 8), total)
    })?;
    put(rw, fat * s + placement * 4, &new_chain)?;
    put(rw, new_heap * s + (placement - 2) * cluster, &raw)?;
    let mut replacement = *entry;
    w32(&mut replacement, 20, placement as u32);
    w64(&mut replacement, 24, new_bitmap_len);
    put(
        rw,
        new_heap * s + (root - 2) * cluster + slot as u64 * 32,
        &replacement,
    )?;
    for (vbr, pos) in [(&mut second, 12 * s), (&mut boot, 0)] {
        w64(vbr, 72, new_sectors);
        w32(vbr, 84, new_fat_len as u32);
        w32(vbr, 88, new_heap as u32);
        w32(vbr, 92, new_count as u32);
        vbr[112] = percent;
        let (body, tail) = vbr.split_at_mut((11 * s) as usize);
        let crc = exfat_checksum(body);
        for word in tail.as_chunks_mut::<4>().0 {
            w32(word, 0, crc)
        }
        put(rw, pos, vbr)?
    }
    rw.flush()?;
    verify(rw, new, ss, total / 10 * 9, total, cb)
}

fn exfat_set_checksum(set: &[u8]) -> u16 {
    let mut sum = 0u16;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(u16::from(b));
    }
    sum
}

struct ExFileMove {
    /// 目录项集内每个 32 字节条目所在的 (所属目录簇号, 簇内字节偏移)
    entry_locs: Vec<(u64, u64)>,
    set_bytes: Vec<u8>,
    /// 需要拷贝的数据簇对：(旧簇号, 新簇号)
    copies: Vec<(u64, u64)>,
    /// 若更新为 FAT 链，记录新 FAT 链全部簇号；否则保持 NoFatChain 连续
    new_chain: Option<Vec<u64>>,
    /// 原 FAT 链中被释放的高区簇号（需清零 FAT 槽）
    clear_fat: Vec<u64>,
}

struct ExTailPlan {
    moves: Vec<ExFileMove>,
    /// 被搬移簇的 old_cluster -> new_cluster 映射（用于定位搬移后目录项的新写入地址）
    cluster_remap: std::collections::HashMap<u64, u64>,
    total_clusters: u64,
}

fn read_exfat_chain(
    r: &mut (impl Read + Seek),
    fat_byte: u64,
    first: u64,
    len_bytes: u64,
    cluster: u64,
    count: u64,
    no_fat: bool,
) -> Result<Vec<u64>> {
    let need = len_bytes.div_ceil(cluster).max(1);
    let mut out = Vec::new();
    if no_fat {
        ensure(
            first >= 2 && first - 2 + need <= count,
            "exFAT 连续文件簇区越界",
        )?;
        for i in 0..need {
            out.push(first + i);
        }
        return Ok(out);
    }
    let mut seen = HashSet::new();
    let mut cur = first;
    while cur >= 2 {
        ensure(
            cur - 2 < count && seen.insert(cur),
            "exFAT 簇链越界或存在循环",
        )?;
        out.push(cur);
        let next = u64::from(u32le(&get(r, fat_byte + cur * 4, 4)?, 0));
        if next == u64::from(u32::MAX) {
            break;
        }
        ensure(next >= 2 && next - 2 < count, "exFAT 簇链断裂或含坏簇")?;
        cur = next;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn plan_exfat_tail(
    r: &mut (impl Read + Seek),
    map: &mut Map,
    s: u64,
    fat: u64,
    heap: u64,
    cluster: u64,
    count: u64,
    new_count: u64,
    root: u64,
) -> Result<ExTailPlan> {
    let fat_byte = fat * s;
    let heap_byte = heap * s;
    let mut visited_dirs = HashSet::new();
    let mut queue = vec![(root, false, cluster, true)];
    let mut candidates = Vec::new();

    while let Some((dir_c, no_fat, dir_len, is_root)) = queue.pop() {
        ensure(visited_dirs.insert(dir_c), "exFAT 目录成环，拒绝缩小")?;
        let dir_clusters = read_exfat_chain(r, fat_byte, dir_c, dir_len, cluster, count, no_fat)?;
        if is_root {
            ensure(
                dir_clusters.iter().all(|&c| c - 2 < new_count),
                "exFAT 根目录簇位于缩小区域之外",
            )?;
        }
        let mut entries_raw = Vec::with_capacity(dir_clusters.len() * cluster as usize);
        let mut slot_locs = Vec::with_capacity(dir_clusters.len() * (cluster as usize / 32));
        for c in dir_clusters {
            let base = heap_byte + (c - 2) * cluster;
            entries_raw.extend_from_slice(&get(r, base, cluster as usize)?);
            for k in 0..(cluster / 32) {
                slot_locs.push((c, k * 32));
            }
        }
        let slots = entries_raw.as_chunks::<32>().0;
        let mut i = 0usize;
        while i < slots.len() {
            let e = &slots[i];
            match e[0] {
                0x00 => break,
                0x82 if is_root => {
                    let fc = u64::from(u32le(e, 20));
                    let ulen = u64le(e, 24);
                    let uc = read_exfat_chain(r, fat_byte, fc, ulen, cluster, count, false)?;
                    ensure(
                        uc.iter().all(|&c| c - 2 < new_count),
                        "exFAT Up-case 表位于缩小区域外",
                    )?;
                    i += 1;
                }
                0x85 => {
                    let sec = usize::from(e[1]);
                    ensure(sec >= 2 && i + 1 + sec <= slots.len(), "exFAT 目录项集损坏")?;
                    let attrs = u16le(e, 4);
                    let stream = &slots[i + 1];
                    ensure(stream[0] == 0xc0, "exFAT 缺少流扩展条目")?;
                    let flags = stream[1];
                    let fc = u64::from(u32le(stream, 20));
                    let dlen = u64le(stream, 24);
                    let child_no_fat = flags & 0x02 != 0;
                    let is_dir = attrs & 0x10 != 0;
                    if is_dir && fc >= 2 {
                        let chain = read_exfat_chain(
                            r,
                            fat_byte,
                            fc,
                            dlen.max(cluster),
                            cluster,
                            count,
                            child_no_fat,
                        )?;
                        if chain.iter().any(|&c| c - 2 >= new_count) {
                            let set_bytes = entries_raw[i * 32..(i + 1 + sec) * 32].to_vec();
                            let entry_locs = slot_locs[i..=i + sec].to_vec();
                            candidates.push((entry_locs, set_bytes, child_no_fat, chain));
                        }
                        queue.push((fc, child_no_fat, dlen.max(cluster), false));
                    } else if !is_dir && dlen > 0 && fc >= 2 {
                        let chain =
                            read_exfat_chain(r, fat_byte, fc, dlen, cluster, count, child_no_fat)?;
                        if chain.iter().any(|&c| c - 2 >= new_count) {
                            let set_bytes = entries_raw[i * 32..(i + 1 + sec) * 32].to_vec();
                            let entry_locs = slot_locs[i..=i + sec].to_vec();
                            candidates.push((entry_locs, set_bytes, child_no_fat, chain));
                        }
                    }
                    i += 1 + sec;
                }
                _ => i += 1,
            }
        }
    }

    let mut moves = Vec::with_capacity(candidates.len());
    let mut cluster_remap = std::collections::HashMap::new();
    let mut total_clusters = 0u64;
    let mut low_cursor = 1u64;

    for (entry_locs, mut set_bytes, was_no_fat, chain) in candidates {
        let need = chain.len() as u64;
        // 策略：若原本是 NoFatChain 且能在低区找到整段连续空闲，则整段迁移保持 NoFatChain；
        // 否则（或原本就是 FAT 链），将越界簇逐个搬到低区空闲簇并写为标准 FAT 链。
        let contiguous_dst = if was_no_fat {
            let mut found = None;
            let mut run = 0u64;
            for bit in 0..new_count {
                if map.bit(bit) {
                    run = 0;
                } else {
                    run += 1;
                    if run == need {
                        found = Some(bit + 1 - need);
                        break;
                    }
                }
            }
            found
        } else {
            None
        };

        if let Some(dst_bit) = contiguous_dst {
            let dst_first = dst_bit + 2;
            let allocated = map.allocate(dst_bit, need)?;
            ensure(allocated == dst_bit, "exFAT 连续空闲区分配冲突")?;
            let mut copies = Vec::with_capacity(chain.len());
            for (idx, &old_c) in chain.iter().enumerate() {
                let new_c = dst_first + idx as u64;
                map.free(old_c - 2, 1)?;
                copies.push((old_c, new_c));
                cluster_remap.insert(old_c, new_c);
            }
            total_clusters += need;
            w32(&mut set_bytes, 32 + 20, dst_first as u32);
            let csum = exfat_set_checksum(&set_bytes);
            w16(&mut set_bytes, 2, csum);
            moves.push(ExFileMove {
                entry_locs,
                set_bytes,
                copies,
                new_chain: None,
                clear_fat: Vec::new(),
            });
        } else {
            let mut new_chain = Vec::with_capacity(chain.len());
            let mut copies = Vec::new();
            let mut clear_fat = Vec::new();
            for &old_c in &chain {
                if old_c - 2 < new_count {
                    new_chain.push(old_c);
                } else {
                    let (dst_bit, got) = map.take_low(&mut low_cursor, new_count, 1)?;
                    ensure(got == 1 && dst_bit < new_count, "exFAT 低区空闲簇不足")?;
                    let new_c = dst_bit + 2;
                    map.free(old_c - 2, 1)?;
                    copies.push((old_c, new_c));
                    cluster_remap.insert(old_c, new_c);
                    if !was_no_fat {
                        clear_fat.push(old_c);
                    }
                    new_chain.push(new_c);
                }
            }
            total_clusters += copies.len() as u64;
            set_bytes[32 + 1] &= !0x02;
            w32(&mut set_bytes, 32 + 20, new_chain[0] as u32);
            let csum = exfat_set_checksum(&set_bytes);
            w16(&mut set_bytes, 2, csum);
            moves.push(ExFileMove {
                entry_locs,
                set_bytes,
                copies,
                new_chain: Some(new_chain),
                clear_fat,
            });
        }
    }

    ensure(
        !map.occupied_from(new_count),
        "缩小区域内仍存在无法搬移的已分配簇，请检查卷一致性或调整目标大小",
    )?;
    Ok(ExTailPlan {
        moves,
        cluster_remap,
        total_clusters,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_exfat_tail(
    rw: &mut (impl Read + Write + Seek),
    plan: &ExTailPlan,
    s: u64,
    fat: u64,
    heap: u64,
    cluster: u64,
    total: u64,
    cb: &mut impl FnMut(u64, u64) -> bool,
) -> Result<()> {
    let fat_byte = fat * s;
    let heap_byte = heap * s;
    let mut buf = vec![0u8; cluster as usize];
    let mut check = vec![0u8; cluster as usize];
    let mut done = 0u64;
    let total_c = plan.total_clusters.max(1);

    // 第一阶段：把所有被搬移的数据簇和目录簇拷贝到低区空闲簇并逐字节回读校验
    for mv in &plan.moves {
        for &(old_c, new_c) in &mv.copies {
            progress(cb, pct(done, total_c, total, 10, 50), total)?;
            let src_off = heap_byte + (old_c - 2) * cluster;
            let dst_off = heap_byte + (new_c - 2) * cluster;
            rw.seek(SeekFrom::Start(src_off))?;
            rw.read_exact(&mut buf)?;
            put(rw, dst_off, &buf)?;
            rw.seek(SeekFrom::Start(dst_off))?;
            rw.read_exact(&mut check)?;
            ensure(buf == check, "搬移 exFAT 尾部簇后回读不一致")?;
            done += 1;
        }
    }

    // 第二阶段：更新所有 FAT 链并清理原高区 FAT 槽
    for mv in &plan.moves {
        if let Some(chain) = &mv.new_chain {
            for (idx, &c) in chain.iter().enumerate() {
                let next = if idx + 1 == chain.len() {
                    u32::MAX
                } else {
                    chain[idx + 1] as u32
                };
                put(rw, fat_byte + c * 4, &next.to_le_bytes())?;
            }
        }
        for &old_c in &mv.clear_fat {
            put(rw, fat_byte + old_c * 4, &0u32.to_le_bytes())?;
        }
    }

    // 第三阶段：在各目录的最终落地簇上更新目录项集与校验和
    for mv in &plan.moves {
        for (idx, &(dir_c, slot_off)) in mv.entry_locs.iter().enumerate() {
            let final_dir = plan.cluster_remap.get(&dir_c).copied().unwrap_or(dir_c);
            let off = heap_byte + (final_dir - 2) * cluster + slot_off;
            put(rw, off, &mv.set_bytes[idx * 32..(idx + 1) * 32])?;
        }
    }
    Ok(())
}

/// 调整 exFAT 分区前的只读安全可行性评估。
pub(crate) fn assess_resize(
    r: &mut (impl Read + Seek),
    partition: u32,
    ss: u32,
    current_sectors: u64,
    target_sectors: u64,
    max_sectors: u64,
) -> Result<ResizeAssessment> {
    let s = u64::from(ss);
    let old_len = current_sectors * s;
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();
    let (boot, _) = match boot_pair(r, old_len, ss) {
        Ok(pair) => pair,
        Err(e) => {
            blockers.push(ResizeBlocker {
                code: "EXFAT_BOOT_INVALID".into(),
                detail: e.to_string(),
                blocking_sector: Some(0),
            });
            return Ok(ResizeAssessment {
                partition,
                fs: "exFAT".into(),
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

    let spc = 1u64 << boot[109];
    let cluster = spc * s;
    let fat = u64::from(u32le(&boot, 80));
    let heap = u64::from(u32le(&boot, 88));
    let count = u64::from(u32le(&boot, 92));
    let root = u64::from(u32le(&boot, 96));

    let root_pos = heap * s + (root - 2) * cluster;
    let directory = get(r, root_pos, cluster.min(65536) as usize)?;
    let bm_entry = directory
        .as_chunks::<32>()
        .0
        .iter()
        .take_while(|e| e[0] != 0)
        .find(|e| e[0] == 0x81);
    let mut used_clusters = 0u64;
    let mut tail_clusters = 0u64;
    let target_count = target_sectors.saturating_sub(heap) / spc;

    if let Some(entry) = bm_entry {
        let first = u64::from(u32le(entry, 20));
        let bitmap_len = u64le(entry, 24);
        let bitmap_clusters = bitmap_len.div_ceil(cluster);
        if bitmap_len <= LIMIT
            && first >= 2
            && let Ok(raw) = get(r, heap * s + (first - 2) * cluster, bitmap_len as usize)
            && let Ok(mut map) = Map::load(raw, count)
        {
            let _ = map.free(first - 2, bitmap_clusters);
            used_clusters = map.count();
            for bit in target_count..count {
                if map.bit(bit) {
                    tail_clusters += 1;
                }
            }
            if target_count < count
                && map.occupied_from(target_count)
                && let Err(e) = plan_exfat_tail(
                    r,
                    &mut map,
                    s,
                    fat,
                    heap,
                    cluster,
                    count,
                    target_count,
                    root,
                )
            {
                blockers.push(ResizeBlocker {
                    code: "EXFAT_TAIL_BLOCKED".into(),
                    detail: e.to_string(),
                    blocking_sector: Some(heap + target_count * spc),
                });
            }
        }
    } else {
        blockers.push(ResizeBlocker {
            code: "EXFAT_NO_BITMAP".into(),
            detail: "根目录首簇未找到分配位图".into(),
            blocking_sector: Some(heap),
        });
    }

    let min_clusters = used_clusters.saturating_add(16).max(root.saturating_sub(1));
    let min_sectors = (heap + min_clusters * spc)
        .max((1_048_576u64).div_ceil(s))
        .min(current_sectors);
    if target_sectors < min_sectors {
        blockers.push(ResizeBlocker {
            code: "EXFAT_BELOW_MIN".into(),
            detail: format!("目标容量 {target_sectors} 扇区低于 exFAT 最小安全容量 {min_sectors} 扇区"),
            blocking_sector: Some(min_sectors),
        });
    }
    if target_sectors > max_sectors {
        blockers.push(ResizeBlocker {
            code: "TARGET_EXCEEDS_MAX".into(),
            detail: format!("目标容量 {target_sectors} 扇区超出右侧最大可用 {max_sectors} 扇区"),
            blocking_sector: Some(max_sectors),
        });
    }
    let relocation_bytes = if target_sectors < current_sectors {
        tail_clusters.saturating_mul(cluster)
    } else {
        0
    };
    if relocation_bytes > 0 {
        warnings.push(format!(
            "缩小 exFAT 分区预计搬移尾部 {tail_clusters} 个数据簇（{} 字节）",
            relocation_bytes
        ));
    }

    Ok(ResizeAssessment {
        partition,
        fs: "exFAT".into(),
        current_sectors,
        target_sectors,
        min_sectors,
        max_sectors,
        feasible: blockers.is_empty(),
        relocation_bytes,
        warnings,
        blockers,
    })
}
