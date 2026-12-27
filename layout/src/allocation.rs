//! Shared bitmap operations. All bit numbers are zero-based, least significant
//! bit first. NTFS includes cluster 0, exFAT maps bit 0 to cluster 2.
use crate::util::*;
use std::io::Result;
pub(crate) const LIMIT: u64 = 128 * 1024 * 1024;
pub(crate) struct Map {
    data: Vec<u8>,
    clusters: u64,
}
impl Map {
    pub fn load(bytes: Vec<u8>, clusters: u64) -> Result<Self> {
        ensure(
            clusters > 0
                && clusters.div_ceil(8) <= bytes.len() as u64
                && bytes.len() as u64 <= LIMIT,
            "分配位图长度无效或超过 128 MiB 检查上限",
        )?;
        Ok(Self {
            data: bytes,
            clusters,
        })
    }
    pub fn bit(&self, i: u64) -> bool {
        i < self.clusters && self.data[(i / 8) as usize] & (1 << (i % 8)) != 0
    }
    fn set(&mut self, i: u64, value: bool) {
        let byte = &mut self.data[(i / 8) as usize];
        if value {
            *byte |= 1 << (i % 8)
        } else {
            *byte &= !(1 << (i % 8))
        }
    }
    pub fn free(&mut self, pos: u64, count: u64) -> Result<()> {
        ensure(
            pos <= self.clusters && count <= self.clusters - pos,
            "元数据簇范围超出位图",
        )?;
        for i in pos..pos + count {
            ensure(self.bit(i), "元数据涉及未分配簇，位图不一致")?;
            self.set(i, false)
        }
        Ok(())
    }
    /// Claim a free run strictly below a future volume boundary. A monotonic
    /// cursor visits each candidate once. It never wraps into the tail.
    pub fn take_low(&mut self, cursor: &mut u64, cutoff: u64, want: u64) -> Result<(u64, u64)> {
        ensure(
            cutoff <= self.clusters && want > 0 && *cursor > 0,
            "搬移边界异常",
        )?;
        let mut p = *cursor;
        while p < cutoff && self.bit(p) {
            if p % 8 == 0 && self.data[(p / 8) as usize] == 255 {
                p += 8;
            } else {
                p += 1;
            }
        }
        ensure(p < cutoff, "缩小后的可用簇不足以容纳尾部文件")?;
        let start = p;
        while p < cutoff && p - start < want && !self.bit(p) {
            if p % 8 == 0
                && p + 8 <= cutoff
                && p + 8 - start <= want
                && self.data[(p / 8) as usize] == 0
            {
                self.data[(p / 8) as usize] = 255;
                p += 8;
            } else {
                self.set(p, true);
                p += 1;
            }
        }
        *cursor = p;
        Ok((start, p - start))
    }
    pub fn occupied_from(&self, cutoff: u64) -> bool {
        if cutoff >= self.clusters {
            return false;
        }
        let full = self.clusters / 8;
        let next = cutoff.div_ceil(8);
        (cutoff..self.clusters.min(next * 8)).any(|i| self.bit(i))
            || (next < full
                && self.data[next as usize..full as usize]
                    .iter()
                    .any(|b| *b != 0))
            || ((full * 8).max(cutoff)..self.clusters).any(|i| self.bit(i))
    }
    fn mask_tail(&mut self, value: bool) {
        let upto = self.clusters.div_ceil(8) * 8;
        for i in self.clusters..upto {
            self.set(i, value)
        }
        self.data[(upto / 8) as usize..].fill(if value { 255 } else { 0 });
    }
    pub fn resize(&mut self, clusters: u64) -> Result<()> {
        ensure(
            clusters != 0 && clusters.div_ceil(8) <= LIMIT,
            "目标分配位图超过 128 MiB 或簇数为零",
        )?;
        self.mask_tail(false);
        if clusters < self.clusters {
            let highest = self.data.iter().rposition(|&x| x != 0).map_or(0, |i| {
                i as u64 * 8 + 8 - u64::from(self.data[i].leading_zeros())
            });
            ensure(
                highest <= clusters,
                format!("缩小区域内仍有已分配簇，至少需保留 {highest} 个簇"),
            )?;
        }
        self.data.resize(clusters.div_ceil(8) as usize, 0);
        self.clusters = clusters;
        Ok(())
    }
    pub fn allocate(&mut self, pref: u64, n: u64) -> Result<u64> {
        ensure(n > 0 && n <= self.clusters, "簇数无效")?;
        let mut dest = None;
        if pref <= self.clusters - n && (pref..pref + n).all(|i| !self.bit(i)) {
            dest = Some(pref)
        } else {
            let mut run = 0;
            'bytes: for (i, &byte) in self.data.iter().enumerate() {
                let pos = i as u64 * 8;
                if byte == 255 {
                    run = 0;
                    continue;
                }
                if byte == 0 && pos + 8 <= self.clusters {
                    if run + 8 >= n {
                        dest = Some(pos - run);
                        break;
                    }
                    run += 8;
                    continue;
                }
                for j in pos..(pos + 8).min(self.clusters) {
                    if self.bit(j) {
                        run = 0
                    } else {
                        run += 1;
                        if run >= n {
                            dest = Some(j + 1 - run);
                            break 'bytes;
                        }
                    }
                }
            }
        }
        let pos = dest.ok_or_else(|| bad("连续空闲簇不足，无法安置位图"))?;
        for i in pos..pos + n {
            self.set(i, true)
        }
        Ok(pos)
    }
    pub fn count(&self) -> u64 {
        self.data.iter().map(|x| u64::from(x.count_ones())).sum()
    }
    pub fn finish(mut self, bytes: u64, tail: bool) -> Result<Vec<u8>> {
        ensure(
            bytes >= self.clusters.div_ceil(8) && bytes <= LIMIT,
            "位图目标长度无效",
        )?;
        self.data.resize(bytes as usize, 0);
        self.mask_tail(tail);
        Ok(self.data)
    }
}
