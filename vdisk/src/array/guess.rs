//! Bounded read-only comparison of possible layouts. Only validation signals
//! contained in the selected images are used. A score is not a probability.
//! Supports single-level estimation (`guess_raid`) and cross-level automatic
//! detection (`auto_detect_raid`, including degraded single-missing RAID 5).
use super::*;
use std::collections::{BTreeMap, HashMap};
mod filesystems;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RaidGuess {
    /// Logical slot to zero-based original input index.
    pub order: Vec<usize>,
    pub stripe_bytes: u64,
    /// Heuristic ranking points, not a percentage.
    pub score: u32,
    /// Number of tested layouts at this score, including this result.
    pub tied: usize,
    pub tested: usize,
    pub evidence: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RaidAutoGuess {
    pub level: RaidLevel,
    /// Logical slot to zero-based input index; `None` marks the missing member slot.
    pub order: Vec<Option<usize>>,
    pub stripe_bytes: u64,
    pub missing_slot: Option<usize>,
    pub parity_matches: u32,
    pub parity_samples: u32,
    /// Heuristic ranking points, not a percentage.
    pub score: u32,
    pub tied: usize,
    pub tested: usize,
    pub evidence: String,
}

type Sector = [u8; 512];
struct Cache<'a> {
    images: &'a mut [Option<Disk>],
    offset: u64,
    pages: HashMap<(usize, u64), Box<Sector>>,
}
impl Cache<'_> {
    fn page(&mut self, i: usize, pos: u64) -> io::Result<Sector> {
        if let Some(p) = self.pages.get(&(i, pos)) {
            return Ok(**p);
        }
        ensure(
            self.pages.len() < 32768,
            "阵列样本超过 16 MiB 上限，请先核对阵列类型与偏移",
        )?;
        let d = self
            .images
            .get_mut(i)
            .and_then(Option::as_mut)
            .ok_or_else(|| bad("阵列采样槽位错误"))?;
        let mut bytes = [0; 512];
        d.exact(plus(self.offset, pos)?, &mut bytes)?;
        self.pages.insert((i, pos), Box::new(bytes));
        Ok(bytes)
    }
}

struct View<'a, 'b> {
    cache: &'a mut Cache<'b>,
    order: &'a [Option<usize>],
    level: RaidLevel,
    delay: u64,
    stripe: u64,
    len: u64,
    bps: u64,
}
impl View<'_, '_> {
    /// Signatures are sampled at 512-byte boundaries only. Candidate metadata
    /// pointing outside the hypothesized array contributes no signature.
    fn sector(&mut self, at: u64) -> io::Result<Sector> {
        if at % 512 != 0 || at >= self.len || self.len - at < 512 {
            return Ok([0; 512]);
        }
        if self.level == RaidLevel::Raid1 {
            let first = self
                .order
                .iter()
                .flatten()
                .next()
                .copied()
                .ok_or_else(|| bad("RAID 1 缺少可用成员"))?;
            return self.cache.page(first, at);
        }
        let columns = self.level.slots(self.order.len()) as u64;
        let row = at / self.stripe / columns;
        let col = (at / self.stripe % columns) as usize;
        let slot = self.level.data_slot(self.order.len(), row, self.delay, col);
        let member_pos = row * self.stripe + at % self.stripe;
        if let Some(idx) = self.order[slot] {
            self.cache.page(idx, member_pos)
        } else if matches!(
            self.level,
            RaidLevel::Raid5LeftSymmetric
                | RaidLevel::Raid5LeftAsymmetric
                | RaidLevel::Raid5RightSymmetric
                | RaidLevel::Raid5RightAsymmetric
        ) {
            // Reconstruct the single missing RAID 5 member on the fly via XOR.
            let mut out = [0u8; 512];
            for (s, &member) in self.order.iter().enumerate() {
                if s == slot {
                    continue;
                }
                let Some(idx) = member else {
                    return Err(bad("缺失成员超过 RAID 5 容错上限"));
                };
                let page = self.cache.page(idx, member_pos)?;
                for (dst, &v) in out.iter_mut().zip(&page) {
                    *dst ^= v;
                }
            }
            Ok(out)
        } else {
            Err(bad("该阵列级别不支持缺盘采样"))
        }
    }
    fn region(&mut self, at: u64, n: usize) -> io::Result<Vec<u8>> {
        if n > 65536 || at % 512 != 0 || at >= self.len || self.len - at < n as u64 {
            return Ok(Vec::new());
        }
        let mut result = Vec::with_capacity(n);
        for off in (0..n).step_by(512) {
            let b = self.sector(at + off as u64)?;
            result.extend_from_slice(&b[..512.min(n - off)]);
        }
        Ok(result)
    }
}
#[derive(Default)]
struct Evidence {
    score: u32,
    notes: Vec<String>,
}
impl Evidence {
    fn add(&mut self, points: u32, note: impl Into<String>) {
        self.score += points;
        if self.notes.len() < 12 {
            self.notes.push(note.into())
        }
    }
}

fn orders(n: usize, paired: bool) -> Vec<Vec<usize>> {
    fn enumerate(v: &mut [usize], k: usize, paired: bool, out: &mut Vec<Vec<usize>>) {
        if k == v.len() {
            out.push(v.to_vec());
            return;
        }
        for j in k..v.len() {
            v.swap(k, j);
            // Within one identical mirror pair both orders encode identical data.
            if !paired || k % 2 == 0 || v[k - 1] < v[k] {
                enumerate(v, k + 1, paired, out)
            }
            v.swap(k, j);
        }
    }
    let mut result = Vec::new();
    enumerate(&mut (0..n).collect::<Vec<_>>(), 0, paired, &mut result);
    result
}

fn orders_opt(items: &[Option<usize>], paired: bool) -> Vec<Vec<Option<usize>>> {
    let idx_orders = orders(items.len(), paired);
    idx_orders
        .into_iter()
        .map(|perm| perm.into_iter().map(|i| items[i]).collect())
        .collect()
}

struct QProbe {
    pos: u64,
    possible_q: u64,
    bytes: Vec<[u8; 8]>,
}
struct Redundancy {
    same: Vec<Vec<u32>>,
    different: Vec<Vec<u32>>,
    q: Vec<QProbe>,
    weights: Vec<[u8; 256]>,
    xor_matched: u32,
    xor_total: u32,
    mirror_all_same: u32,
    mirror_all_diff: u32,
}
impl Redundancy {
    fn sample_positions(shortest: u64) -> Vec<u64> {
        let mut at = vec![0];
        for i in 9..=21 {
            at.push(1 << i)
        }
        for i in 1..=7 {
            at.push((shortest / 4096) * 512 * i)
        }
        for i in [3, 5, 7, 9, 13] {
            at.push(i * 64 * KIB)
        }
        at.sort_unstable();
        at.dedup();
        at.into_iter().filter(|&pos| pos + 512 <= shortest).collect()
    }

    fn sample_all(cache: &mut Cache<'_>, shortest: u64) -> io::Result<Self> {
        let n = cache.images.len();
        let present: Vec<usize> = (0..n).filter(|&i| cache.images[i].is_some()).collect();
        let mut sample = Self {
            same: vec![vec![0; n]; n],
            different: vec![vec![0; n]; n],
            q: Vec::new(),
            weights: if n >= 4 && present.len() == n {
                check::q_weights(n)
            } else {
                Vec::new()
            },
            xor_matched: 0,
            xor_total: 0,
            mirror_all_same: 0,
            mirror_all_diff: 0,
        };
        if present.len() < 2 {
            return Ok(sample);
        }
        for pos in Self::sample_positions(shortest) {
            let pages = present
                .iter()
                .map(|&i| cache.page(i, pos))
                .collect::<io::Result<Vec<_>>>()?;
            if pages.iter().all(|page| zeros(page)) {
                continue;
            }
            if present.len() == n {
                // Pairwise equality for RAID 10 and full equality for RAID 1.
                let mut all_equal = true;
                for i in 0..n {
                    for j in i + 1..n {
                        if pages[i] != pages[j] {
                            sample.different[i][j] += 1;
                            sample.different[j][i] += 1;
                            all_equal = false;
                        } else if !zeros(&pages[i]) {
                            sample.same[i][j] += 1;
                            sample.same[j][i] += 1;
                        }
                    }
                }
                if all_equal {
                    sample.mirror_all_same += 1;
                } else {
                    sample.mirror_all_diff += 1;
                }

                // Cross-disk XOR parity check for RAID 5 and Q syndrome probe for RAID 6.
                let mut total = [0u8; 512];
                for page in &pages {
                    for (x, &v) in total.iter_mut().zip(page) {
                        *x ^= v;
                    }
                }
                sample.xor_total += 1;
                if zeros(&total) {
                    sample.xor_matched += 1;
                }

                if n >= 4 {
                    let mut possible_q = 0u64;
                    for (i, page) in pages.iter().enumerate() {
                        if *page == total {
                            possible_q |= 1 << i;
                        }
                    }
                    let varying = (0..512)
                        .filter(|&i| pages.iter().any(|p| p[i] != pages[0][i]))
                        .collect::<Vec<_>>();
                    if !varying.is_empty() {
                        let bytes = pages
                            .iter()
                            .map(|p| std::array::from_fn(|i| p[varying[i * varying.len() / 8]]))
                            .collect();
                        sample.q.push(QProbe {
                            pos,
                            possible_q,
                            bytes,
                        });
                    }
                }
            }
        }
        Ok(sample)
    }

    fn assess(&self, v: &View<'_, '_>, e: &mut Evidence) -> (u32, u32) {
        let n = v.order.len();
        let has_missing = v.order.iter().any(Option::is_none);
        if has_missing {
            return (0, 0);
        }
        let concrete: Vec<usize> = v.order.iter().flatten().copied().collect();
        match v.level {
            RaidLevel::Raid1 => {
                if self.mirror_all_diff == 0 && self.mirror_all_same >= 2 {
                    e.add(
                        12,
                        format!("RAID 1 全部成员采样一致 ({} 处)", self.mirror_all_same),
                    );
                    return (self.mirror_all_same, self.mirror_all_same);
                }
                return (self.mirror_all_same, self.mirror_all_same + self.mirror_all_diff);
            }
            RaidLevel::Raid10 => {
                let mut fits = 0;
                for pair in concrete.chunks_exact(2) {
                    if self.different[pair[0]][pair[1]] == 0 && self.same[pair[0]][pair[1]] > 0 {
                        fits += 1;
                    }
                }
                if fits * 2 == n {
                    e.add(8, "镜像对采样相同，组内交换等价");
                    return (fits as u32, (n / 2) as u32);
                } else {
                    e.add(0, "有镜像对样本不一致或缺少有效样本");
                    return (fits as u32, (n / 2) as u32);
                }
            }
            RaidLevel::Raid5LeftSymmetric
            | RaidLevel::Raid5LeftAsymmetric
            | RaidLevel::Raid5RightSymmetric
            | RaidLevel::Raid5RightAsymmetric => {
                if self.xor_total >= 3 && self.xor_matched == self.xor_total {
                    e.add(
                        10,
                        format!("RAID 5 P 异或校验抽样全匹配 {}/{}", self.xor_matched, self.xor_total),
                    );
                } else if self.xor_total >= 4 && self.xor_matched * 4 >= self.xor_total * 3 {
                    e.add(
                        5,
                        format!("RAID 5 P 异或校验抽样匹配 {}/{}", self.xor_matched, self.xor_total),
                    );
                }
                return (self.xor_matched, self.xor_total);
            }
            RaidLevel::Raid6LeftSymmetric => {
                if self.q.is_empty() {
                    return (0, 0);
                }
                let mut matched = 0u32;
                for sample in &self.q {
                    let row = sample.pos / v.stripe;
                    let p = v.level.parity_slot(n, row, v.delay);
                    let q = (p + 1) % n;
                    if sample.pos >= v.len / (n as u64 - 2)
                        || sample.possible_q & (1 << concrete[q]) == 0
                    {
                        continue;
                    }
                    let mut value = sample.bytes[concrete[q]];
                    for (k, w) in self.weights.iter().enumerate() {
                        let bytes = sample.bytes[concrete[(q + 1 + k) % n]];
                        for i in 0..8 {
                            value[i] ^= w[bytes[i] as usize]
                        }
                    }
                    if value == [0; 8] {
                        matched += 1
                    }
                }
                if matched >= 3 {
                    e.add(
                        matched * 3,
                        format!("P/Q 抽样匹配 {matched}/{}", self.q.len()),
                    )
                }
                return (matched, self.q.len() as u32);
            }
            _ => (0, 0),
        }
    }
}

/// Given a known level, common offset and parity delay, enumerate full arrays
/// containing at most six members and power-of-two stripe units from 512 B
/// through 1 MiB. Progress is candidates evaluated / total candidates. Returns
/// at most 12 ranked examples. Missing evidence yields an empty list, and tied
/// scores are never resolved automatically. Never writes or reorders the inputs.
pub fn guess_raid(
    members: &mut [Option<Disk>],
    level: RaidLevel,
    offset_bytes: u64,
    delay: u32,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<Vec<RaidGuess>> {
    if matches!(level, RaidLevel::Raid1 | RaidLevel::Linear) {
        return Err(arg("镜像和顺序拼接没有可用此方法推测的条带单元"));
    }
    if members.len() > 6 {
        return Err(arg("排列采样限 6 个完整成员以内"));
    }
    let (shortest, _) = full_members(members, level, offset_bytes, delay)?;
    let n = members.len();
    let bps = u64::from(
        members
            .iter()
            .flatten()
            .map(|d| d.sector_size())
            .min()
            .unwrap_or(512),
    );
    let orders = orders(n, level == RaidLevel::Raid10);
    let stripes = (9..=20)
        .map(|i| 1u64 << i)
        .filter(|&n| n <= shortest && n >= bps)
        .collect::<Vec<_>>();
    ensure(!stripes.is_empty(), "成员长度不足一个逻辑扇区")?;
    let tested = orders.len() * stripes.len();
    let mut done = 0u64;
    progress_event(&mut progress, done, tested as u64)?;
    let mut cache = Cache {
        images: members,
        offset: offset_bytes,
        pages: HashMap::new(),
    };
    let redundancy = Redundancy::sample_all(&mut cache, shortest)?;
    let mut output = Vec::new();
    let mut scores = BTreeMap::new();
    for stripe in stripes {
        let len = times(shortest / stripe * stripe, level.slots(n) as u64)?;
        for order in &orders {
            let opt_order: Vec<Option<usize>> = order.iter().copied().map(Some).collect();
            let mut v = View {
                cache: &mut cache,
                order: &opt_order,
                level,
                stripe,
                delay: u64::from(delay),
                len,
                bps,
            };
            let mut e = Evidence::default();
            redundancy.assess(&v, &mut e);
            let before_fs = e.score;
            filesystems::score(&mut v, &mut e)?;
            let fs_points = e.score - before_fs;
            // Require either real filesystem/partition evidence or strong Q syndrome evidence.
            if e.score >= 8 && (fs_points > 0 || level == RaidLevel::Raid6LeftSymmetric) {
                *scores.entry(e.score).or_insert(0usize) += 1;
                output.push(RaidGuess {
                    order: order.clone(),
                    stripe_bytes: stripe,
                    score: e.score,
                    tied: 0,
                    tested,
                    evidence: e.notes.join(" · "),
                })
            }
            done += 1;
            if done % 16 == 0 || done == tested as u64 {
                progress_event(&mut progress, done, tested as u64)?
            }
        }
    }
    // Spread ties across distinct stripe sizes so the visible subset does
    // not imply a preference for the smallest stripe unit.
    output.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(a.stripe_bytes.cmp(&b.stripe_bytes))
            .then(a.order.cmp(&b.order))
    });
    let mut rank = BTreeMap::<(u32, u64), usize>::new();
    for item in &mut output {
        let count = rank.entry((item.score, item.stripe_bytes)).or_default();
        item.tied = *count;
        *count += 1;
    }
    output.sort_by_key(|a| (std::cmp::Reverse(a.score), a.tied));
    output.truncate(12);
    for item in &mut output {
        item.tied = scores[&item.score];
        if item.tied > 1 {
            item.evidence.push_str(" · 同分排列或条带大小不唯一")
        }
        item.evidence.push_str(" · 仅供预览，积分非概率");
    }
    Ok(output)
}

/// Automatically detect RAID level (RAID 0 / 1 / 5 with all 4 parity rotations /
/// 6 Left-Symmetric / 10), member order, missing slot (for single-missing degraded
/// RAID 5 with 3..=6 total slots), and stripe unit size in one pass.
pub fn auto_detect_raid(
    members: &mut [Option<Disk>],
    offset_bytes: u64,
    delay: u32,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<Vec<RaidAutoGuess>> {
    use RaidLevel::*;
    let n = members.len();
    if !(2..=6).contains(&n) || delay == 0 {
        return Err(arg("自动参数识别支持 2 到 6 个成员位置，轮换延迟至少为 1"));
    }
    let missing = members.iter().filter(|m| m.is_none()).count();
    if missing > 1 || (missing == 1 && n < 3) {
        return Err(arg("自动参数识别仅支持完整成员，或 3 到 6 盘单缺盘降级 RAID 5"));
    }
    let mut shortest = u64::MAX;
    let mut bps = 512u64;
    for disk in members.iter().flatten() {
        if disk.size <= offset_bytes {
            return Err(arg("成员起始偏移超过镜像长度"));
        }
        shortest = shortest.min(disk.size - offset_bytes);
        bps = bps.min(u64::from(disk.sector_size()));
    }
    let stripes: Vec<u64> = (9..=20)
        .map(|i| 1u64 << i)
        .filter(|&s| s <= shortest && s >= bps)
        .collect();
    ensure(!stripes.is_empty(), "成员长度不足一个逻辑扇区")?;

    let levels: Vec<RaidLevel> = if missing == 1 {
        vec![
            Raid5LeftSymmetric,
            Raid5LeftAsymmetric,
            Raid5RightSymmetric,
            Raid5RightAsymmetric,
        ]
    } else {
        let mut list = vec![Raid0, Raid1];
        if n >= 3 {
            list.extend([
                Raid5LeftSymmetric,
                Raid5LeftAsymmetric,
                Raid5RightSymmetric,
                Raid5RightAsymmetric,
            ]);
        }
        if n >= 4 && n % 2 == 0 {
            list.push(Raid10);
        }
        if n >= 4 {
            list.push(Raid6LeftSymmetric);
        }
        list
    };

    let mut cache = Cache {
        images: members,
        offset: offset_bytes,
        pages: HashMap::new(),
    };
    let redundancy = Redundancy::sample_all(&mut cache, shortest)?;

    // Build canonical member items (indices of present disks + None for missing).
    let base_items: Vec<Option<usize>> = (0..n)
        .map(|i| cache.images[i].as_ref().map(|_| i))
        .collect();
    let full_orders = orders_opt(&base_items, false);
    let paired_orders = if n >= 4 && n % 2 == 0 && missing == 0 {
        orders_opt(&base_items, true)
    } else {
        Vec::new()
    };

    let total_candidates: usize = levels
        .iter()
        .map(|&lvl| match lvl {
            Raid1 => 1,
            Raid10 => paired_orders.len() * stripes.len(),
            _ => full_orders.len() * stripes.len(),
        })
        .sum();
    let mut done = 0u64;
    progress_event(&mut progress, 0, total_candidates as u64)?;

    let mut output = Vec::new();
    let mut scores = BTreeMap::<u32, usize>::new();

    for level in levels {
        if level == Raid1 {
            let mut v = View {
                cache: &mut cache,
                order: &base_items,
                level,
                stripe: MIB,
                delay: u64::from(delay),
                len: shortest,
                bps,
            };
            let mut e = Evidence::default();
            let (pm, ps) = redundancy.assess(&v, &mut e);
            let before_fs = e.score;
            filesystems::score(&mut v, &mut e)?;
            // Only keep RAID 1 if all sampled pages actually match and FS evidence exists.
            if redundancy.mirror_all_diff == 0 && e.score > before_fs && e.score >= 12 {
                *scores.entry(e.score).or_insert(0) += 1;
                output.push(RaidAutoGuess {
                    level,
                    order: base_items.clone(),
                    stripe_bytes: 0,
                    missing_slot: None,
                    parity_matches: pm,
                    parity_samples: ps,
                    score: e.score,
                    tied: 0,
                    tested: total_candidates,
                    evidence: e.notes.join(" · "),
                });
            }
            done += 1;
            progress_event(&mut progress, done, total_candidates as u64)?;
            continue;
        }

        // Fast-prune Raid5 / Raid6 when full-disk redundancy sampling clearly rules them out.
        if missing == 0
            && matches!(
                level,
                Raid5LeftSymmetric
                    | Raid5LeftAsymmetric
                    | Raid5RightSymmetric
                    | Raid5RightAsymmetric
            )
            && redundancy.xor_total >= 4
            && redundancy.xor_matched == 0
        {
            done += (full_orders.len() * stripes.len()) as u64;
            progress_event(&mut progress, done, total_candidates as u64)?;
            continue;
        }

        let order_list = if level == Raid10 {
            &paired_orders
        } else {
            &full_orders
        };

        for &stripe in &stripes {
            let len = times(shortest / stripe * stripe, level.slots(n) as u64)?;
            for order in order_list {
                // Fast-prune RAID 10 permutations whose mirror pairs do not match.
                if level == Raid10 {
                    let ok = order.chunks_exact(2).all(|p| {
                        let (a, b) = (p[0].unwrap(), p[1].unwrap());
                        redundancy.different[a][b] == 0
                    });
                    if !ok {
                        done += 1;
                        if done % 32 == 0 || done == total_candidates as u64 {
                            progress_event(&mut progress, done, total_candidates as u64)?;
                        }
                        continue;
                    }
                }

                let mut v = View {
                    cache: &mut cache,
                    order,
                    level,
                    stripe,
                    delay: u64::from(delay),
                    len,
                    bps,
                };
                let mut e = Evidence::default();
                let (pm, ps) = redundancy.assess(&v, &mut e);
                let before_fs = e.score;
                filesystems::score(&mut v, &mut e)?;
                let fs_points = e.score - before_fs;
                if missing == 1 && fs_points > 0 {
                    e.add(2, "单缺盘 RAID 5 异或实时重建验证");
                }
                if e.score >= 10 && fs_points > 0 {
                    *scores.entry(e.score).or_insert(0) += 1;
                    let missing_slot = order.iter().position(Option::is_none);
                    output.push(RaidAutoGuess {
                        level,
                        order: order.clone(),
                        stripe_bytes: stripe,
                        missing_slot,
                        parity_matches: pm,
                        parity_samples: ps,
                        score: e.score,
                        tied: 0,
                        tested: total_candidates,
                        evidence: e.notes.join(" · "),
                    });
                }
                done += 1;
                if done % 32 == 0 || done == total_candidates as u64 {
                    progress_event(&mut progress, done, total_candidates as u64)?;
                }
            }
        }
    }

    output.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(b.parity_matches.cmp(&a.parity_matches))
            .then(a.stripe_bytes.cmp(&b.stripe_bytes))
            .then(a.order.cmp(&b.order))
    });
    output.truncate(12);
    for item in &mut output {
        item.tied = scores[&item.score];
        if item.tied > 1 {
            item.evidence.push_str(" · 同分候选不唯一，请结合目录预览核对");
        }
        item.evidence.push_str(" · 仅供预览，积分非概率");
    }
    Ok(output)
}
