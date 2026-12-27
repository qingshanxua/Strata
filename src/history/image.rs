use super::*;
use layout::{Disk, Scheme};

fn check_fs(fs: &str) -> Result<()> {
    ensure!(
        writable_file_system(fs) || fs == "FAT",
        "写回镜像分区仅支持 FAT、exFAT 或 NTFS（ext2/3/4 时间点请导出到普通文件夹）"
    );
    Ok(())
}
impl Snapshot {
    /// Create a new, data-only GPT image, independent of the original volume size.
    pub fn new_image(&self, dst: &Path, len: u64, fs: &str, m: &Meter) -> Result<()> {
        check_fs(fs)?;
        ensure!(
            (8 << 20..=128u64 << 40).contains(&len)
                && len.is_multiple_of(1 << 20)
                && self.point.bytes < len,
            "新磁盘限制为 8 MiB 至 128 TiB，容量须为整 MiB 并留出文件系统空间"
        );
        let dest = self.repo.outside(dst)?;
        new_file(&dest, |w| {
            m.check()?;
            w.set_len(len)?;
            let mut d = Disk::new(len, 512, Scheme::Gpt)?;
            d.quick(1)?;
            d.save(w)?;
            self.write_to(&mut d, w, 1, fs, m)?;
            let check = layout::read(w, len, 512)?;
            check.validate()?;
            ensure!(
                check.scheme == Scheme::Gpt
                    && check.backup_valid
                    && !check.read_only
                    && check.issues.is_empty()
                    && check.partitions.len() == 1,
                "GPT 新镜像校验失败"
            );
            m.check()
        })
    }
    /// Format just a data partition of an unpublished work copy.
    pub fn restore_copy(
        self: std::sync::Arc<Self>,
        target: &Media,
        id: u32,
        fs: &str,
        dst: &Path,
        m: &Meter,
    ) -> Result<()> {
        check_fs(fs)?;
        ensure!(
            matches!(target.source, Source::Image { .. } | Source::Archive { .. }),
            "请选择静态目标镜像"
        );
        let dest = self.repo.outside(dst)?;
        crate::edit::apply(
            target,
            &dest,
            &[crate::edit::Edit::RestorePoint(id, fs.into(), self)],
            m,
        )
    }
    pub(crate) fn write_to(
        &self,
        d: &mut Disk,
        w: &mut File,
        id: u32,
        fs: &str,
        m: &Meter,
    ) -> Result<()> {
        check_fs(fs)?;
        d.validate()?;
        ensure!(
            !d.read_only && d.issues.is_empty() && matches!(d.scheme, Scheme::Gpt | Scheme::Mbr),
            "目标必须是结构正常的 MBR / GPT 磁盘镜像"
        );
        let p = d.partition(id)?;
        ensure!(
            !p.active
                && !p.hidden()
                && p.attrs == 0
                && matches!(
                    p.kind.as_str(),
                    layout::BASIC | "01" | "04" | "06" | "07" | "0B" | "0C" | "0E"
                ),
            "只允许普通数据分区"
        );
        let area = Span::new(
            p.start * d.sector_size as u64,
            p.sectors * d.sector_size as u64,
            d.size,
        )?;
        ensure!(self.point.bytes < area.len, "目标数据分区空间不足");
        self.repo.load(&self.summary.id)?;
        m.begin("准备工作镜像与新文件系统", area.len, true);
        d.format(w, id, fs, "RESTORED", |n, t| m.progress(n, t))?;
        d.save(w)?;
        m.begin("从校验过的历史块还原文件和目录", self.point.bytes, true);
        let mut done = 0;
        for e in self.rows() {
            m.check()?;
            if e.dir {
                d.mkdir(w, id, &e.path)
                    .with_context(|| format!("建立目录失败 {}", e.path))?;
            } else {
                let mut input = Contents::new(&self.repo, e, m);
                d.write_file(w, id, &e.path, &mut input, e.size, |n, _| {
                    m.progress(done + n, self.point.bytes)
                })
                .with_context(|| {
                    format!("还原文件失败 {}，请核对可用空间和文件系统限制", e.path)
                })?;
                done += e.size;
            }
        }
        w.sync_all()?;
        m.begin("重新扫描卷并逐个核对内容和目录", self.point.bytes, true);
        let cat = catalogue(w, &area, m)?;
        ensure!(
            cat.info.fs == fs || (fs == "FAT" && cat.info.fs.starts_with("FAT")),
            "文件系统类型回读不符"
        );
        let mut expected: BTreeMap<_, _> = self.rows().iter().map(|e| (&e.path, e)).collect();
        let mut verified = 0;
        for e in cat.entries {
            m.check()?;
            let old = expected
                .remove(&e.path)
                .with_context(|| format!("回读时存在意外项目 {}", e.path))?;
            ensure!(old.dir == e.is_dir, "回读类型不符 {}", e.path);
            if e.is_dir {
                continue;
            }
            let mut sha = Sha256::new();
            let n = volumes::export_with_progress(w, &e, &mut sha, &m.stop, |n, _| {
                m.progress(verified + n, self.point.bytes);
            })?;
            ensure!(
                n == old.size && e.size == old.size && hex(&sha.finalize()) == old.hash,
                "回读内容不符 {}",
                e.path
            );
            verified += n;
        }
        ensure!(
            verified == self.point.bytes && expected.is_empty(),
            "文件或目录回读不完整"
        );
        m.check()
    }
}
