//! Check complete arrays without choosing a winning copy, writing any
//! metadata, or silently substituting a reconstructed member for a bad one.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RaidCheck {
    /// Count of complete stripe rows. For RAID 1 a row is up to one MiB.
    pub rows: u64,
    pub mismatched_rows: u64,
    /// Byte in a member image including the caller's common data offset.
    /// This identifies a disagreement, not which member is at fault.
    pub first_mismatch: Option<u64>,
    /// Sum of bytes compared across all selected members.
    pub checked_bytes: u64,
    pub detail: String,
}

const CHUNK: u64 = 256 * KIB;
fn get(member: &mut Option<Disk>, at: u64, buf: &mut [u8]) -> io::Result<()> {
    member
        .as_mut()
        .ok_or_else(|| bad("阵列缺少原始成员"))?
        .exact(at, buf)
}
fn compare_mirrors(
    members: &mut [Option<Disk>],
    near: bool,
    at: u64,
    a: &mut [u8],
    b: &mut [u8],
) -> io::Result<Option<usize>> {
    let count = if near { 2 } else { members.len() };
    let mut first = a.len();
    for pair in members.chunks_mut(count) {
        get(&mut pair[0], at, a)?;
        for member in &mut pair[1..] {
            get(member, at, b)?;
            if a[..first] != b[..first] {
                first = a[..first]
                    .iter()
                    .zip(b.iter())
                    .position(|(x, y)| x != y)
                    .unwrap_or(first);
            }
        }
    }
    Ok((first < a.len()).then_some(first))
}

fn parity(
    members: &mut [Option<Disk>],
    p: usize,
    weights: &[[u8; 256]],
    at: u64,
    xor: &mut [u8],
    syndrome: &mut [u8],
    temp: &mut [u8],
) -> io::Result<Option<usize>> {
    let double = !weights.is_empty();
    let n = members.len();
    let q = (p + 1) % n;
    xor.fill(0);
    syndrome.fill(0);
    for (i, m) in members.iter_mut().enumerate() {
        get(m, at, temp)?;
        if !double || i != q {
            for (dst, &v) in xor.iter_mut().zip(temp.iter()) {
                *dst ^= v
            }
        }
        if double && i != p {
            if i == q {
                for (dst, &v) in syndrome.iter_mut().zip(temp.iter()) {
                    *dst ^= v
                }
            } else {
                let table = &weights[(i + n - q - 1) % n];
                for (dst, &v) in syndrome.iter_mut().zip(temp.iter()) {
                    *dst ^= table[v as usize]
                }
            }
        }
    }
    Ok(xor
        .iter()
        .zip(syndrome.iter())
        .position(|(&a, &b)| a != 0 || b != 0))
}

/// Q syndrome lookup for each physical data column after Q, with a fixed
/// circular ordering. The P and Q columns do not contribute data coefficients.
pub(super) fn q_weights(n: usize) -> Vec<[u8; 256]> {
    let mut result = Vec::with_capacity(n - 2);
    let mut coeff = 1;
    for _ in 0..n - 2 {
        result.push(std::array::from_fn(|i| mul(i as u8, coeff)));
        coeff = mul(coeff, 2);
    }
    result
}

/// Verify every usable row across all original members. The callback receives
/// (bytes read across all images, total bytes to read). RAID 5 parity cannot
/// identify a permutation, stripe size or parity rotation. The check cannot
/// identify a corrupt member without an independent trusted copy.
pub fn verify_raid(
    members: &mut [Option<Disk>],
    level: RaidLevel,
    stripe_bytes: u64,
    offset_bytes: u64,
    delay: u32,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> io::Result<RaidCheck> {
    use RaidLevel::*;
    if matches!(level, Linear | Raid0) {
        return Err(arg("JBOD 与 RAID 0 没有可对比的冗余数据"));
    }
    let (shortest, longest) = full_members(members, level, offset_bytes, delay)?;
    let stripe = if level == Raid1 { MIB } else { stripe_bytes };
    if !(512..=64 * MIB).contains(&stripe) || stripe % 512 != 0 {
        return Err(arg("无效的阵列条带单元大小"));
    }
    let span = if level == Raid1 {
        shortest
    } else {
        shortest / stripe * stripe
    };
    ensure(span > 0, "成员长度不足一个完整条带")?;
    let n = members.len();
    let total = times(span, n as u64)?;
    progress_event(&mut progress, 0, total)?;
    let mut last = 0;
    let mut report = RaidCheck {
        rows: span.div_ceil(stripe),
        mismatched_rows: 0,
        first_mismatch: None,
        checked_bytes: 0,
        detail: String::new(),
    };
    let mirror = matches!(level, Raid1 | Raid10);
    let weights = if level == Raid6LeftSymmetric {
        q_weights(n)
    } else {
        Vec::new()
    };
    let cap = stripe.min(CHUNK) as usize;
    let (mut a, mut b, mut tmp) = (vec![0; cap], vec![0; cap], vec![0; cap]);
    for row in 0..report.rows {
        let p = level.parity_slot(n, row, u64::from(delay));
        let mut mismatch = false;
        let mut pos = row * stripe;
        let end = span.min(pos + stripe);
        while pos < end {
            let at = offset_bytes + pos;
            let len = (end - pos).min(CHUNK) as usize;
            let first = if mirror {
                compare_mirrors(members, level == Raid10, at, &mut a[..len], &mut b[..len])?
            } else {
                parity(
                    members,
                    p,
                    &weights,
                    at,
                    &mut a[..len],
                    &mut b[..len],
                    &mut tmp[..len],
                )?
            };
            if let Some(i) = first {
                mismatch = true;
                report.first_mismatch.get_or_insert(at + i as u64);
            }
            pos += len as u64;
            report.checked_bytes += len as u64 * n as u64;
            if report.checked_bytes == total || report.checked_bytes - last >= MIB {
                progress_event(&mut progress, report.checked_bytes, total)?;
                last = report.checked_bytes;
            }
        }
        report.mismatched_rows += u64::from(mismatch)
    }
    let basis = match level {
        Raid1 => "镜像对比，每行最多 1 MiB",
        Raid10 => "近端双副本逐对比对",
        Raid6LeftSymmetric => "P 与 Q 双校验",
        _ => "P 异或校验，对成员排列与轮换方式不敏感",
    };
    report.detail = format!(
        "{basis} · 核验 {} 行 · 不一致 {} 行",
        report.rows, report.mismatched_rows
    );
    if longest != span {
        report.detail.push_str(" · 仅核验最短成员覆盖的可用范围")
    }
    if report.mismatched_rows > 0 {
        report.detail.push_str(" · 仍需额外证据定位故障盘")
    } else {
        report.detail.push_str(" · 无异常仅说明所核冗余数据一致")
    }
    Ok(report)
}
