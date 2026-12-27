//! FAT and exFAT. All FAT entries, bitmap bits and cluster numbers are
//! validated against the selected partition before use.
use super::*;

pub(super) struct Fat {
    bits: u8,
    fat: u64,
    fat_bytes: u64,
    data: u64,
    count: u32,
    cluster: u64,
    fixed: Option<(u64, u64)>,
    root: u32,
    cached_start: u64,
    cache: Vec<u8>,
    bitmap: Option<Bitmap>,
    active: u8,
    upcase: Option<(u32, u64)>,
    mirror: bool,
}

#[derive(Default)]
struct Record {
    name: String,
    start: u32,
    size: u64,
    valid: u64,
    no_fat: bool,
    directory: bool,
    deleted: bool,
    modified: String,
    created: String,
    accessed: String,
    attributes: String,
    short_name: String,
    note: String,
}

struct Directory {
    path: String,
    depth: usize,
    deleted: bool,
    map: Arc<Map>,
}

pub(super) fn open<R: Read + Seek>(
    s: &mut Source<'_, R>,
    b: &[u8],
) -> io::Result<(Fat, VolumeInfo)> {
    let ex = &b[3..11] == b"EXFAT   ";
    require(
        &b[510..512] == b"\x55\xaa",
        "未识别的文件系统或引导扇区损坏",
    )?;
    let (bps, spc, sectors, reserved, fat_sectors, fats, root_entries, root, active, bits_hint) =
        if ex {
            require(
                (9..=12).contains(&b[108]) && b[109] <= 25 - b[108],
                "exFAT 扇区或簇大小异常",
            )?;
            (
                1u64 << b[108],
                1u64 << b[109],
                le64(b, 72),
                le32(b, 80) as u64,
                le32(b, 84) as u64,
                b[110],
                0u64,
                le32(b, 96),
                (le16(b, 106) & 1) as u8,
                64,
            )
        } else {
            let fat32 = le16(b, 22) == 0;
            let mirror = le16(b, 40);
            let active = if fat32 && mirror & 0x80 != 0 {
                (mirror & 15) as u8
            } else {
                0
            };
            let sectors = if le16(b, 19) != 0 {
                le16(b, 19) as u64
            } else {
                le32(b, 32) as u64
            };
            (
                le16(b, 11) as u64,
                b[13] as u64,
                sectors,
                le16(b, 14) as u64,
                if fat32 {
                    le32(b, 36) as u64
                } else {
                    le16(b, 22) as u64
                },
                b[16],
                le16(b, 17) as u64,
                if fat32 { le32(b, 44) } else { 0 },
                active,
                if fat32 { 32 } else { 0 },
            )
        };
    require(
        (512..=4096).contains(&bps)
            && bps.is_power_of_two()
            && spc.is_power_of_two()
            && (ex || spc <= 128)
            && reserved > 0
            && fat_sectors > 0
            && (1..=2).contains(&fats)
            && active < fats,
        "未识别的文件系统或 FAT 参数损坏",
    )?;
    let total = mul(sectors, bps)?;
    let part = s.part.within(total)?;
    let cluster = bps * spc;
    let root_sector = reserved + fat_sectors * fats as u64;
    let root_bytes = root_entries * 32;
    let data_sector = if ex {
        le32(b, 88) as u64
    } else {
        root_sector + root_bytes.div_ceil(bps)
    };
    require(
        root_sector <= data_sector && data_sector < sectors,
        "FAT 数据区位置越界",
    )?;
    let available = (sectors - data_sector) / spc;
    let count = if ex { le32(b, 92) as u64 } else { available };
    require(
        count > 0 && count <= available && count <= 0xffff_fff5,
        "FAT 簇数量异常",
    )?;
    let bits = if ex {
        64
    } else if count < 4085 {
        12
    } else if count < 65525 {
        16
    } else {
        32
    };
    require(
        (ex && reserved >= 24)
            || (bits == 32 && bits_hint == 32 && count <= 0x0fff_fff5 && root_entries == 0)
            || (bits < 32 && bits_hint == 0 && root_entries > 0),
        "FAT 类型与簇数或根目录布局不符",
    )?;
    let fat_bytes = fat_sectors * bps;
    require(
        ((count + 2) * bits.min(32) as u64).div_ceil(8) <= fat_bytes,
        "FAT 长度不足以描述所有簇",
    )?;
    let mut fat = Fat {
        bits,
        fat: (reserved + active as u64 * fat_sectors) * bps,
        fat_bytes,
        data: data_sector * bps,
        count: count as u32,
        cluster,
        fixed: if root_entries > 0 {
            Some((root_sector * bps, root_bytes))
        } else {
            None
        },
        root,
        cached_start: 0,
        cache: Vec::new(),
        bitmap: None,
        active,
        upcase: None,
        mirror: !ex && fats == 2 && (bits != 32 || le16(b, 40) & 0x80 == 0),
    };
    let fs = if ex {
        "exFAT".to_string()
    } else {
        format!("FAT{bits}")
    };
    let mut label = String::new();
    let mut info = VolumeInfo {
        fs,
        bytes: total,
        block_size: cluster as u32,
        ..VolumeInfo::default()
    };
    let root_off = match fat.fixed {
        Some((off, _)) => off,
        None => fat.cluster_off(root)?,
    };
    let mut root_len = if root_entries == 0 {
        cluster
    } else {
        root_bytes
    };
    s.part = part;
    // Most volumes place their label and allocation bitmap in the first few
    // root slots. A full directory pass also checks these records.
    root_len = root_len.min(16 << 10);
    if !ex {
        let sig = if bits == 32 { 66 } else { 38 };
        if b[sig] == 0x29 {
            label = short_text(&b[sig + 5..sig + 16], s.opt.fat_gbk);
            if label == "NO NAME" {
                label.clear();
            }
        }
    }
    match s.read(root_off, root_len as usize) {
        Ok(raw) => {
            for slot in raw.as_chunks::<32>().0 {
                if slot[0] == 0 {
                    break;
                }
                if let Some(v) = fat.meta(s, slot)? {
                    label = v;
                }
            }
        }
        Err(err) => s.skip("读取根目录卷标失败", err)?,
    }
    info.label = label;
    let serial = le32(
        b,
        if ex {
            100
        } else if bits == 32 {
            67
        } else {
            39
        },
    );
    info.details = vec![
        ("逻辑扇区".into(), format!("{bps} B")),
        ("每簇扇区".into(), spc.to_string()),
        ("数据簇数".into(), count.to_string()),
        ("FAT 表数量".into(), fats.to_string()),
        ("活动 FAT".into(), (active + 1).to_string()),
        ("数据区起始扇区".into(), data_sector.to_string()),
        ("根目录字节位置（卷内）".into(), root_off.to_string()),
        (
            "卷序列号".into(),
            format!("{:04X}-{:04X}", serial >> 16, serial & 0xffff),
        ),
    ];
    if ex {
        if b[112] <= 100 {
            info.details
                .push(("引导区已用比例".into(), format!("{}%", b[112])));
        }
        let boot = s.read(0, (bps * 12) as usize)?;
        let check = boot[..(11 * bps) as usize]
            .iter()
            .enumerate()
            .filter(|(i, _)| !matches!(*i, 106 | 107 | 112))
            .fold(0u32, |c, (_, b)| c.rotate_right(1).wrapping_add(*b as u32));
        let valid = boot[(11 * bps) as usize..]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|v| le32(v, 0) == check);
        info.details.push((
            "引导区校验".into(),
            if valid { "通过" } else { "不匹配" }.into(),
        ));
        if !valid {
            s.warn("exFAT 引导区校验不匹配，建议核实镜像完整性");
        }
        if le16(b, 106) & 2 != 0 {
            s.warn("exFAT 标记为未正常卸载，位图可能与目录不同步");
        }
    }
    Ok((fat, info))
}

impl Fat {
    fn cluster_off(&self, c: u32) -> io::Result<u64> {
        require(c >= 2 && c - 2 < self.count, "数据簇号越界")?;
        Ok(self.data + (c - 2) as u64 * self.cluster)
    }
    fn meta<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        slot: &[u8],
    ) -> io::Result<Option<String>> {
        if self.bits == 64 {
            match slot[0] {
                0x83 if slot[1] <= 11 => {
                    return Ok(Some(utf16(&slot[2..2 + 2 * slot[1] as usize])))
                }
                0x82 => self.upcase = Some((le32(slot, 20), le64(slot, 24))),
                0x81 if slot[1] & 1 == self.active && self.bitmap.is_none() => {
                    let n = le64(slot, 24);
                    if n >= (self.count as u64).div_ceil(8) && n <= s.part.len {
                        match self.chain(s, le32(slot, 20), Some(n), false, false) {
                            Ok(map) => self.bitmap = Some(Bitmap::new(map.0)),
                            Err(err) => s.skip("exFAT 位图映射失败", err)?,
                        }
                    }
                }
                _ => {}
            }
        } else if slot[0] != 0xe5 && slot[11] & 0x3f == 0x08 {
            return Ok(Some(short_text(&slot[..11], s.opt.fat_gbk)));
        }
        Ok(None)
    }
    fn link<R: Read + Seek>(&mut self, s: &mut Source<'_, R>, c: u32) -> io::Result<u32> {
        let off = c as u64 * self.bits.min(32) as u64 / 8;
        let width = if self.bits < 32 { 2 } else { 4 };
        require(off + width <= self.fat_bytes, "FAT 表项越界")?;
        if off < self.cached_start || off + width > self.cached_start + self.cache.len() as u64 {
            let start = off & !65535;
            let n = (self.fat_bytes - start).min(65536 + 4);
            let updated = s.read(self.fat + start, n as usize)?;
            if self.mirror {
                let other = s.read(self.fat + self.fat_bytes + start, n as usize)?;
                if other != updated {
                    s.warn("FAT 表副本不一致，仅读取活动表");
                }
            }
            self.cached_start = start;
            self.cache = updated;
        }
        let i = (off - self.cached_start) as usize;
        Ok(match self.bits {
            12 => {
                (if c & 1 != 0 {
                    le16(&self.cache, i) >> 4
                } else {
                    le16(&self.cache, i) & 0xfff
                }) as u32
            }
            16 => le16(&self.cache, i) as u32,
            32 => le32(&self.cache, i) & 0x0fff_ffff,
            _ => le32(&self.cache, i),
        })
    }
    fn eoc(&self, v: u32) -> bool {
        v >= match self.bits {
            12 => 0xff8,
            16 => 0xfff8,
            32 => 0x0fff_fff8,
            _ => 0xffff_fff8,
        }
    }
    /// Returns the allocation and whether deleted data was inferred contiguous.
    fn chain<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        start: u32,
        len: Option<u64>,
        contiguous: bool,
        deleted: bool,
    ) -> io::Result<(Arc<Map>, bool)> {
        let mut m = Map::new(s.opt.max_fragments);
        if len == Some(0) {
            return Ok((m.finish(0)?, false));
        }
        if let Some(n) = len {
            require(n <= s.part.len, "文件大小超过卷容量")?;
        }
        let mut inferred = false;
        let ex = self.bits == 64;
        if deleted && ex && self.bitmap.is_none() {
            return Err(invalid("缺少可核实的分配位图，已跳过删除数据"));
        }
        let first = self.cluster_off(start)?;
        let clusters = len.map(|n| n.div_ceil(self.cluster));
        if deleted && !contiguous && self.link(s, start)? == 0 {
            inferred = true;
        }
        if contiguous || inferred {
            let n = clusters.unwrap_or(1);
            require(
                start as u64 - 2 + n <= self.count as u64,
                "连续簇越过数据区",
            )?;
            if deleted && !ex {
                for i in 0..n as u32 {
                    if i % 2048 == 0 {
                        check(s.stop)?;
                    }
                    require(self.link(s, start + i)? == 0, "候选簇已分配，跳过导出")?;
                }
            }
            m.disk(s.part, first, n * self.cluster)?;
        } else {
            if deleted && !ex {
                return Err(invalid("起始簇仍有占用标记，跳过导出"));
            }
            // Brent's cycle detection is constant-memory. A visited set for
            // smaller chains catches short loops before the expected size.
            let mut seen = HashSet::new();
            let mut checkpoint = start;
            let (mut step, mut power) = (0u64, 1u64);
            let mut c = start;
            loop {
                let n = m.mapped / self.cluster;
                if n.is_multiple_of(2048) {
                    check(s.stop)?;
                }
                require(n < self.count as u64, "簇链长度超过卷容量")?;
                require(n >= 262144 || seen.insert(c), "FAT 簇链含环")?;
                m.disk(s.part, self.cluster_off(c)?, self.cluster)?;
                let next = self.link(s, c)?;
                if Some(n + 1) == clusters {
                    require(
                        self.eoc(next) || (ex && deleted && next == 0),
                        "簇链尾与文件长度不符",
                    )?;
                    break;
                }
                if self.eoc(next) {
                    break;
                }
                if len.is_none() {
                    require(m.mapped <= 512 << 20, "目录超过 512 MiB 上限")?;
                }
                c = next;
                step += 1;
                require(c != checkpoint, "FAT 簇链含环")?;
                if step == power {
                    checkpoint = c;
                    power *= 2;
                    step = 0;
                }
            }
        }
        let size = len.unwrap_or(m.mapped);
        let map = m.finish(size)?;
        if deleted && ex {
            for (abs, n) in map.ranges() {
                let index = (abs - s.part.start - self.data) / self.cluster;
                let free = self
                    .bitmap
                    .as_mut()
                    .unwrap()
                    .free(s, index, n / self.cluster)?;
                require(free, "候选簇已重新分配，跳过导出")?;
            }
        }
        Ok((map, inferred))
    }

    fn probe_deleted_fat_dir<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        start: u32,
    ) -> io::Result<u64> {
        let mut count = 1u64;
        while count < 8 && (start as u64 - 2 + count) < self.count as u64 {
            let prev_off = self.cluster_off(start + count as u32 - 1)?;
            let tail = s.read(prev_off + self.cluster - 32, 32)?;
            if tail[0] == 0 {
                break;
            }
            let next_c = start + count as u32;
            if self.link(s, next_c)? != 0 {
                break;
            }
            let head = s.read(self.cluster_off(next_c)?, 32)?;
            let looks_like_slot = (head[11] == 0x0f && (head[0] == 0xe5 || (head[0] & 0x3f) <= 20))
                || (head[0] != 0
                    && head[11] & 0xc8 == 0
                    && (head[0] == 0xe5 || head[0] >= 32 || head[0] == 5));
            if !looks_like_slot {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    /// Evaluate cluster mapping and overwrite risk for both active and deleted FAT/exFAT items.
    fn eval_chain<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        start: u32,
        len: Option<u64>,
        contiguous: bool,
        deleted: bool,
        directory: bool,
    ) -> io::Result<(Option<Arc<Map>>, RecoveryHealth, bool)> {
        if !deleted {
            let (map, inferred) = self.chain(s, start, len, contiguous, false)?;
            return Ok((Some(map), RecoveryHealth::active(), inferred));
        }
        if len == Some(0) {
            let m = Map::new(s.opt.max_fragments).finish(0)?;
            return Ok((
                Some(m),
                RecoveryHealth::metadata_only("零长度删除文件，无数据簇"),
                false,
            ));
        }
        if let Some(n) = len {
            require(n <= s.part.len, "文件大小超过卷容量")?;
        }
        if start < 2 || start - 2 >= self.count {
            return Ok((
                None,
                RecoveryHealth::metadata_only("起始簇号无效或已清零，仅有删除元数据"),
                false,
            ));
        }
        let ex = self.bits == 64;
        if ex {
            let Some(_) = self.bitmap.as_ref() else {
                return Ok((
                    None,
                    RecoveryHealth::unknown("缺少可核实的 exFAT 分配位图，无法评估覆盖风险"),
                    false,
                ));
            };
            let first_off = self.cluster_off(start)?;
            let clusters = len.map(|n| n.div_ceil(self.cluster));
            let mut m = Map::new(s.opt.max_fragments);
            let mut inferred = false;
            if !contiguous && self.link(s, start)? == 0 {
                inferred = true;
            }
            if contiguous || inferred {
                let n = clusters.unwrap_or(1);
                if start as u64 - 2 + n > self.count as u64 {
                    return Ok((
                        None,
                        RecoveryHealth::metadata_only("连续簇范围越过数据区边界"),
                        inferred,
                    ));
                }
                m.disk(s.part, first_off, n * self.cluster)?;
            } else {
                let mut seen = HashSet::new();
                let mut c = start;
                loop {
                    let n = m.mapped / self.cluster;
                    if n.is_multiple_of(2048) {
                        check(s.stop)?;
                    }
                    if n >= self.count as u64 || (n < 262144 && !seen.insert(c)) {
                        return Ok((
                            None,
                            RecoveryHealth::metadata_only("exFAT 删除簇链损坏或含环"),
                            false,
                        ));
                    }
                    let Ok(off) = self.cluster_off(c) else {
                        return Ok((
                            None,
                            RecoveryHealth::metadata_only("exFAT 删除簇链越界"),
                            false,
                        ));
                    };
                    m.disk(s.part, off, self.cluster)?;
                    let next = self.link(s, c)?;
                    if Some(n + 1) == clusters {
                        if !(self.eoc(next) || next == 0) {
                            return Ok((
                                None,
                                RecoveryHealth::metadata_only("exFAT 簇链尾与文件长度不符"),
                                false,
                            ));
                        }
                        break;
                    }
                    if self.eoc(next) {
                        break;
                    }
                    if next == 0 {
                        // Partial FAT chain cleared midway; fall back to contiguous inference.
                        let target = clusters.unwrap_or(n + 1);
                        if start as u64 - 2 + target <= self.count as u64 {
                            m = Map::new(s.opt.max_fragments);
                            m.disk(s.part, first_off, target * self.cluster)?;
                            inferred = true;
                            break;
                        }
                        return Ok((
                            None,
                            RecoveryHealth::metadata_only("exFAT 簇链中断且无法推算剩余簇"),
                            false,
                        ));
                    }
                    if len.is_none() && m.mapped > 512 << 20 {
                        return Ok((
                            None,
                            RecoveryHealth::metadata_only("删除目录超过 512 MiB 上限"),
                            false,
                        ));
                    }
                    c = next;
                }
            }
            let size = len.unwrap_or(m.mapped);
            if size > m.mapped {
                return Ok((
                    None,
                    RecoveryHealth::metadata_only("exFAT 簇链不足以覆盖声明文件长度"),
                    inferred,
                ));
            }
            let map = m.finish(size)?;
            let mut total_units = 0u64;
            let mut conflicted = 0u64;
            let mut first_conflicted = false;
            let mut checked_first = false;
            for (abs, bytes) in map.ranges() {
                let index = (abs - s.part.start - self.data) / self.cluster;
                let cnt = bytes / self.cluster;
                let (used, head) = self.bitmap.as_mut().unwrap().conflicts(s, index, cnt)?;
                if !checked_first {
                    first_conflicted = head;
                    checked_first = true;
                }
                total_units = add(total_units, cnt)?;
                conflicted = conflicted.saturating_add(used);
            }
            let health = RecoveryHealth::from_conflicts(
                total_units,
                conflicted,
                first_conflicted,
                inferred,
                "簇",
            );
            let keep = conflicted == 0 || s.opt.allow_overwritten;
            return Ok((keep.then_some(map), health, inferred));
        }

        // FAT12 / FAT16 / FAT32 deleted file or directory.
        let first_link = self.link(s, start)?;
        let n = if directory && len.is_none() {
            if first_link == 0 {
                self.probe_deleted_fat_dir(s, start)?
            } else {
                1
            }
        } else {
            len.map_or(1, |v| v.div_ceil(self.cluster))
        };
        if start as u64 - 2 + n > self.count as u64 {
            return Ok((
                None,
                RecoveryHealth::metadata_only("连续簇范围越过 FAT 数据区"),
                true,
            ));
        }
        let mut conflicted = 0u64;
        let first_conflicted = first_link != 0;
        for i in 0..n as u32 {
            if i % 2048 == 0 {
                check(s.stop)?;
            }
            if self.link(s, start + i)? != 0 {
                conflicted += 1;
            }
        }
        let health = RecoveryHealth::from_conflicts(n, conflicted, first_conflicted, true, "簇");
        let keep = conflicted == 0 || (s.opt.allow_overwritten && !directory);
        let map = if keep {
            let mut m = Map::new(s.opt.max_fragments);
            m.disk(s.part, self.cluster_off(start)?, n * self.cluster)?;
            Some(m.finish(len.unwrap_or(n * self.cluster))?)
        } else {
            None
        };
        Ok((map, health, true))
    }

    pub fn scan<R: Read + Seek>(&mut self, s: &mut Source<'_, R>) -> io::Result<()> {
        let map = match self.fixed {
            Some((off, n)) => {
                let mut m = Map::new(1);
                m.disk(s.part, off, n)?;
                m.finish(n)?
            }
            None => self.chain(s, self.root, None, false, false)?.0,
        };
        if self.bits != 64 {
            s.catalog.root_data = Some(map.clone());
            let sig = self.link(s, 1)?;
            if (self.bits == 16 && sig & 0xc000 != 0xc000)
                || (self.bits == 32 && sig & 0x0c00_0000 != 0x0c00_0000)
            {
                s.warn("FAT 卷未正常卸载或介质出错");
            }
        }
        let mut pending = VecDeque::from([Directory {
            path: String::new(),
            depth: 0,
            deleted: false,
            map,
        }]);
        let mut dirs = HashSet::new();
        if self.fixed.is_none() {
            dirs.insert((self.root, false));
        }
        while let Some(dir) = pending.pop_front() {
            check(s.stop)?;
            let mut pos = 0;
            let mut lfn = Vec::<[u8; 32]>::new();
            let mut exslots = Vec::<[u8; 32]>::new();
            let mut exoff = None;
            'blocks: while pos < dir.map.size {
                let len = (dir.map.size - pos).min(1 << 20) as usize;
                let bytes = match s.map_bytes(&dir.map, pos, len) {
                    Ok(v) => v,
                    Err(e) => {
                        s.skip("读取目录失败", e)?;
                        break;
                    }
                };
                for slot in bytes.as_chunks::<32>().0 {
                    check(s.stop)?;
                    let mut meta = dir.map.absolute_at(pos);
                    pos += 32;
                    if slot[0] == 0 {
                        break 'blocks;
                    }
                    if dir.depth == 0 {
                        if let Some(label) = self.meta(s, slot)? {
                            s.catalog.info.label = label;
                        }
                    }
                    let record = if self.bits == 64 {
                        if slot[0] & 0x7f == 5 {
                            exslots.clear();
                            exoff = meta;
                            if (2..=32).contains(&slot[1]) {
                                exslots.push(*slot);
                            }
                            continue;
                        }
                        if exslots.is_empty() {
                            continue;
                        }
                        exslots.push(*slot);
                        if exslots.len() <= exslots[0][1] as usize {
                            continue;
                        }
                        let v = ex_record(&exslots, dir.deleted);
                        meta = exoff;
                        exslots.clear();
                        v
                    } else {
                        if slot[11] == 0x0f {
                            if lfn.len() >= 20 {
                                lfn.clear();
                            }
                            lfn.push(*slot);
                            continue;
                        }
                        let v = fat_record(slot, &lfn, self.bits == 32, s.opt.fat_gbk, dir.deleted);
                        lfn.clear();
                        v
                    };
                    let Some(v) = record else { continue };
                    if v.deleted && !s.opt.include_deleted {
                        continue;
                    }
                    let Some(name) = component(&v.name) else {
                        continue;
                    };
                    let path = format!("{}/{}", dir.path, name);
                    let mut entry = Entry::new(
                        path.clone(),
                        v.directory,
                        v.deleted,
                        if v.directory { 0 } else { v.size },
                        meta,
                    );
                    entry.modified = v.modified;
                    entry.created = v.created;
                    entry.accessed = v.accessed;
                    entry.attributes = v.attributes;
                    entry.short_name = v.short_name;
                    entry.annotate(v.note);
                    if v.deleted {
                        entry.annotate("删除候选，内容可能已覆盖");
                    }
                    let length = if v.directory && self.bits != 64 {
                        None
                    } else {
                        Some(v.size)
                    };
                    let layout =
                        self.eval_chain(s, v.start, length, v.no_fat, v.deleted, v.directory);
                    match layout {
                        Ok((maybe_map, health, inferred)) => {
                            if v.deleted {
                                entry.set_recovery(health.clone());
                            }
                            if let Some(map) = maybe_map {
                                if inferred {
                                    entry.annotate(if v.directory {
                                        if map.size > self.cluster {
                                            "簇链释放，按连续空闲簇探测多簇目录"
                                        } else {
                                            "簇链释放，仅检查首簇"
                                        }
                                    } else {
                                        "簇链释放，按连续空闲簇推测"
                                    });
                                }
                                if v.deleted && !health.reason.is_empty() && health.conflicted_units > 0 {
                                    entry.annotate(&health.reason);
                                }
                                if v.directory {
                                    entry.set_data(map.clone());
                                    if dirs.insert((v.start, v.deleted)) && s.depth(dir.depth + 1) {
                                        pending.push_back(Directory {
                                            path,
                                            depth: dir.depth + 1,
                                            deleted: v.deleted,
                                            map,
                                        });
                                    } else {
                                        entry.annotate("重复目录或深度受限");
                                        if !v.deleted {
                                            s.truncate("目录簇重复或达到深度上限");
                                        }
                                    }
                                } else if v.valid < v.size {
                                    let m = Arc::unwrap_or_clone(map);
                                    entry.set_data(m.finish_with(v.size, v.valid, 0)?);
                                    entry.annotate("未初始化尾部按零读取");
                                } else {
                                    entry.set_data(map);
                                }
                            } else if !health.reason.is_empty() {
                                entry.annotate(&health.reason);
                            }
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            entry.annotate(&msg);
                            if v.deleted {
                                entry.set_recovery(RecoveryHealth::metadata_only(msg));
                            }
                            if !v.deleted || s.stopped || e.kind() == io::ErrorKind::Interrupted {
                                s.skip(&entry.path, e)?;
                            }
                        }
                    }
                    s.push(entry)?;
                }
            }
        }
        if self.bits == 64 && self.bitmap.is_none() {
            s.warn("未找到 exFAT 分配位图，删除候选仅显示元数据");
        }
        Ok(())
    }
}

fn short_text(raw: &[u8], gbk: bool) -> String {
    let raw = &raw[..raw
        .iter()
        .rposition(|b| !matches!(*b, 0 | 32))
        .map_or(0, |p| p + 1)];
    if raw.is_ascii() {
        return String::from_utf8_lossy(raw).into_owned();
    }
    if gbk {
        let (name, errors) = encoding_rs::GBK.decode_without_bom_handling(raw);
        if !errors {
            return name.into_owned();
        }
    }
    const CP437:&str="ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■ ";
    raw.iter()
        .map(|b| {
            if *b < 128 {
                *b as char
            } else {
                CP437.chars().nth((*b - 128) as usize).unwrap_or('�')
            }
        })
        .collect()
}
fn dos_time(d: u16, t: u16, subsecond: u8) -> String {
    if d == 0 {
        return String::new();
    }
    date(
        1980 + (d >> 9) as i64,
        ((d >> 5) & 15) as u32,
        (d & 31) as u32,
        (t >> 11) as u32,
        ((t >> 5) & 63) as u32,
        (t & 31) as u32 * 2 + u32::from((100..200).contains(&subsecond)),
    )
}

/// Invert the 8-bit FAT LFN checksum over `short[1..11]` to recover the
/// original first byte overwritten by `0xE5` upon deletion.
fn recover_erased_first_byte(tail10: &[u8], lfn_checksum: u8) -> u8 {
    let mut s = lfn_checksum;
    for &b in tail10.iter().rev() {
        s = s.wrapping_sub(b).rotate_left(1);
    }
    s
}

fn plausible_short_first(b: u8) -> bool {
    if b == 0x05 {
        return true;
    }
    if b <= 0x20 || b == 0x7f || b == 0xe5 {
        return false;
    }
    !b"\"*+,./:;<=>?[\\]|".contains(&b)
}

fn fat_record(
    slot: &[u8],
    lfn: &[[u8; 32]],
    fat32: bool,
    gbk: bool,
    ancestor_deleted: bool,
) -> Option<Record> {
    let attr = slot[11];
    if attr & 0xc8 != 0 || slot[0] == b'.' || (slot[0] < 32 && slot[0] != 5) {
        return None;
    }
    let erased = slot[0] == 0xe5;
    let mut name = String::new();
    let mut note = String::new();
    let mut recovered_first: Option<u8> = None;
    if !lfn.is_empty() {
        if erased {
            // Take the contiguous tail of erased LFN slots sharing the checksum
            // of the slot immediately preceding this 8.3 entry, preventing stale
            // LFN slots from earlier deleted files from tainting recovery.
            let target_sum = lfn.last().unwrap()[13];
            let mut matched: Vec<&[u8; 32]> = Vec::new();
            for v in lfn.iter().rev() {
                if v[0] == 0xe5 && v[12] == 0 && le16(v, 26) == 0 && v[13] == target_sum {
                    matched.push(v);
                } else {
                    break;
                }
            }
            if !matched.is_empty() {
                let first_byte = recover_erased_first_byte(&slot[1..11], target_sum);
                if plausible_short_first(first_byte) {
                    recovered_first = Some(first_byte);
                    let mut bytes = Vec::with_capacity(matched.len() * 26);
                    for v in &matched {
                        bytes.extend_from_slice(&v[1..11]);
                        bytes.extend_from_slice(&v[14..26]);
                        bytes.extend_from_slice(&v[28..32]);
                    }
                    let decoded = utf16(&bytes);
                    if !decoded.is_empty() && !decoded.contains('\u{fffd}') {
                        name = decoded;
                        note = "按删除长文件名槽及校验和还原".into();
                    }
                }
            }
        } else {
            let checksum = slot[..11]
                .iter()
                .fold(0u8, |a, b| a.rotate_right(1).wrapping_add(*b));
            let valid = lfn.iter().rev().enumerate().all(|(i, v)| {
                let ord = (i + 1) as u8 | if i + 1 == lfn.len() { 64 } else { 0 };
                v[12] == 0 && le16(v, 26) == 0 && v[0] == ord && v[13] == checksum
            });
            if valid {
                let mut bytes = Vec::with_capacity(lfn.len() * 26);
                for v in lfn.iter().rev() {
                    bytes.extend_from_slice(&v[1..11]);
                    bytes.extend_from_slice(&v[14..26]);
                    bytes.extend_from_slice(&v[28..32]);
                }
                name = utf16(&bytes);
            }
        }
    }
    let short_name = {
        let mut short = slot[..11].to_vec();
        if erased {
            if let Some(b) = recovered_first {
                short[0] = if b == 5 { 0xe5 } else { b };
                if name.is_empty() {
                    note = "由 LFN 校验和反推还原短名首字节".into();
                }
            } else {
                short[0] = b'_';
                if name.is_empty() {
                    note = "短名首字节缺失，以 _ 代替".into();
                }
            }
        } else if short[0] == 5 {
            short[0] = 0xe5;
        }
        let mut name = short_text(&short[..8], gbk);
        let mut ext = short_text(&short[8..], gbk);
        if slot[12] & 8 != 0 {
            name.make_ascii_lowercase();
        }
        if slot[12] & 16 != 0 {
            ext.make_ascii_lowercase();
        }
        if !ext.is_empty() {
            name.push('.');
            name.push_str(&ext);
        }
        component(&name).unwrap_or_default()
    };
    if name.is_empty() {
        name = short_name.clone();
    }
    let mut start = le16(slot, 26) as u32;
    if fat32 {
        start |= ((le16(slot, 20) & 0x0fff) as u32) << 16;
    }
    let size = le32(slot, 28) as u64;
    Some(Record {
        name,
        start,
        size,
        valid: size,
        no_fat: false,
        directory: attr & 16 != 0,
        deleted: erased || ancestor_deleted,
        modified: dos_time(le16(slot, 24), le16(slot, 22), 0),
        created: dos_time(le16(slot, 16), le16(slot, 14), slot[13]),
        accessed: dos_time(le16(slot, 18), 0, 0).chars().take(10).collect(),
        attributes: dos_attributes(attr as u32),
        short_name,
        note,
    })
}

fn exfat_ascii_name_hash(name: &str) -> Option<u16> {
    if !name.is_ascii() {
        return None;
    }
    let mut h = 0u16;
    for b in name.bytes() {
        let u = b.to_ascii_uppercase() as u16;
        for byte in u.to_le_bytes() {
            h = h.rotate_right(1).wrapping_add(byte as u16);
        }
    }
    Some(h)
}

fn ex_record(slots: &[[u8; 32]], ancestor_deleted: bool) -> Option<Record> {
    let main = &slots[0];
    let stream = &slots[1];
    let deleted = main[0] & 128 == 0;
    let n = stream[3] as usize;
    let name_slots = n.div_ceil(15);
    if stream[0] & 127 != 0x40 || n == 0 || slots.len() < 2 + name_slots {
        return None;
    }
    let mut text = Vec::with_capacity(2 * n + 30);
    for v in &slots[2..2 + name_slots] {
        if v[0] & 127 != 0x41 {
            return None;
        }
        text.extend_from_slice(&v[2..]);
    }
    let name = utf16(&text[..2 * n]);
    let mut checksum = 0u16;
    for (i, v) in slots.iter().flatten().copied().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        let v = if deleted && i % 32 == 0 { v | 128 } else { v };
        checksum = checksum.rotate_right(1).wrapping_add(v as u16);
    }
    let mut notes = Vec::new();
    if checksum != le16(main, 2) {
        notes.push("exFAT 目录集校验不匹配");
    }
    if let Some(expected_hash) = exfat_ascii_name_hash(&name) {
        let stored_hash = le16(stream, 4);
        if stored_hash != 0 && stored_hash != expected_hash {
            notes.push("exFAT 名称哈希不匹配");
        }
    }
    let size = le64(stream, 24);
    let valid = le64(stream, 8);
    if valid > size {
        return None;
    }
    Some(Record {
        name,
        start: le32(stream, 20),
        size,
        valid,
        no_fat: stream[1] & 2 != 0,
        directory: main[4] & 16 != 0,
        deleted: deleted || ancestor_deleted,
        modified: dos_time(le16(main, 14), le16(main, 12), main[21]),
        created: dos_time(le16(main, 10), le16(main, 8), main[20]),
        accessed: dos_time(le16(main, 18), le16(main, 16), 0),
        attributes: dos_attributes(le16(main, 4) as u32),
        short_name: String::new(),
        note: notes.join(" · "),
    })
}

impl Fat {
    pub fn allocation<R: Read + Seek>(
        &mut self,
        s: &mut Source<'_, R>,
        a: &mut Collector<'_>,
    ) -> io::Result<()> {
        let boot = s.read(0, 512)?;
        let count = self.count as u64;
        a.protect(s.part.start, self.data)?;
        if self.bits == 64 {
            require(le16(&boot, 106) & 0x06 == 0, "exFAT 卷未正常卸载或介质出错")?;
            let bps = 1usize << boot[108];
            let header = s.read(0, 24 * bps)?;
            for b in header.chunks_exact(12 * bps) {
                let sum = b[..11 * bps]
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !matches!(*i, 106 | 107 | 112))
                    .fold(0u32, |c, (_, b)| c.rotate_right(1).wrapping_add(*b as u32));
                require(
                    b[11 * bps..]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|v| le32(v, 0) == sum),
                    "exFAT 主备引导区校验不匹配",
                )?;
            }
            let root = self.chain(s, self.root, None, false, false)?.0;
            a.protect_map(&root)?;
            let mut pos = 0;
            let mut bitmaps = Vec::new();
            'blocks: while pos < root.size {
                let n = (root.size - pos).min(65536) as usize;
                let raw = s.map_bytes(&root, pos, n)?;
                for slot in raw.as_chunks::<32>().0 {
                    if slot[0] == 0 {
                        break 'blocks;
                    }
                    if slot[0] == 0x81 {
                        bitmaps.push((le32(slot, 20), le64(slot, 24)));
                    }
                    require(bitmaps.len() <= 2, "exFAT 位图重复")?;
                    self.meta(s, slot)?;
                }
                pos += n as u64;
            }
            require(
                bitmaps.len() == boot[110] as usize,
                "exFAT 位图数量与 FAT 表不符",
            )?;
            for (start, len) in bitmaps {
                let m = self.chain(s, start, Some(len), false, false)?.0;
                a.protect_map(&m)?;
            }
            let (start, len) = self.upcase.ok_or_else(|| invalid("exFAT 大写表缺失"))?;
            require(len != 0, "exFAT 大写表长度为零")?;
            let upcase = self.chain(s, start, Some(len), false, false)?.0;
            a.protect_map(&upcase)?;
            let bitmap = self
                .bitmap
                .as_ref()
                .ok_or_else(|| invalid("缺少活动 exFAT 位图"))?;
            return a.mapped_bits(s, &bitmap.map, count, self.data, self.cluster);
        }
        let signature = self.link(s, 1)?;
        let clean = match self.bits {
            16 => signature & 0xc000 == 0xc000,
            32 => signature & 0x0c00_0000 == 0x0c00_0000,
            _ => true,
        };
        require(clean, "FAT 卷未正常卸载或介质出错")?;
        let mirrored = self.bits != 32 || le16(&boot, 40) & 0x80 == 0;
        if boot[16] == 2 && mirrored {
            let mut off = 0;
            let n = ((count + 2) * self.bits as u64).div_ceil(8);
            while off < n {
                let size = (n - off).min(1 << 20) as usize;
                let one = s.read(self.fat + off, size)?;
                let two = s.read(self.fat + self.fat_bytes + off, size)?;
                require(one == two, "FAT 表副本不一致")?;
                off += size as u64;
            }
            self.mirror = false;
        }
        if self.fixed.is_none() {
            let root = self.chain(s, self.root, None, false, false)?.0;
            a.protect_map(&root)?;
        }
        let mut free_start = None;
        for i in 0..count {
            if i & 0xffff == 0 {
                check(s.stop)?;
                a.progress(i, count);
            }
            let v = self.link(s, (i + 2) as u32)?;
            if v == 0 {
                free_start.get_or_insert(i);
            } else if let Some(begin) = free_start.take() {
                a.free(self.data + begin * self.cluster, (i - begin) * self.cluster)?;
            }
        }
        if let Some(begin) = free_start {
            a.free(
                self.data + begin * self.cluster,
                (count - begin) * self.cluster,
            )?;
        }
        a.progress(count, count);
        Ok(())
    }
}
