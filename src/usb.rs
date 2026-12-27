//! Prepare one checked, independently named disk image per selected USB device.
//! Physical I/O is exclusively in the existing single-target confirmation workflow.
use crate::{
    device::{self, Physical},
    flow::*,
    media::{Media, Stamp},
    targets,
};
use anyhow::{Context, Result, ensure};
use layout::Scheme;
use std::{collections::BTreeSet, path::Path};
#[derive(Clone)]
pub enum Target {
    Template { capacity: u64, sector: u32 },
    Removable(Box<Physical>),
}
impl Target {
    pub fn params(&self) -> (u64, u32) {
        match self {
            Self::Template { capacity, sector } => (*capacity, *sector),
            Self::Removable(p) => (p.len, p.sector),
        }
    }
    pub fn name(&self) -> String {
        match self {
            Self::Template { .. } => "镜像模板".into(),
            Self::Removable(p) => format!("磁盘 {} · {}", p.n, p.model),
        }
    }
}
#[derive(Clone)]
pub struct Prepared {
    pub target: Target,
    pub file: Stamp,
    pub format: String,
}
impl Prepared {
    pub fn plan(&self, m: &Meter) -> Result<targets::Plan> {
        let Target::Removable(disk) = &self.target else {
            anyhow::bail!("模板只供检查，不绑定设备")
        };
        ensure!(
            disk.bus == "USB" && disk.removable,
            "只处理明确标记为可移除的 USB 设备"
        );
        let _verified = self.file.open()?;
        let image = Media::image(&self.file.path, Some(disk.sector), None, m)?;
        ensure!(
            image.areas.len() == 1 && image.areas[0].fs == self.format,
            "USB 模板的分区状态已变化"
        );
        targets::inspect(
            targets::Choice {
                disk: (**disk).clone(),
                part: None,
                action: targets::Action::Restore,
                image: Some(Box::new(image)),
                letter: String::new(),
            },
            m,
        )
    }
}
pub const FORMATS: [&str; 5] = ["exFAT", "FAT32", "NTFS", "FAT16", "FAT12"];
pub fn prepare(
    items: &[Target],
    dir: &Path,
    fs: &str,
    gpt: bool,
    base: &str,
    m: &Meter,
) -> Result<Vec<Prepared>> {
    ensure!((1..=32).contains(&items.len()), "每批需要 1 到 32 项");
    ensure!(FORMATS.contains(&fs), "不支持此格式");
    let base = base.trim().to_ascii_uppercase();
    ensure!(
        !base.is_empty()
            && base.len() <= 8
            && base.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "卷标前缀为 1 到 8 个英文字母、数字或下划线"
    );
    let mut disks = BTreeSet::new();
    let dir = dir.canonicalize()?;
    let name = format!(
        "Strata-USB-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    );
    let out = check_dest(&dir.join(name))?;
    for target in items {
        let (capacity, sector) = target.params();
        ensure!(
            matches!(sector, 512 | 4096)
                && capacity.is_multiple_of(sector as u64)
                && (4u64 << 20..=2u64 << 40).contains(&capacity),
            "需要 4 MiB 至 2 TiB 的完整扇区容量"
        );
        if let Target::Removable(d) = target {
            ensure!(d.bus == "USB" && d.removable, "批量准备限可移除 U 盘");
            ensure!(disks.insert(d.n), "同一磁盘被重复选择");
            d.verify_identity()?;
        }
    }
    if !disks.is_empty() {
        let owners = device::output_disk(&out)?;
        ensure!(
            !owners.is_empty() && owners.iter().all(|n| !disks.contains(n)),
            "请用另一块本地物理磁盘暂存镜像"
        );
    }
    let temp = tempfile::Builder::new()
        .prefix(".strata-usb-")
        .tempdir_in(&dir)?;
    let mut names = vec![];
    for (i, x) in items.iter().enumerate() {
        m.check()?;
        let (len, ss) = x.params();
        let label = format!("{base}{:02}", i + 1);
        let fname = format!("{label}.img");
        let path = temp.path().join(&fname);
        let scheme = if gpt { Scheme::Gpt } else { Scheme::Mbr };
        m.begin(
            format!("准备 {} / {}  ·  {}", i + 1, items.len(), x.name()),
            0,
            false,
        );
        new_file(&path, |w| {
            if len > 512 << 20 {
                crate::deploy::sparse(w)?;
            }
            w.set_len(len)?;
            let mut disk = layout::Disk::new(len, ss, scheme)?;
            let start = (1 << 20) / ss as u64;
            let size = disk
                .last_usable
                .checked_add(1)
                .and_then(|v| v.checked_sub(start))
                .context("可用扇区不足")?;
            let kind = if gpt {
                layout::BASIC
            } else {
                match fs {
                    "FAT12" => "01",
                    "FAT16" => "0E",
                    "FAT32" => "0C",
                    _ => "07",
                }
            };
            let id = disk.add(start, size, kind, if gpt { &label } else { "" })?;
            disk.save(w)?;
            m.begin(format!("初始化 {label}  ·  {fs}"), size * ss as u64, true);
            disk.format(w, id, fs, &label, |a, b| m.progress(a, b))?;
            disk.save(w)?;
            w.sync_all()?;
            let verified = layout::read(w, len, ss)?;
            ensure!(
                verified.scheme == scheme
                    && verified.issues.is_empty()
                    && verified.partitions.len() == 1,
                "分区表检查未通过"
            );
            let p = verified.partition(id)?;
            ensure!(p.start == start && p.sectors == size, "卷边界与计划不一致");
            let info = volumes::inspect(w, p.start * ss as u64, p.sectors * ss as u64)?;
            ensure!(
                info.fs == fs && info.label.trim() == label,
                "回读卷参数与计划不一致，读到 {} / {}",
                info.fs,
                info.label
            );
            m.check()
        })
        .with_context(|| format!("第 {} 个目标建立失败，未发布本批镜像", i + 1))?;
        names.push(fname);
    }
    m.check()?;
    publish(temp.path(), &out)?;
    let _previous = temp.keep();
    items
        .iter()
        .zip(names)
        .map(|(target, f)| {
            Ok(Prepared {
                target: target.clone(),
                file: Stamp::capture(out.join(f))?,
                format: fs.to_owned(),
            })
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_batches_separated_from_targets() -> Result<()> {
        let root = tempfile::tempdir()?;
        let m = Meter::default();
        for (fs, gpt, len, ss) in [
            ("FAT32", false, 80, 512),
            ("NTFS", true, 64, 512),
            ("exFAT", true, 80, 4096),
            ("FAT16", true, 24, 512),
        ] {
            let a = Target::Template {
                capacity: len << 20,
                sector: ss,
            };
            let prepared = prepare(&[a.clone(), a], root.path(), fs, gpt, "STRATA", &m)?;
            assert_eq!(prepared.len(), 2);
            for (i, row) in prepared.iter().enumerate() {
                assert!(row.plan(&m).is_err());
                let d = Media::image(&row.file.path, Some(ss), None, &m)?;
                assert_eq!(d.areas[0].label, format!("STRATA{:02}", i + 1));
                assert_eq!(d.areas[0].fs, fs);
                assert_eq!(d.len, len << 20);
            }
        }
        let bad = Target::Template {
            capacity: 4 << 20,
            sector: 512,
        };
        let good = Target::Template {
            capacity: 80 << 20,
            sector: 512,
        };
        let count = root.path().read_dir()?.count();
        assert!(prepare(&[good, bad], root.path(), "FAT32", true, "BAD", &m).is_err());
        assert_eq!(root.path().read_dir()?.count(), count);
        Ok(())
    }
}
