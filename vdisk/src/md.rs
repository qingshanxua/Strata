//! Read-only recognition of Linux md version-1 superblocks. A matching UUID
//! alone is insufficient; each member must also agree on geometry and epoch.
use crate::{raid, util::*, Disk, RaidLevel};
use std::io;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdConfig {
    pub name: String,
    pub level: RaidLevel,
    pub stripe_bytes: u64,
    pub offset_bytes: u64,
    pub component_bytes: u64,
    /// Slot -> position in the caller's supplied disk slice.
    pub order: Vec<Option<usize>>,
    pub warning: String,
}

#[derive(PartialEq, Eq)]
struct Identity {
    id: [u8; 16],
    level: RaidLevel,
    stripe: u64,
    offset: u64,
    component: u64,
    count: usize,
    epoch: u64,
}
struct Label {
    identity: Identity,
    role: usize,
    name: String,
    syncing: bool,
}

fn checksum(block: &[u8]) -> u32 {
    let mut sum = 0u64;
    for (i, word) in block.chunks(4).enumerate() {
        if i * 4 == 216 {
            continue;
        }
        sum += if word.len() == 2 {
            u64::from(le16(word, 0))
        } else {
            u64::from(le32(word, 0))
        };
    }
    (sum as u32).wrapping_add((sum >> 32) as u32)
}
fn parse(disk: &mut Disk) -> io::Result<Label> {
    ensure(disk.size >= 8192, "镜像太短，找不到 Linux md 1.x 超级块")?;
    let tail = ((disk.size / 512 - 16) & !7) * 512;
    let mut candidates = vec![0, 4096, tail];
    candidates.sort_unstable();
    candidates.dedup();
    let mut found = None;
    for off in candidates {
        let mut data = [0; 4096];
        disk.exact(off, &mut data)?;
        if le32(&data, 0) != 0xa92b_4efc || le32(&data, 4) != 1 || le64(&data, 144) != off / 512 {
            continue;
        }
        let max = le32(&data, 220) as usize;
        ensure(
            (1..=1920).contains(&max) && le32(&data, 216) == checksum(&data[..256 + max * 2]),
            "Linux md 元数据校验和错误",
        )?;
        ensure(
            found.replace(data).is_none(),
            "同一文件有多份 Linux md 超级块，请检查阵列来源",
        )?;
    }
    let b = found.ok_or_else(|| bad("未识别 Linux md 1.0、1.1 或 1.2 的有效超级块"))?;
    if le32(&b, 8) & !1 != 0 {
        return Err(unsupported(
            "此 md 组件含重排、日志、故障或其他扩展标记，请手动核对参数",
        ));
    }
    let layout = le32(&b, 76);
    let level = match (le32(&b, 72) as i32, layout) {
        (-1, _) => RaidLevel::Linear,
        (0, _) => RaidLevel::Raid0,
        (1, _) => RaidLevel::Raid1,
        (5, 0) => RaidLevel::Raid5LeftAsymmetric,
        (5, 1) => RaidLevel::Raid5RightAsymmetric,
        (5, 2) => RaidLevel::Raid5LeftSymmetric,
        (5, 3) => RaidLevel::Raid5RightSymmetric,
        (6, 2) => RaidLevel::Raid6LeftSymmetric,
        (10, 0x102) => RaidLevel::Raid10,
        _ => return Err(unsupported("暂未实现此 Linux md 布局")),
    };
    let count = le32(&b, 92) as usize;
    let member = le32(&b, 160) as usize;
    ensure(
        (2..=64).contains(&count) && member < le32(&b, 220) as usize,
        "md 槽号或数量越界",
    )?;
    let role = le16(&b, 256 + 2 * member) as usize;
    ensure(role < count, "md 成员为备用、故障或非数据盘")?;
    let offset = times(le64(&b, 128), 512)?;
    let usable = times(le64(&b, 136), 512)?;
    let declared = times(le64(&b, 80), 512)?;
    let component = if matches!(level, RaidLevel::Linear | RaidLevel::Raid0) {
        usable
    } else {
        declared
    };
    ensure(component > 0 && component <= usable, "md 组件大小无效")?;
    range(offset, component, disk.size)?;
    let stripe = u64::from(le32(&b, 88)) * 512;
    let stripe = if matches!(level, RaidLevel::Linear | RaidLevel::Raid1) {
        stripe.max(65536)
    } else {
        stripe
    };
    let id = b[16..32].try_into().unwrap();
    let epoch = le64(&b, 200);
    let syncing = le64(&b, 208) < component / 512;
    let name = String::from_utf8_lossy(&b[32..64])
        .split('\0')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    Ok(Label {
        identity: Identity {
            id,
            level,
            stripe,
            offset,
            component,
            count,
            epoch,
        },
        role,
        name,
        syncing,
    })
}

/// Inspect selected members without changing their stream positions. Duplicated
/// roles, stale events, different array IDs and unequal data extents fail closed.
pub fn detect_md(disks: &mut [Disk]) -> io::Result<MdConfig> {
    if disks.is_empty() || disks.len() > 64 {
        return Err(arg("请选择 1 至 64 个 md 成员镜像"));
    }
    let labels = disks
        .iter_mut()
        .map(parse)
        .collect::<io::Result<Vec<_>>>()?;
    let base = &labels[0].identity;
    let mut config = MdConfig {
        name: labels[0].name.clone(),
        level: base.level,
        stripe_bytes: base.stripe,
        offset_bytes: base.offset,
        component_bytes: base.component,
        order: vec![None; base.count],
        warning: String::new(),
    };
    for (index, label) in labels.iter().enumerate() {
        ensure(
            label.identity == *base,
            "md 成员的阵列 ID、事件版本、起点或容量不同，请检查来源",
        )?;
        ensure(
            config.order[label.role].replace(index).is_none(),
            "多个 md 成员具有相同槽号",
        )?;
    }
    if labels.iter().any(|m| m.syncing) {
        config.warning = "md 超级块记录了未完成的同步，重建内容需另行核验".to_owned();
    }
    Ok(config)
}

/// Assemble known members using their explicit on-disk data lengths. A missing
/// role remains a hole until the RAID reader checks redundancy.
pub fn open_md(mut disks: Vec<Disk>) -> io::Result<Disk> {
    let cfg = detect_md(&mut disks)?;
    let mut available: Vec<_> = disks.drain(..).map(Some).collect();
    let members = cfg
        .order
        .into_iter()
        .map(|index| {
            index
                .map(|i| {
                    available[i]
                        .take()
                        .ok_or_else(|| bad("md 成员顺序冲突"))?
                        .slice(cfg.offset_bytes, cfg.component_bytes)
                })
                .transpose()
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut disk = raid(members, cfg.level, cfg.stripe_bytes, 0)?;
    disk.about = format!("Linux md {} · {}", cfg.name, disk.about);
    if !cfg.warning.is_empty() {
        disk.about.push_str(" · ");
        disk.about.push_str(&cfg.warning)
    }
    Ok(disk)
}
