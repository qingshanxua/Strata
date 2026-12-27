//! Read-only virtual arrays over files the caller explicitly selected.
//! Linux md order for rotating parity. No controller metadata is overwritten.
use crate::{util::*, Disk, Format};
use std::{fmt, io};
mod check;
mod guess;
pub use check::{verify_raid, RaidCheck};
pub use guess::{auto_detect_raid, guess_raid, RaidAutoGuess, RaidGuess};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RaidLevel {
    Linear,
    Raid0,
    Raid1,
    Raid5LeftSymmetric,
    Raid5LeftAsymmetric,
    Raid5RightSymmetric,
    Raid5RightAsymmetric,
    Raid10,
    Raid6LeftSymmetric,
}
impl fmt::Display for RaidLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Linear => "JBOD 顺序拼接",
            Self::Raid0 => "RAID 0",
            Self::Raid1 => "RAID 1",
            Self::Raid10 => "RAID 10（近端双副本）",
            Self::Raid5LeftSymmetric => "RAID 5 左对称",
            Self::Raid5LeftAsymmetric => "RAID 5 左非对称",
            Self::Raid5RightSymmetric => "RAID 5 右对称",
            Self::Raid5RightAsymmetric => "RAID 5 右非对称",
            Self::Raid6LeftSymmetric => "RAID 6 左对称",
        })
    }
}

impl RaidLevel {
    pub const ALL: [Self; 9] = [
        Self::Linear,
        Self::Raid0,
        Self::Raid1,
        Self::Raid10,
        Self::Raid5LeftSymmetric,
        Self::Raid5LeftAsymmetric,
        Self::Raid5RightSymmetric,
        Self::Raid5RightAsymmetric,
        Self::Raid6LeftSymmetric,
    ];
    fn slots(self, n: usize) -> usize {
        match self {
            Self::Raid0 => n,
            Self::Raid10 => n / 2,
            Self::Raid1 | Self::Linear => 1,
            Self::Raid6LeftSymmetric => n - 2,
            _ => n - 1,
        }
    }

    fn parity_slot(self, n: usize, row: u64, delay: u64) -> usize {
        let cycle = ((row / delay) % n as u64) as usize;
        if matches!(self, Self::Raid5RightSymmetric | Self::Raid5RightAsymmetric) {
            cycle
        } else {
            n - 1 - cycle
        }
    }
    fn data_slot(self, n: usize, row: u64, delay: u64, col: usize) -> usize {
        let p = self.parity_slot(n, row, delay);
        match self {
            Self::Raid0 => col,
            Self::Raid10 => col * 2,
            Self::Raid5LeftAsymmetric | Self::Raid5RightAsymmetric => col + usize::from(col >= p),
            Self::Raid6LeftSymmetric => (p + 2 + col) % n,
            _ => (p + 1 + col) % n,
        }
    }
}

/// Missing members are represented by None, retaining their position.
pub fn raid(
    members: Vec<Option<Disk>>,
    level: RaidLevel,
    stripe_bytes: u64,
    offset_bytes: u64,
) -> io::Result<Disk> {
    raid_delayed(members, level, stripe_bytes, offset_bytes, 1)
}
/// Use multiple stripe rows per parity rotation (delay 1 for ordinary md layouts).
pub fn raid_delayed(
    members: Vec<Option<Disk>>,
    level: RaidLevel,
    stripe_bytes: u64,
    offset_bytes: u64,
    delay: u32,
) -> io::Result<Disk> {
    build(members, level, stripe_bytes, offset_bytes, delay, None)
}
/// Reconstruct one unavailable member as a new read-only logical stream. The
/// stream contains the data area after the common offset, not a controller header.
pub fn rebuild_member(
    members: Vec<Option<Disk>>,
    level: RaidLevel,
    stripe_bytes: u64,
    offset_bytes: u64,
    target: usize,
) -> io::Result<Disk> {
    rebuild_member_delayed(members, level, stripe_bytes, offset_bytes, 1, target)
}
pub fn rebuild_member_delayed(
    members: Vec<Option<Disk>>,
    level: RaidLevel,
    stripe_bytes: u64,
    offset_bytes: u64,
    delay: u32,
    target: usize,
) -> io::Result<Disk> {
    build(
        members,
        level,
        stripe_bytes,
        offset_bytes,
        delay,
        Some(target),
    )
}

fn build(
    members: Vec<Option<Disk>>,
    level: RaidLevel,
    stripe: u64,
    offset: u64,
    delay: u32,
    target: Option<usize>,
) -> io::Result<Disk> {
    use RaidLevel::*;
    let n = members.len();
    if !(2..=64).contains(&n) {
        return Err(arg("阵列需要 2 到 64 个成员位置"));
    }
    let missing = members.iter().filter(|d| d.is_none()).count();
    let possible = match level {
        Linear | Raid0 => missing == 0,
        Raid1 => missing < n,
        Raid10 => {
            n >= 4
                && n % 2 == 0
                && members
                    .chunks_exact(2)
                    .all(|p| p.iter().any(Option::is_some))
        }
        Raid6LeftSymmetric => n >= 4 && missing <= 2,
        _ => n >= 3 && missing <= 1,
    };
    if !possible {
        return Err(arg("阵列成员不足、缺盘过多或有一组镜像全部缺失"));
    }
    if target.is_some_and(|t| t >= n || members[t].is_some()) {
        return Err(arg("重建目标必须是缺失成员的位置，首个成员编号为 0"));
    }
    let sector = members
        .iter()
        .flatten()
        .map(|d| d.sector)
        .min()
        .unwrap_or(512);
    let stripe = if matches!(level, Linear | Raid1) {
        MIB
    } else {
        stripe
    };
    if !(512..=64 * MIB).contains(&stripe) || stripe % 512 != 0 || delay == 0 {
        return Err(arg(
            "条带单元应为 512 字节到 64 MiB 的扇区整数倍，延迟至少为 1",
        ));
    }
    let mut lengths = Vec::with_capacity(n);
    let mut shortest = u64::MAX;
    let mut longest = 0;
    for m in &members {
        if let Some(d) = m {
            if d.size <= offset {
                return Err(arg("成员起始偏移已超过镜像长度"));
            }
            let len = d.size - offset;
            shortest = shortest.min(len);
            longest = longest.max(len);
            lengths.push(len)
        } else {
            lengths.push(0)
        }
    }
    let per = if matches!(level, Linear | Raid1) {
        shortest
    } else {
        shortest / stripe * stripe
    };
    ensure(per != 0, "一个成员连首个条带单元都未填满")?;
    let logical = if level == Linear {
        lengths.iter().try_fold(0, |s, &len| plus(s, len))?
    } else if target.is_some() {
        per
    } else {
        times(per, level.slots(n) as u64)?
    };
    let mut note = format!("{level} · {n} 个位置 · 缺失 {missing}");
    if !matches!(level, Linear | Raid1) {
        note.push_str(&format!(" · 条带单元 {stripe} B"))
    }
    if delay > 1 {
        note.push_str(&format!(" · 每 {delay} 行轮换"))
    }
    if level != Linear && longest != per {
        note.push_str(" · 按最短成员可用长度截取")
    }
    if let Some(t) = target {
        note.push_str(&format!(" · 重建成员 {}", t + 1))
    }
    let mut array = Array {
        members,
        lengths,
        level,
        stripe,
        offset,
        delay: u64::from(delay),
        target,
    };
    Disk::new(
        Format::Raid,
        logical,
        sector,
        note,
        move |mut pos, mut dst| {
            while !dst.is_empty() {
                let step = array.read(pos, dst)?;
                ensure(step > 0, "阵列映射未前进")?;
                dst = &mut dst[step..];
                pos += step as u64;
            }
            Ok(())
        },
    )
}

struct Array {
    members: Vec<Option<Disk>>,
    lengths: Vec<u64>,
    level: RaidLevel,
    stripe: u64,
    offset: u64,
    delay: u64,
    target: Option<usize>,
}
impl Array {
    fn read(&mut self, pos: u64, out: &mut [u8]) -> io::Result<usize> {
        use RaidLevel::*;
        if self.level == Linear {
            let mut rem = pos;
            for (m, &len) in self.members.iter_mut().zip(&self.lengths) {
                if rem < len {
                    let take = (out.len() as u64).min(len - rem) as usize;
                    m.as_mut()
                        .ok_or_else(|| bad("拼接成员缺失"))?
                        .exact(self.offset + rem, &mut out[..take])?;
                    return Ok(take);
                }
                rem -= len;
            }
            return Err(bad("拼接位置越界"));
        }
        let n = self.members.len();
        let slots = if self.target.is_some() {
            1
        } else {
            self.level.slots(n) as u64
        };
        let row = (pos / self.stripe) / slots;
        let data = ((pos / self.stripe) % slots) as usize;
        let rel = pos % self.stripe;
        let at = self.offset + row * self.stripe + rel;
        let take = (out.len() as u64).min(self.stripe - rel).min(MIB) as usize;
        let out = &mut out[..take];
        match self.level {
            Raid1 => mirror(&mut self.members, at, out)?,
            Raid10 => {
                let first = self.target.map_or(2 * data, |t| t / 2 * 2);
                mirror(&mut self.members[first..first + 2], at, out)?
            }
            Raid0 => self.members[data]
                .as_mut()
                .ok_or_else(|| bad("RAID 0 成员缺失"))?
                .exact(at, out)?,
            _ => {
                let p = self.level.parity_slot(n, row, self.delay);
                let double = self.level == Raid6LeftSymmetric;
                let index = self
                    .target
                    .unwrap_or_else(|| self.level.data_slot(n, row, self.delay, data));
                if let Some(member) = &mut self.members[index] {
                    member.exact(at, out)?
                } else {
                    self.recover(index, p, double, at, out)?
                }
            }
        }
        Ok(take)
    }

    fn recover(
        &mut self,
        target: usize,
        p: usize,
        double: bool,
        at: u64,
        out: &mut [u8],
    ) -> io::Result<()> {
        let n = self.members.len();
        let q = (p + 1) % n;
        let other = self
            .members
            .iter()
            .enumerate()
            .find(|(i, m)| *i != target && m.is_none())
            .map(|(i, _)| i);
        let mut temp = vec![0; out.len()];
        out.fill(0);
        // RAID 5 and single-failure RAID 6 use the P parity xor. RAID 6
        // reconstruction with two missing columns also uses the Q syndrome.
        let coeff = |i: usize| -> (u8, u8) {
            if i == p {
                return (1, 0);
            }
            if !double {
                return (1, 0);
            }
            if i == q {
                return (0, 1);
            }
            let power = (i + n - (q + 1)) % n;
            (1, (0..power).fold(1, |v, _| mul(v, 2)))
        };
        let (a, b) = coeff(target);
        let (u, v) = other
            .map(coeff)
            .unwrap_or(if a == 0 { (1, 0) } else { (0, 1) });
        let denominator = mul(a, v) ^ mul(b, u);
        let inverse = inv(denominator).ok_or_else(|| bad("缺盘组合超出阵列冗余能力"))?;
        for (index, member) in self.members.iter_mut().enumerate() {
            let Some(disk) = member else { continue };
            let (c, d) = coeff(index);
            let weight = mul(mul(c, v) ^ mul(d, u), inverse);
            if weight == 0 {
                continue;
            }
            disk.exact(at, &mut temp)?;
            if weight == 1 {
                for (dst, &b) in out.iter_mut().zip(&temp) {
                    *dst ^= b
                }
            } else {
                let mut table = [0u8; 256];
                for (i, val) in table.iter_mut().enumerate() {
                    *val = mul(i as u8, weight)
                }
                for (dst, &b) in out.iter_mut().zip(&temp) {
                    *dst ^= table[b as usize]
                }
            }
        }
        Ok(())
    }
}

fn mirror(members: &mut [Option<Disk>], at: u64, out: &mut [u8]) -> io::Result<()> {
    let mut err = bad("镜像对所有成员均缺失");
    for disk in members.iter_mut().flatten() {
        match disk.exact(at, out) {
            Ok(()) => return Ok(()),
            Err(e) => err = e,
        }
    }
    Err(err)
}
// Standard RAID 6 byte arithmetic, polynomial x^8 + x^4 + x^3 + x^2 + 1.
fn mul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a
        }
        a = (a << 1) ^ if a & 0x80 != 0 { 0x1d } else { 0 };
        b >>= 1;
    }
    r
}
fn inv(n: u8) -> Option<u8> {
    if n == 1 {
        return Some(1);
    }
    (1..=255).find(|&i| mul(n, i) == 1)
}

fn full_members(
    members: &[Option<Disk>],
    level: RaidLevel,
    offset: u64,
    delay: u32,
) -> io::Result<(u64, u64)> {
    use RaidLevel::*;
    let n = members.len();
    let valid = match level {
        Linear | Raid0 | Raid1 => n >= 2,
        Raid10 => n >= 4 && n % 2 == 0,
        Raid6LeftSymmetric => n >= 4,
        _ => n >= 3,
    };
    if !valid || n > 64 || delay == 0 {
        return Err(arg("阵列盘数或校验轮换延迟无效"));
    }
    let mut shortest = u64::MAX;
    let mut longest = 0;
    for disk in members {
        let image = disk
            .as_ref()
            .ok_or_else(|| arg("此项核验需选择全部原始成员，保留各成员位置"))?;
        if image.size <= offset {
            return Err(arg("成员起始偏移超过镜像长度"));
        }
        let len = image.size - offset;
        shortest = shortest.min(len);
        longest = longest.max(len);
    }
    Ok((shortest, longest))
}

fn progress_event(
    progress: &mut impl FnMut(u64, u64) -> bool,
    done: u64,
    total: u64,
) -> io::Result<()> {
    if progress(done, total) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::Interrupted, "已取消阵列分析"))
    }
}
