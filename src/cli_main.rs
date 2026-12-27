//! Offline automation front-end for the same engines as the GUI.
//! Device enumeration is separate. Input arguments are regular files only.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Write},
    path::{Path, PathBuf},
};
use strata::{
    browse::Listing,
    carve, device,
    edit::{self, Edit},
    flow::*,
    media::{self, Media, Source},
    sample, scan,
};
use vdisk::Format;
const HELP: &str = r#"盘序 Strata • 镜像命令行
命令成功时输出 UTF-8 JSON。目录须已存在。所有输出都使用全新文件名。

  strata-cli --version
  strata-cli devices
  strata-cli smart-list 镜像 分区号
  strata-cli smart-get 镜像 分区号 条目序号 新文件
  strata-cli smart-export 镜像 分区号 新建导出文件夹的上级目录
  strata-cli tree-export 镜像 分区号 新建导出文件夹的上级目录
  strata-cli boot-check 镜像 分区号
  strata-cli fs-check 镜像 分区号
  strata-cli resize-assess 镜像 分区号 目标扇区数
  strata-cli gpt-diagnose 镜像
  strata-cli gpt-repair 镜像 auto|primary|primary-expand|backup|pmbr 新副本.img
  strata-cli convert-diagnose 镜像 GPT|MBR
  strata-cli probe 镜像 [起始LBA] [扇区数] [--deep]
  strata-cli wipe-free 镜像 分区号 zero|ones|random|dod3|gb46864 新副本.img
  strata-cli ntfs-align 镜像 分区号 新副本.img
  strata-cli history-add 镜像 分区号 备份库上级目录 说明 [--base 基准镜像]
  strata-cli history-list|history-index 备份库上级目录
  strata-cli history-files|history-verify 备份库上级目录 时间点ID
  strata-cli history-compare 备份库上级目录 旧ID 新ID
  strata-cli history-get 备份库上级目录 时间点ID /卷内路径 新文件
  strata-cli history-export 备份库上级目录 时间点ID 新文件夹
  strata-cli history-image 备份库上级目录 时间点ID 容量MiB 文件系统 新镜像.img
  strata-cli history-restore 备份库上级目录 时间点ID 目标镜像 分区号 文件系统 新副本.img
  只处理普通文件和目录，丢弃时间、权限、系统结构。历史文件不加密，请保留整个 StrataHistory 目录。
  history-restore 将在副本中重新格式化所选分区。支持 FAT / FAT12 / FAT16 / FAT32 / exFAT / NTFS。
  strata-cli ldm-basic 动态磁盘镜像 MBR|GPT 新基本盘.img
  strata-cli speed-file 本地目录 测速方案.json
  仅 speed-file 在所选文件夹中建立并清理临时测速文件。读取模式也要写入初始文件。不要在待恢复的卷上运行。
  strata-cli pool-info 系统版本 成员1.img [成员2.img …]
  strata-cli pool-hash 系统版本 空间编号 成员1.img [成员2.img …]
  strata-cli pool-save 系统版本 空间编号 输出.img 成员1.img [成员2.img …]
  存储池只读实验功能。创建系统版本为 8.1 / 10 / 11 / 2012 / 2016 / 2019。
  strata-cli pe-wim add|clean 来源.wim wimlib原始.zip 新映像.wim
  strata-cli pe-media Media目录 容量MiB 输出.img
  strata-cli uefi-list VARS.fd
  strata-cli uefi-add VARS.fd GPT镜像 分区号 /EFI/BOOT/BOOTX64.EFI 名称 新VARS.fd
  strata-cli uefi-set VARS.fd 0001,0000 一次启动编号 等待秒数 新VARS.fd
  strata-cli uefi-title VARS.fd 0001 名称 新VARS.fd
  strata-cli uefi-remove VARS.fd 0001 新VARS.fd
  strata-cli boot-menu BCD副本
  strata-cli boot-save BCD副本 等待秒数 默认项编号 新名称 输出.bcd
  strata-cli usb-images 输出目录 容量MiB 数量 GPT|MBR 文件系统 前缀 512|4096
  strata-cli sample 练习.sdi
  strata-cli create 新盘.img 容量MiB GPT|MBR 分区数 文件系统|none [--sparse]
  strata-cli inspect 镜像
  strata-cli list 镜像 分区号
  strata-cli extract 镜像 分区号 条目序号 输出文件
  strata-cli recover 镜像 分区号 输出目录
  strata-cli restore-to 目标镜像 分区号 备份文件 新副本.img [--base 完整基准.raw或.sdi]
  strata-cli rescue-start 镜像 分区号 记录.srs
  strata-cli rescue-resume 镜像 分区号 记录.srs
  strata-cli rescue-retry 镜像 分区号 记录.srs
  strata-cli rescue-info 记录.srs
  strata-cli rescue-map 记录.srs
  strata-cli rescue-multi 镜像 分区号 记录.srs [seq|rev|meta|edge]
  strata-cli rescue-csv 记录.srs 新建.csv
  strata-cli carve-types
  strata-cli carve-verify 镜像 扫描结果.json
  strata-cli vdisk-inspect 镜像
  strata-cli vdisk-chain 候选1 [候选2 …]
  strata-cli vdisk-flatten 格式 输出镜像 候选1 [候选2 …]
  strata-cli raid-detect 成员1 成员2 [成员3 …]
  strata-cli smart-clone 源镜像 目标容量MiB 目标.img [--allocated]
  strata-cli wipe-range 镜像 分区号 zero|ones|random|dod3|gb46864 输出副本.img
  strata-cli sdi-chain 归档1.sdi [归档2.sdi …]
  strata-cli sdi-consolidate 输出.sdi 归档1.sdi [归档2.sdi …]
  strata-cli bitlocker-check 镜像 分区号
  strata-cli history-verify-detail 备份库上级目录 时间点ID
  strata-cli history-prune 备份库上级目录 保留份数
  strata-cli pool-auto 成员1.img [成员2.img …]
  strata-cli ntfs-index 镜像 分区号 扫描.nscan
  strata-cli load-index 镜像 分区号 扫描.nscan
  strata-cli import-dir 镜像 分区号 本地目录 /卷内新目录 副本.img
  strata-cli write-file 镜像 分区号 本地文件 /卷内路径 副本.img
  strata-cli mkdir 镜像 分区号 /卷内目录 副本.img
  strata-cli rename-file 镜像 分区号 /原路径 /新路径 副本.img
  strata-cli delete-file 镜像 分区号 /卷内路径 副本.img
  strata-cli format 镜像 分区号 文件系统 卷标 副本.img
  strata-cli html 镜像 分区号 目录.html
  strata-cli carve 镜像 分区号 扫描结果.json [--types jpg,pdf,xlsx]
  strata-cli carve-export 镜像 扫描结果.json 输出目录 [--suggest-names]
  strata-cli backup 镜像 分区号 备份.sdi [--allocated] [--level store|fast|balanced|dense] [--base 完整基准.sdi]
  strata-cli verify 镜像.sdi或记录.srs [--base 完整基准.raw或.sdi]
  strata-cli clone 镜像 分区号 副本.img
  strata-cli hash 镜像 分区号
  strata-cli compare 镜像 另一镜像
  strata-cli convert 镜像 格式 新容器
  strata-cli table-save 镜像 分区表文件
  strata-cli table-restore 镜像 分区表文件 副本.img
  strata-cli label 镜像 分区号 新卷标 副本.img
  strata-cli merge 镜像 左分区号 右分区号 新目录名 副本.img
  strata-cli resize 镜像 分区号 新扇区数 副本.img
  strata-cli extend 镜像 目标分区号 来源分区号或gap@起始LBA 划入MiB 副本.img
  strata-cli patch 镜像 绝对字节偏移 十六进制数据 副本.img

分区号为 inspect 返回的 number，0 表示整盘。提取使用 list 的 index。
recover 仅导出可读的已删除记录。按类型搜索请用 carve，再用 carve-export。
sample 的 .sdi 为压缩格式，.img 为裸镜像。create / format 支持 FAT12、FAT16、FAT32、exFAT、NTFS、ext2、ext3、ext4、Btrfs、XFS、HFS+、HFSX（format 卷标填 - 为空）。
write-file / import-dir / mkdir / rename-file / delete-file / resize 支持 FAT、exFAT、NTFS 与 ext2/3/4 工作副本。
格式名称可用文件扩展名。可在末尾添加 --base 基准.img 读取差分归档，
或在 backup 命令使用 --base 基准.sdi 创建差异归档。基准为同长度的 RAW 或完整 SDI。
--allocated 只保留分区元数据和已用簇，空闲簇用零替代，不能用于保留已删除内容。
uefi-* 仅适用于离线 OVMF VARS。启动编号为四位十六进制。uefi-set 用 - 清空对应字段。
boot-save 仅更新已有菜单项，编号从 order 列表的 1 开始。名称为 - 则保留。
usb-images 只建立普通文件。devices 读取本机设备元数据，命令行没有设备写入命令。
"#;
fn arg(a: &[String], i: usize) -> Result<&str> {
    a.get(i)
        .map(String::as_str)
        .context("缺少参数，使用 help 查看命令")
}
fn path(a: &[String], i: usize) -> Result<PathBuf> {
    let p = Path::new(arg(a, i)?);
    ensure!(!p.as_os_str().is_empty(), "路径为空");
    Ok(std::path::absolute(p)?)
}
fn fmt(name: &str) -> Result<Format> {
    if name.eq_ignore_ascii_case("raw") {
        return Ok(Format::Raw);
    }
    Format::OUTPUTS
        .into_iter()
        .find(|f| {
            f.extension().eq_ignore_ascii_case(name) || f.to_string().eq_ignore_ascii_case(name)
        })
        .context("未知输出格式")
}
fn inspect(d: &Media) -> Value {
    json!({"name": d.name,"container": d.bus,"bytes":d.len,"sector":d.sector,"table":d.scheme,"partitions":d.areas,"warnings":d.warnings,"unallocated":d.unallocated()})
}
fn run(mut a: Vec<String>) -> Result<Value> {
    let m = &Meter::default();
    let sparse = a.len() == 7 && a[0] == "create" && a[6] == "--sparse";
    if sparse {
        a.pop();
    }
    let mut settings = strata::vault::Settings::default();
    let base = if a.first().is_some_and(|s| s == "backup") && a.len() >= 4 {
        use strata::vault::Level;
        let mut flag_level = false;
        let mut base = None;
        let mut i = 4;
        while i < a.len() {
            match a[i].as_str() {
                "--allocated" if !settings.allocated => settings.allocated = true,
                "--level" if !flag_level => {
                    flag_level = true;
                    i += 1;
                    settings.level = match arg(&a, i)? {
                        "store" => Level::Store,
                        "fast" => Level::Fast,
                        "balanced" => Level::Balanced,
                        "dense" => Level::Dense,
                        _ => bail!("压缩等级应为 store、fast、balanced 或 dense"),
                    };
                }
                "--base" if base.is_none() => {
                    i += 1;
                    base = Some(path(&a, i)?);
                }
                _ => bail!("无效或重复的备份选项 {}", a[i]),
            }
            i += 1;
        }
        a.truncate(4);
        base
    } else if a.len() >= 3 && a[a.len() - 2] == "--base" {
        let f = path(&a, a.len() - 1)?;
        a.truncate(a.len() - 2);
        Some(f)
    } else {
        None
    };
    let types = if a.len() == 6 && a[0] == "carve" && a[4] == "--types" {
        let list = carve::type_list(&a[5])?;
        ensure!(!list.is_empty(), "请指定文件类型");
        a.truncate(4);
        list
    } else {
        Vec::new()
    };
    let titles = a.len() == 5 && a[0] == "carve-export" && a[4] == "--suggest-names";
    if titles {
        a.pop();
    }
    let allow_overwritten = a.len() == 4 && a[0] == "list" && a[3] == "--overwritten";
    if allow_overwritten {
        a.pop();
    }
    let probe_deep = a.first().is_some_and(|s| s == "probe")
        && a.last().is_some_and(|s| s == "--deep");
    if probe_deep {
        a.pop();
    }
    let cmd = arg(&a, 0)?;
    if cmd == "carve-types" {
        ensure!(a.len() == 1 && base.is_none(), "carve-types 不接受参数");
        let specs = carve::format_specs();
        return Ok(json!({
            "count": carve::format_count(),
            "categories": carve::FormatCategory::ALL.iter().map(|c| c.label()).collect::<Vec<_>>(),
            "formats": specs.iter().map(|s| json!({
                "ext": s.ext,
                "group": s.group,
                "category": s.category.label(),
                "label": s.label
            })).collect::<Vec<_>>()
        }));
    }
    if cmd == "vdisk-inspect" {
        ensure!(a.len() == 2 && base.is_none(), "需要指定一个虚拟磁盘或镜像文件");
        let mut f = media::Stamp::capture(path(&a, 1)?)?.open()?;
        let info = vdisk::inspect_file(&mut f)?;
        return Ok(json!({
            "format": info.format.to_string(),
            "virtual_size": info.virtual_size,
            "physical_size": info.physical_size,
            "sector_size": info.sector_size,
            "is_differencing": info.is_differencing,
            "self_id": info.self_id,
            "parent_id": info.parent_id,
            "parent_hint": info.parent_hint,
            "backing_format": info.backing_format,
            "description": info.description,
            "notes": info.notes,
            "snapshots": info.snapshots.iter().map(|s| json!({
                "id": s.id,
                "name": s.name,
                "parent_id": s.parent_id,
                "vm_state_size": s.vm_state_size
            })).collect::<Vec<_>>()
        }));
    }
    if cmd == "vdisk-chain" {
        ensure!(a.len() >= 2 && a.len() <= 33 && base.is_none(), "请提供 1 至 32 个候选镜像");
        let mut cands = Vec::new();
        for p in &a[1..] {
            let full = std::path::absolute(Path::new(p))?;
            let label = full.file_name().unwrap_or_default().to_string_lossy().into_owned();
            cands.push((label, media::Stamp::capture(&full)?.open()?));
        }
        let (chain, _disk) = vdisk::resolve_chain(cands)?;
        return Ok(json!({
            "format": chain.format.to_string(),
            "depth": chain.depth,
            "virtual_size": chain.virtual_size,
            "sector_size": chain.sector_size,
            "warnings": chain.warnings,
            "ordered": chain.ordered.iter().map(|n| json!({
                "input_index": n.input_index,
                "label": n.label,
                "is_differencing": n.info.is_differencing,
                "self_id": n.info.self_id,
                "parent_id": n.info.parent_id
            })).collect::<Vec<_>>()
        }));
    }
    if cmd == "vdisk-flatten" {
        ensure!(a.len() >= 4 && a.len() <= 35 && base.is_none(), "用法: vdisk-flatten 格式 输出镜像 候选1 [候选2 …]");
        let target_fmt = fmt(&a[1])?;
        let out = path(&a, 2)?;
        let mut cands = Vec::new();
        for p in &a[3..] {
            let full = std::path::absolute(Path::new(p))?;
            let label = full.file_name().unwrap_or_default().to_string_lossy().into_owned();
            cands.push((label, media::Stamp::capture(&full)?.open()?));
        }
        let name = out.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let rep = new_file(&out, |w| {
            Ok(vdisk::flatten_chain(cands, w, target_fmt, &name, |_, _| true)?)
        })?;
        return Ok(json!({
            "source_layers": rep.source_layers,
            "source_format": rep.source_format.to_string(),
            "output_format": rep.output_format.to_string(),
            "virtual_size": rep.virtual_size,
            "output_bytes": rep.output_bytes,
            "sector_size": rep.sector_size,
            "output": out
        }));
    }
    if cmd == "raid-detect" {
        ensure!((3..=7).contains(&a.len()) && base.is_none(), "请提供 2 至 6 个成员镜像（缺盘位用 - 表示）");
        let mut disks = Vec::new();
        for token in &a[1..] {
            if token == "-" {
                disks.push(None);
            } else {
                let st = media::Stamp::capture(std::path::absolute(Path::new(token))?)?;
                disks.push(Some(vdisk::Disk::from_file(st.open()?)?));
            }
        }
        let guesses = vdisk::auto_detect_raid(&mut disks, 0, 1, |_, _| true)?;
        return Ok(json!({
            "count": guesses.len(),
            "candidates": guesses.iter().map(|g| json!({
                "level": g.level.to_string(),
                "order": g.order,
                "stripe_bytes": g.stripe_bytes,
                "missing_slot": g.missing_slot,
                "parity_matches": g.parity_matches,
                "parity_samples": g.parity_samples,
                "score": g.score,
                "tied": g.tied,
                "tested": g.tested,
                "evidence": g.evidence
            })).collect::<Vec<_>>()
        }));
    }
    if cmd == "sdi-chain" {
        ensure!(a.len() >= 2 && a.len() <= 33 && base.is_none(), "请提供 1 至 32 份 SDI 归档");
        let files = (1..a.len())
            .map(|i| media::Stamp::capture(path(&a, i)?))
            .collect::<Result<Vec<_>>>()?;
        return Ok(serde_json::to_value(strata::vault::inspect_chain(&files, m)?)?);
    }
    if cmd == "sdi-consolidate" {
        ensure!(a.len() >= 3 && a.len() <= 34 && base.is_none(), "用法: sdi-consolidate 输出.sdi 归档1 [归档2 …]");
        let out = path(&a, 1)?;
        let files = (2..a.len())
            .map(|i| media::Stamp::capture(path(&a, i)?))
            .collect::<Result<Vec<_>>>()?;
        let (info, stats) = strata::vault::consolidate_chain(&files, &out, strata::vault::Level::Balanced, m)?;
        return Ok(json!({
            "sha256": info.sha256,
            "bytes": info.len,
            "archive_bytes": info.saved,
            "compressed_blocks": info.packed,
            "zero_blocks": info.zeros,
            "inherited_blocks": info.inherited,
            "dedup": stats,
            "output": out
        }));
    }
    if cmd == "pool-auto" {
        ensure!((2..=33).contains(&a.len()) && base.is_none(), "请提供 1 至 32 份成员镜像");
        let input = (1..a.len())
            .map(|i| media::Stamp::capture(path(&a, i)?))
            .collect::<Result<Vec<_>>>()?;
        return Ok(serde_json::to_value(strata::pools::inspect_auto(input, m)?)?);
    }
    if cmd == "smart-clone" {
        let mut allocated_only = false;
        if a.last().is_some_and(|s| s == "--allocated") {
            allocated_only = true;
            a.pop();
        }
        ensure!(a.len() == 4 && base.is_none(), "用法: smart-clone 源镜像 目标容量MiB 目标.img [--allocated]");
        let src = Media::image(&path(&a, 1)?, None, None, m)?;
        let target_bytes = quantity(&a[2])?
            .checked_mul(1 << 20)
            .context("目标容量超出范围")?;
        let opt = strata::smart::SmartCloneOptions {
            target_bytes,
            allocated_only,
            expand_gpt_usable: true,
            compact_partitions: true,
            verify: true,
        };
        let rep = strata::smart::smart_clone_disk(&src, &path(&a, 3)?, &opt, m)?;
        return Ok(serde_json::to_value(rep)?);
    }
    if cmd.starts_with("history-") && cmd != "history-add" {
        use strata::history::{self, Snapshot};
        ensure!(base.is_none(), "仅备份来源可指定差分基准");
        let dir = path(&a, 1)?;
        if cmd == "history-index" && a.len() == 2 {
            return Ok(json!(history::index(&dir, m)?));
        }
        if cmd == "history-list" && a.len() == 2 {
            return Ok(json!(history::list(&dir, m)?));
        }
        if cmd == "history-prune" && a.len() == 3 {
            let keep = quantity(&a[2])? as usize;
            let policy = history::RetentionPolicy {
                keep_latest: Some(keep),
                max_age_days: None,
                protect_ids: vec![],
                gc_blocks: true,
                force_gc_on_damaged_manifests: false,
            };
            return Ok(serde_json::to_value(history::prune(&dir, &policy, m)?)?);
        }
        let point = Snapshot::open(&dir, arg(&a, 2)?)?;
        match (cmd, a.len()) {
            ("history-files", 3) => {
                return Ok(json!(
                    point
                        .rows()
                        .iter()
                        .map(|r| json!({"path":r.path,"dir":r.dir,"size":r.size,"sha256":r.hash}))
                        .collect::<Vec<_>>()
                ));
            }
            ("history-verify", 3) => point.verify(m)?,
            ("history-verify-detail", 3) => {
                return Ok(serde_json::to_value(point.verify_detailed(m)?)?);
            }
            ("history-compare", 4) => {
                return Ok(json!(Snapshot::open(&dir, &a[3])?.compare(&point)));
            }
            ("history-get", 5) => point.extract(&a[3], &path(&a, 4)?, m)?,
            ("history-export", 4) => point.export(&path(&a, 3)?, m)?,
            ("history-image", 6) => {
                let len = quantity(&a[3])?
                    .checked_mul(1 << 20)
                    .context("镜像容量超出范围")?;
                point.new_image(&path(&a, 5)?, len, &a[4], m)?;
            }
            ("history-restore", 7) => {
                let target = Media::image(&path(&a, 3)?, None, None, m)?;
                let summary = point.summary.clone();
                std::sync::Arc::new(point).restore_copy(
                    &target,
                    a[4].parse()?,
                    &a[5],
                    &path(&a, 6)?,
                    m,
                )?;
                return Ok(json!({"point":summary,"complete":true}));
            }
            _ => bail!("时间点命令或参数数量有误，请查看 help"),
        }
        return Ok(json!({"point":point.summary,"complete":true}));
    }
    if cmd == "ldm-basic" {
        ensure!(
            a.len() == 4 && base.is_none(),
            "需要一份简单卷磁盘镜像、分区表类型和新的输出文件"
        );
        let input = media::Stamp::capture(path(&a, 1)?)?;
        let scheme = match a[2].to_ascii_uppercase().as_str() {
            "MBR" => layout::Scheme::Mbr,
            "GPT" => layout::Scheme::Gpt,
            _ => bail!("请选择 MBR 或 GPT"),
        };
        let report = edit::basic_copy(&input, &path(&a, 3)?, scheme, m)?;
        return Ok(json!({"scheme":a[2],"partitions":report}));
    }
    if cmd == "speed-file" {
        ensure!(
            a.len() == 3 && base.is_none(),
            "需要指定目录和测速方案 JSON"
        );
        let plan: strata::bench::Plan =
            serde_json::from_slice(&read_limited(&path(&a, 2)?, 16384)?)?;
        return Ok(serde_json::to_value(strata::bench::run(
            &path(&a, 1)?,
            &plan,
            m,
        )?)?);
    }
    if let Some(start) = match cmd {
        "pool-info" => Some(2),
        "pool-hash" => Some(3),
        "pool-save" => Some(4),
        _ => None,
    } {
        ensure!(
            base.is_none() && (start + 1..=start + 32).contains(&a.len()),
            "请选择 1 至 32 份成员镜像，不接受差异基准"
        );
        let profile = strata::pools::Profile::parse(arg(&a, 1)?)?;
        let input = (start..a.len())
            .map(|i| media::Stamp::capture(path(&a, i)?))
            .collect::<Result<Vec<_>>>()?;
        let catalog = strata::pools::inspect(input, profile, m)?;
        if cmd == "pool-info" {
            return Ok(serde_json::to_value(catalog)?);
        }
        let id = arg(&a, 2)?.parse()?;
        let view = catalog.view(id)?;
        let mut reader = view.open(m)?;
        let size = view.len;
        let digest = if cmd == "pool-save" {
            new_file(&path(&a, 3)?, |out| {
                let sha = pump(&mut reader, 0, size, out, m, "导出存储空间")?;
                out.sync_all()?;
                ensure!(sha == hash_range(out, 0, size, m)?, "结果回读不一致");
                Ok(sha)
            })?
        } else {
            hash_range(&mut reader, 0, size, m)?
        };
        return Ok(
            json!({"id":id,"len":size,"sha256":digest,"experimental":true,"verified_output":cmd=="pool-save"}),
        );
    }
    let expected = match cmd {
        "uefi-list" => 2,
        "uefi-add" => 7,
        "uefi-set" => 6,
        "uefi-title" => 5,
        "uefi-remove" => 4,
        "devices" => 1,
        "sample" | "inspect" | "verify" | "boot-menu" | "rescue-info" | "rescue-map"
        | "gpt-diagnose" => 2,
        "list" | "hash" | "compare" | "table-save" | "rescue-csv" | "boot-check" | "smart-list"
        | "fs-check" | "convert-diagnose" | "carve-verify" | "bitlocker-check" => {
            3
        }
        "recover" | "ntfs-index" | "load-index" | "carve" | "carve-export" | "html" | "clone"
        | "backup" | "convert" | "table-restore" | "pe-media" | "rescue-start"
        | "rescue-resume" | "rescue-retry" | "ntfs-align" | "smart-export" | "tree-export"
        | "resize-assess" | "gpt-repair" => 4,
        "extract" | "label" | "patch" | "pe-wim" | "restore-to" | "resize" | "history-add"
        | "smart-get" | "wipe-free" | "wipe-range" | "mkdir" | "delete-file" => 5,
        "probe" => a.len().clamp(2, 4),
        "rescue-multi" => a.len().clamp(4, 5),
        "create" | "boot-save" | "import-dir" | "merge" | "extend" | "format" | "write-file"
        | "rename-file" => 6,
        "usb-images" => 8,
        _ => bail!("未知命令，请运行 strata-cli help"),
    };
    ensure!(a.len() == expected, "参数数量不符，请运行 strata-cli help");
    if cmd == "devices" {
        ensure!(base.is_none(), "此命令不使用基准");
        return Ok(Value::Array(
            device::inventory()
                .into_iter()
                .map(|p| {
                    let n = p.n;
                    let mut v = inspect(&Media::physical(p));
                    v["device"] = json!(n);
                    v
                })
                .collect(),
        ));
    }
    if matches!(cmd, "pe-wim" | "pe-media") {
        ensure!(base.is_none(), "PE 操作不使用基准");
        let cli = std::env::current_exe()?;
        let tools = strata::pe::Tools {
            gui: cli.with_file_name("Strata.exe"),
            cli: Some(cli),
        };
        if cmd == "pe-media" {
            let bytes = quantity(&a[2])?.checked_mul(1 << 20).context("容量过大")?;
            let files = strata::pe::build(&path(&a, 1)?, &path(&a, 3)?, bytes, &tools, m)?;
            return Ok(json!({"files":files,"bytes":bytes,"checked":true}));
        }
        use strata::winpe::Mode;
        let mode = match a[1].as_str() {
            "add" => Mode::Include,
            "clean" => Mode::Remove,
            _ => bail!("请使用 add 或 clean"),
        };
        let hash =
            strata::winpe::rebuild(&path(&a, 2)?, &path(&a, 4)?, &path(&a, 3)?, mode, &tools, m)?;
        return Ok(json!({"sha256":hash,"checked":true,"mode":a[1]}));
    }
    let input = path(&a, 1)?;
    if cmd.starts_with("uefi-") {
        ensure!(base.is_none(), "此命令不接受基准镜像");
        let id = |s: &str| -> Result<u16> {
            ensure!(
                s.len() == 4 && s.bytes().all(|c| c.is_ascii_hexdigit()),
                "启动编号应为四位十六进制"
            );
            Ok(u16::from_str_radix(s, 16)?)
        };
        let mut menu = strata::firmware::Menu::read(&input)?;
        match cmd {
            "uefi-list" => return Ok(json!(menu)),
            "uefi-add" => {
                let media = Media::image(&path(&a, 2)?, None, None, m)?;
                menu.add(&media, a[3].parse()?, &a[4], &a[5], m)?;
            }
            "uefi-set" => {
                menu.order = if a[2] == "-" {
                    Vec::new()
                } else {
                    a[2].split(',').map(id).collect::<Result<_>>()?
                };
                menu.next = if a[3] == "-" { None } else { Some(id(&a[3])?) };
                menu.timeout = if a[4] == "-" {
                    None
                } else {
                    Some(a[4].parse()?)
                };
            }
            "uefi-title" => menu.rename(id(&a[2])?, &a[3])?,
            "uefi-remove" => menu.remove(id(&a[2])?)?,
            _ => unreachable!(),
        }
        return Ok(json!(menu.save_as(&input, &path(&a, a.len() - 1)?)?));
    }
    if matches!(cmd, "rescue-info" | "rescue-csv" | "rescue-map") {
        ensure!(base.is_none(), "救援记录不使用差异基准");
        let snap = strata::rescue::Snapshot::open(&input, m)?;
        if cmd == "rescue-map" {
            return Ok(json!(snap.heatmap(1024)?));
        }
        if cmd == "rescue-csv" {
            snap.csv(&path(&a, 2)?, m)?;
        }
        return Ok(json!(snap.status()));
    }
    if matches!(cmd, "boot-menu" | "boot-save") {
        ensure!(base.is_none(), "BCD 操作不使用基准");
        let menu = strata::bcd::read(&input)?;
        if cmd == "boot-menu" {
            return Ok(json!(menu));
        }
        let n: usize = quantity(&a[3])?.try_into()?;
        let id = menu
            .order
            .get(n.checked_sub(1).context("编号从 1 开始")?)
            .context("默认项超出菜单范围")?
            .clone();
        let changes = strata::bcd::Changes {
            timeout: Some(quantity(&a[2])?),
            default: Some(id.clone()),
            order: None,
            rename: (a[4] != "-").then(|| (id, a[4].clone())),
        };
        return Ok(json!(strata::bcd::update(
            &input,
            &menu,
            &changes,
            &path(&a, 5)?
        )?));
    }
    if cmd == "usb-images" {
        ensure!(base.is_none(), "USB 镜像不使用基准");
        let capacity = quantity(&a[2])?.checked_mul(1 << 20).context("容量过大")?;
        let count = quantity(&a[3])?;
        ensure!((1..=32).contains(&count), "每批 1 到 32 项");
        let gpt = match a[4].to_ascii_uppercase().as_str() {
            "GPT" => true,
            "MBR" => false,
            _ => bail!("请使用 GPT 或 MBR"),
        };
        let fs = strata::usb::FORMATS
            .iter()
            .copied()
            .find(|s| s.eq_ignore_ascii_case(&a[5]))
            .context("不支持的文件系统")?;
        let sector = quantity(&a[7])?.try_into()?;
        let targets = vec![strata::usb::Target::Template { capacity, sector }; count as usize];
        let batch = strata::usb::prepare(&targets, &input, fs, gpt, &a[6], m)?;
        return Ok(
            json!({"sector":sector,"paths":batch.iter().map(|v|&v.file.path).collect::<Vec<_>>() }),
        );
    }
    if matches!(cmd, "sample" | "create") {
        ensure!(base.is_none(), "此命令不使用基准");
        if cmd == "sample" {
            let ext = input
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            ensure!(
                matches!(&*ext, "img" | "sdi" | "raw"),
                "请选择 .img、.raw 或 .sdi 后缀"
            );
            sample::create(&input, ext == "sdi", m)?;
        } else {
            let len = quantity(&a[2])?.checked_mul(1 << 20).context("容量过大")?;
            let scheme = match a[3].to_uppercase().as_str() {
                "GPT" => layout::Scheme::Gpt,
                "MBR" => layout::Scheme::Mbr,
                _ => bail!("分区表必须为 GPT 或 MBR"),
            };
            let parts = a[4].parse::<u32>()?;
            ensure!((1..=128).contains(&parts), "分区数应在 1 到 128 之间");
            let kind = match a[5].to_ascii_lowercase().as_str() {
                "none" => "",
                "fat" => "FAT",
                "fat12" => "FAT12",
                "fat16" => "FAT16",
                "fat32" => "FAT32",
                "ntfs" => "NTFS",
                "exfat" => "exFAT",
                "ext2" => "ext2",
                "ext3" => "ext3",
                "ext4" => "ext4",
                "btrfs" => "Btrfs",
                "xfs" => "XFS",
                "hfs+" | "hfsplus" => "HFS+",
                "hfsx" => "HFSX",
                _ => bail!("未知文件系统（支持 FAT/FAT12/FAT16/FAT32/exFAT/NTFS/ext2/ext3/ext4/Btrfs/XFS/HFS+/HFSX）"),
            };
            edit::create_raw(&input, len, 512, (scheme, parts, kind), sparse, m)?;
        }
        return Ok(inspect(&Media::image(&input, None, None, m)?));
    }
    let d = Media::image(
        &input,
        None,
        if matches!(cmd, "backup" | "restore-to") {
            None
        } else {
            base.as_deref()
        },
        m,
    )?;
    ensure!(
        base.is_none()
            || matches!(cmd, "backup" | "restore-to")
            || matches!(d.source, Source::Archive { .. }),
        "仅差分归档可读取基准文件"
    );
    let index = || -> Result<Option<usize>> {
        let n = arg(&a, 2)?.parse::<u32>()?;
        if n == 0 {
            return Ok(None);
        }
        let mut found = d.areas.iter().enumerate().filter(|(_, p)| p.number == n);
        let i = found.next().context("找不到所选分区号")?.0;
        ensure!(found.next().is_none(), "分区号不唯一");
        Ok(Some(i))
    };
    let span = || d.range(index()?);
    if cmd == "history-add" {
        ensure!(a.len() == 5, "请提供镜像、分区号、目录和说明");
        return Ok(json!(strata::history::capture(
            &d,
            span()?,
            &path(&a, 3)?,
            arg(&a, 4)?,
            m
        )?));
    }
    let export = |l: Listing, dir: &Path, deleted: bool| -> Result<Value> {
        let ids = l
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                if deleted {
                    r.deleted && !r.dir && r.readable()
                } else {
                    r.dir || r.readable() || cmd == "tree-export"
                }
            })
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        ensure!(!ids.is_empty(), "没有可导出的文件");
        let b = l.batch(&d, &ids, dir, m)?;
        Ok(
            json!({"folder":b.root,"saved":b.saved,"directories":b.directories,"failed":b.failed,"bytes":b.bytes,"cancelled":b.cancelled,"errors":b.errors,"warnings":l.warnings}),
        )
    };
    match cmd {
        "inspect" => Ok(inspect(&d)),
        "bitlocker-check" => {
            let s = span()?;
            let mut r = d.source.open(m)?;
            let rep = strata::vault::inspect_bitlocker_metadata(&mut r, s.start, s.len)?;
            Ok(serde_json::to_value(rep)?)
        }
        "wipe-range" => {
            use strata::smart::WipePattern;
            let pat = match a[3].to_ascii_lowercase().as_str() {
                "zero" => WipePattern::Zeros,
                "ones" => WipePattern::Ones,
                "random" => WipePattern::PseudoRandom,
                "dod3" => WipePattern::DoD522022M,
                "gb46864" => WipePattern::Gb46864Ref,
                _ => bail!("擦除模式应为 zero、ones、random、dod3 或 gb46864"),
            };
            let rep = strata::smart::wipe_image_range(&d, &span()?, &path(&a, 4)?, pat, true, m)?;
            Ok(serde_json::to_value(rep)?)
        }
        "rescue-multi" => {
            use strata::rescue::{self, Action, ReadPriority, RescueOptions};
            let priority = match a.get(4).map(String::as_str).unwrap_or("seq") {
                "seq" => ReadPriority::Sequential,
                "rev" => ReadPriority::Reverse,
                "meta" => ReadPriority::MetadataFirst,
                "edge" => ReadPriority::EdgeFirst,
                _ => bail!("优先级应为 seq、rev、meta 或 edge"),
            };
            let opt = RescueOptions {
                priority,
                ..Default::default()
            };
            Ok(json!(rescue::run_advanced(
                &d,
                span()?,
                &path(&a, 3)?,
                Action::New,
                &opt,
                m
            )?))
        }
        "carve-verify" => {
            let state = strata::browse::restore_session(&path(&a, 2)?, &d, m)?;
            let mut r = d.source.open(m)?;
            let mut verified = 0usize;
            let mut failed = 0usize;
            let mut results = Vec::new();
            for h in &state.hits {
                let v = carve::verify_hit(&mut r, h, m)?;
                if v.ok {
                    verified += 1;
                } else {
                    failed += 1;
                }
                results.push(json!({
                    "start": h.start,
                    "len": h.len,
                    "ext": h.ext,
                    "ok": v.ok,
                    "integrity": v.integrity.label(),
                    "detected_ext": v.detected_ext,
                    "summary": v.summary
                }));
            }
            Ok(json!({
                "total": state.hits.len(),
                "verified": verified,
                "failed": failed,
                "stats": state.stats(),
                "results": results
            }))
        }
        "rescue-start" | "rescue-resume" | "rescue-retry" => {
            use strata::rescue::{self, Action};
            let stage = match cmd {
                "rescue-start" => Action::New,
                "rescue-resume" => Action::Continue,
                _ => Action::Retry,
            };
            Ok(json!(rescue::run(
                &d,
                span()?,
                &path(&a, 3)?,
                stage,
                stage == Action::Retry,
                m
            )?))
        }
        "ntfs-index" | "load-index" => {
            let zone = span()?;
            let p = path(&a, 3)?;
            let listing = if cmd == "ntfs-index" {
                let listing = strata::progress::scan_deep(&d, zone, 0, 0, false, None, false, m)?;
                listing.checkpoint.as_ref().context("缺少扫描进度")?.save(
                    &d,
                    &p,
                    &listing,
                    &Default::default(),
                )?;
                listing
            } else {
                strata::progress::Work::load(&p)?.restore(&d, zone, m)?
            };
            let hits = listing
                .rows
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    json!({"path":e.path,"size":e.size,"readable":e.readable(),"deleted":e.deleted,
                "selected":listing.checkpoint.as_ref().is_some_and(|p|p.marks.contains(&i))})
                })
                .collect::<Vec<_>>();
            Ok(
                json!({"entries":hits,"warnings":listing.warnings,"source":listing.source,"catalog_sha256":strata::progress::catalog_id(&listing.rows)}),
            )
        }
        "fs-check" => {
            let s = span()?;
            let mut r = d.source.open(m)?;
            let rep = layout::check_volume(
                &mut r,
                d.len,
                d.sector,
                s.start / u64::from(d.sector),
                s.len / u64::from(d.sector),
                |_, _| true,
            )?;
            Ok(json!({
                "fs": rep.fs,
                "healthy": rep.healthy,
                "summary": {
                    "critical": rep.summary.critical,
                    "warnings": rep.summary.warnings,
                    "info": rep.summary.info,
                    "files_checked": rep.summary.files_checked,
                    "directories_checked": rep.summary.directories_checked,
                    "orphan_clusters": rep.summary.orphan_clusters,
                    "cross_linked_clusters": rep.summary.cross_linked_clusters,
                    "bad_clusters": rep.summary.bad_clusters
                },
                "findings": rep.findings.iter().map(|f| json!({
                    "severity": format!("{:?}", f.severity),
                    "code": f.code,
                    "message": f.message,
                    "location": f.location,
                    "suggestion": f.suggestion
                })).collect::<Vec<_>>()
            }))
        }
        "resize-assess" => {
            let part = &d.areas[index()?.context("请选择分区")?];
            let target = quantity(&a[3])?;
            let mut r = d.source.open(m)?;
            let table = layout::read(&mut r, d.len, d.sector)?;
            let res = table.assess_resize(&mut r, part.number, target)?;
            Ok(json!({
                "partition": res.partition,
                "fs": res.fs,
                "current_sectors": res.current_sectors,
                "target_sectors": res.target_sectors,
                "min_sectors": res.min_sectors,
                "max_sectors": res.max_sectors,
                "feasible": res.feasible,
                "relocation_bytes": res.relocation_bytes,
                "warnings": res.warnings,
                "blockers": res.blockers.iter().map(|b| json!({
                    "code": b.code,
                    "detail": b.detail,
                    "blocking_sector": b.blocking_sector
                })).collect::<Vec<_>>()
            }))
        }
        "gpt-diagnose" => {
            let mut r = d.source.open(m)?;
            let diag = layout::diagnose_table(&mut r, d.len, d.sector)?;
            Ok(json!({
                "scheme": diag.scheme.to_string(),
                "primary_valid": diag.primary_valid,
                "backup_valid": diag.backup_valid,
                "backup_relocated": diag.backup_relocated,
                "conflict": diag.conflict,
                "protective_mbr_valid": diag.protective_mbr_valid,
                "usable_expandable_sectors": diag.usable_expandable_sectors,
                "can_auto_repair": diag.can_auto_repair,
                "issues": diag.issues,
                "recommendations": diag.recommendations
            }))
        }
        "convert-diagnose" => {
            let target = match a[2].to_ascii_uppercase().as_str() {
                "GPT" => layout::Scheme::Gpt,
                "MBR" => layout::Scheme::Mbr,
                _ => bail!("目标分区表必须为 GPT 或 MBR"),
            };
            let table = d.table.as_ref().context("分区表不可用")?;
            let diag = table.diagnose_convert(target);
            Ok(json!({
                "from": diag.from.to_string(),
                "to": diag.to.to_string(),
                "can_convert": diag.can_convert,
                "warnings": diag.warnings,
                "blockers": diag.blockers.iter().map(|b| json!({
                    "partition": b.partition,
                    "reason": b.reason,
                    "required_sectors": b.required_sectors,
                    "suggestion": b.suggestion
                })).collect::<Vec<_>>()
            }))
        }
        "probe" => {
            let start = if a.len() >= 3 { quantity(&a[2])? } else { 0 };
            let sectors = if a.len() >= 4 { quantity(&a[3])? } else { 0 };
            let step = if probe_deep {
                1
            } else {
                (1u64 << 20) / u64::from(d.sector)
            };
            let mut r = d.source.open(m)?;
            let an = layout::scan_analyzed(
                &mut r,
                d.len,
                d.sector,
                start,
                sectors,
                step,
                d.table.as_ref(),
                |_, _| true,
            )?;
            Ok(json!({
                "recommended_numbers": an.recommended_numbers,
                "conflicts": an.conflicts.iter().map(|c| json!({
                    "members": c.members,
                    "reason": c.reason
                })).collect::<Vec<_>>(),
                "candidates": an.candidates.iter().map(|c| json!({
                    "number": c.partition.number,
                    "fs": c.partition.fs,
                    "label": c.partition.label,
                    "start": c.partition.start,
                    "sectors": c.partition.sectors,
                    "confidence": format!("{:?}", c.confidence),
                    "score": c.score,
                    "recommended": c.recommended,
                    "matches_existing": c.matches_existing,
                    "overlaps_with": c.overlaps_with,
                    "evidence": c.evidence
                })).collect::<Vec<_>>()
            }))
        }
        "boot-check" => {
            let part = &d.areas[index()?.context("请选择分区")?];
            let mut r = d.source.open(m)?;
            let table = layout::read(&mut r, d.len, d.sector)?;
            let report = table.inspect_boot(&mut r, part.number)?;
            let gap = report.short_ntfs(part.bytes / u64::from(d.sector));
            Ok(
                json!({"fs":report.fs,"primary_lba":report.primary_lba,"backup_lba":report.backup_lba,
                "count":report.sectors,"primary_valid":report.primary_valid,"backup_valid":report.backup_valid,"identical":report.identical,
                "conflict":report.conflict,"ntfs_gap":gap,"issues":report.issues}),
            )
        }
        "hash" => {
            let r = span()?;
            Ok(json!({"len":r.len,"sha256":hash_range(&mut d.source.open(m)?,r.start,r.len,m)?}))
        }
        "verify" => {
            let (h, missing) = match &d.source {
                Source::Archive { .. } => (d.source.sdi(m)?.verify(m)?, 0),
                Source::Recovery { index, .. } => (
                    hash_range(&mut index.stream()?, 0, d.len, m)?,
                    index.status().missing,
                ),
                _ => bail!("verify 用于 SDI 或 SRS 内部校验，其他镜像请用 hash 或 compare"),
            };
            Ok(json!({"verified":true,"sha256":h,"len":d.len,"missing":missing}))
        }
        "convert" => {
            let out = path(&a, 3)?;
            media::convert(&d, &out, fmt(&a[2])?, m)?;
            Ok(inspect(&Media::image(&out, None, None, m)?))
        }
        "list" | "extract" | "html" | "recover" | "smart-list" | "smart-get" | "smart-export"
        | "tree-export" => {
            let l = if cmd.starts_with("smart-") {
                strata::smart_load::open(&d, span()?, 500000, m)?
            } else {
                Listing::scan_with_options(
                    &d,
                    span()?,
                    cmd != "tree-export",
                    false,
                    allow_overwritten,
                    500000,
                    m,
                )?
            };
            match cmd {
                "smart-export" | "tree-export" => export(l, &path(&a, 3)?, false),
                "extract" | "smart-get" => {
                    let i = a[3].parse::<usize>()?;
                    let item = l.rows.get(i).context("条目序号越界")?;
                    ensure!(!item.dir && item.readable(), "请选可读取的文件");
                    let out = path(&a, 4)?;
                    let n = item.export(&d, &out, m)?;
                    Ok(json!({"file":out,"bytes":n,"deleted":item.deleted,"warnings":l.warnings}))
                }
                "html" => Ok(json!({"entries":l.html(&d,&path(&a,3)?,m)?,"warnings":l.warnings})),
                "recover" => export(l, &path(&a, 3)?, true),
                _ => Ok(
                    json!({"source":l.source,"warnings":l.warnings,"entries":l.rows.iter().enumerate().map(|(i,r)|
                    json!({
                        "index":i,"path":r.path,"bytes":r.size,"deleted":r.deleted,"directory":r.dir,
                        "readable":r.readable(),"note":r.note,"modified":r.modified,
                        "recovery_level":r.recovery.level.label(),
                        "recovery_reason":r.recovery.reason,
                        "conflict_ratio":r.recovery.conflict_ratio,
                        "fragments":r.fragments
                    })
                ).collect::<Vec<_>>()}),
                ),
            }
        }
        "carve" => {
            let mut r = d.source.open(m)?;
            let mut state = carve::Session::new(
                &mut r,
                span()?,
                d.len,
                carve::Plan {
                    only: types,
                    ..Default::default()
                },
            )?;
            state.run(&mut r, d.len, m)?;
            save(&path(&a, 3)?, &serde_json::to_vec(&state)?)?;
            Ok(
                json!({"complete":state.complete(),"hits":state.hits.len(),"examined":state.candidates,"skipped":state.skipped}),
            )
        }
        "carve-export" => {
            let mut listing = Listing::hits(strata::browse::restore_session(&path(&a, 2)?, &d, m)?);
            let n = if titles {
                let ids = (0..listing.rows.len()).collect::<Vec<_>>();
                listing.propose_names(&d, &ids, m)?
            } else {
                0
            };
            let mut value = export(listing, &path(&a, 3)?, false)?;
            if titles {
                value["suggested_names"] = json!(n)
            }
            Ok(value)
        }
        "backup" => {
            settings.base = base.map(media::Stamp::capture).transpose()?;
            let (info, skipped) = strata::vault::create(&d, &span()?, &path(&a, 3)?, &settings, m)?;
            Ok(
                json!({"sha256":info.sha256,"bytes":info.len,"archive_bytes":info.saved,"inherited_blocks":info.inherited,
                "zero_blocks":info.zeros,"compressed_blocks":info.packed,"skipped_free_bytes":skipped,"verified":true}),
            )
        }
        "clone" => {
            let r = span()?;
            let mut reader = d.source.open(m)?;
            let o = scan::Options {
                sector: d.sector,
                ..Default::default()
            };
            let report = new_file(&path(&a, 3)?, |out| {
                scan::walk(&mut reader, r, Some(out), &o, m)
            })?;
            Ok(
                json!({"bytes":report.bytes,"unreadable_bytes":report.failed,"sha256":report.sha256,"verified":report.failed==0&&!report.sha256.is_empty()}),
            )
        }
        "compare" => {
            let other = Media::image(&path(&a, 2)?, None, None, m)?;
            ensure!(d.len == other.len, "两个逻辑磁盘长度不同");
            let report = scan::compare(
                &mut d.source.open(m)?,
                &mut other.source.open(m)?,
                d.range(None)?,
                m,
            )?;
            Ok(
                json!({"equal":report.failed==0,"differences_bytes":report.failed,"ranges":report.failures,"truncated":report.overflow}),
            )
        }
        "table-save" => Ok(json!({"regions":edit::table_backup(&d,&path(&a,2)?,true,m)?})),
        "patch" | "table-restore" | "label" | "import-dir" | "restore-to" | "merge" | "resize"
        | "extend" | "ntfs-align" | "gpt-repair" | "wipe-free" | "format" | "write-file"
        | "mkdir" | "rename-file" | "delete-file" => {
            let op = match cmd {
                "format" => {
                    let fs = match a[3].to_ascii_lowercase().as_str() {
                        "fat" => "FAT",
                        "fat12" => "FAT12",
                        "fat16" => "FAT16",
                        "fat32" => "FAT32",
                        "exfat" => "exFAT",
                        "ntfs" => "NTFS",
                        "ext2" => "ext2",
                        "ext3" => "ext3",
                        "ext4" => "ext4",
                        "btrfs" => "Btrfs",
                        "xfs" => "XFS",
                        "hfs+" | "hfsplus" => "HFS+",
                        "hfsx" => "HFSX",
                        _ => bail!("未知文件系统（支持 FAT/FAT12/FAT16/FAT32/exFAT/NTFS/ext2/ext3/ext4/Btrfs/XFS/HFS+/HFSX）"),
                    };
                    let label = if a[4] == "-" { String::new() } else { a[4].clone() };
                    Edit::Format(
                        d.areas[index()?.context("请选择一个分区")?].number,
                        fs.into(),
                        label,
                        0,
                    )
                }
                "write-file" => Edit::Import(
                    d.areas[index()?.context("请选择一个分区")?].number,
                    a[4].clone(),
                    media::Stamp::capture(path(&a, 3)?)?,
                ),
                "mkdir" => Edit::MkDir(
                    d.areas[index()?.context("请选择一个分区")?].number,
                    a[3].clone(),
                ),
                "rename-file" => Edit::RenameFile(
                    d.areas[index()?.context("请选择一个分区")?].number,
                    a[3].clone(),
                    a[4].clone(),
                ),
                "delete-file" => Edit::Delete(
                    d.areas[index()?.context("请选择一个分区")?].number,
                    a[3].clone(),
                ),
                "gpt-repair" => {
                    use layout::GptRepairMode;
                    let mode = match a[2].to_ascii_lowercase().as_str() {
                        "auto" => GptRepairMode::Auto,
                        "primary" => GptRepairMode::FromPrimary { expand_usable: false },
                        "primary-expand" => GptRepairMode::FromPrimary { expand_usable: true },
                        "backup" => GptRepairMode::FromBackup,
                        "pmbr" => GptRepairMode::FixProtectiveMbrOnly,
                        _ => bail!("修复模式应为 auto、primary、primary-expand、backup 或 pmbr"),
                    };
                    Edit::RepairGpt(mode)
                }
                "wipe-free" => {
                    use edit::WipeMode;
                    let mode = match a[3].to_ascii_lowercase().as_str() {
                        "zero" => WipeMode::Zero,
                        "ones" => WipeMode::Ones,
                        "random" => WipeMode::PseudoRandom,
                        "dod3" => WipeMode::Dod3Pass,
                        "gb46864" => WipeMode::Gb46864Ref,
                        _ => bail!("擦除模式应为 zero、ones、random、dod3 或 gb46864"),
                    };
                    Edit::ClearFreeWith(d.areas[index()?.context("请选择分区")?].number, mode)
                }
                "ntfs-align" => Edit::AlignBackup(d.areas[index()?.context("请选择分区")?].number),
                "restore-to" => Edit::RestoreImage(
                    span()?,
                    media::Stamp::capture(path(&a, 3)?)?,
                    base.map(media::Stamp::capture).transpose()?,
                ),
                "import-dir" => Edit::ImportTree(
                    d.areas[index()?.context("请选择一个分区")?].number,
                    std::sync::Arc::new(strata::folder::Tree::collect(&path(&a, 3)?, &a[4], m)?),
                ),
                "patch" => Edit::Patch(quantity(&a[2])?, decode_hex(&a[3])?),
                "extend" => {
                    use strata::redistribute::{Donor, Plan};
                    let n = d.areas[index()?.context("请指定目标分区")?].number;
                    let donor = if let Some(start) = a[3].strip_prefix("gap@") {
                        Donor::Free(quantity(start)?)
                    } else {
                        Donor::Volume(a[3].parse()?)
                    };
                    let sectors = quantity(&a[4])?
                        .checked_mul((1 << 20) / d.sector as u64)
                        .context("扩容数值溢出")?;
                    Edit::Extend(Plan::create(
                        d.table.as_ref().context("分区表不可用")?,
                        n,
                        donor,
                        sectors,
                    )?)
                }
                "resize" => Edit::Resize(
                    d.areas[index()?.context("请选择分区")?].number,
                    quantity(&a[3])?,
                ),
                "merge" => Edit::Merge(
                    d.areas[index()?.context("请选择左分区")?].number,
                    a[3].parse()?,
                    a[4].clone(),
                ),
                "label" => Edit::Label(
                    d.areas[index()?.context("请选择一个分区")?].number,
                    a[3].clone(),
                ),
                _ => Edit::RestoreTable(path(&a, 2)?, true),
            };
            let out = path(&a, expected - 1)?;
            edit::apply(&d, &out, &[op], m)?;
            Ok(inspect(&Media::image(&out, Some(d.sector), None, m)?))
        }
        _ => unreachable!(),
    }
}
fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.len() == 1 && matches!(args[0].as_str(), "--version" | "-V" | "version") {
        println!(
            "{}",
            json!({"name":"Strata","version":env!("CARGO_PKG_VERSION")})
        );
        return;
    }
    if args.is_empty() || matches!(args[0].as_str(), "help" | "-h" | "--help") {
        println!("{HELP}");
        return;
    }
    match run(args) {
        Ok(v) => {
            let code = if v["equal"] == false
                || v["failed"].as_u64().unwrap_or(0) > 0
                || v["missing"].as_u64().unwrap_or(0) > 0
                || v["complete"] == false
            {
                3
            } else {
                0
            };
            let mut out = io::stdout().lock();
            if serde_json::to_writer_pretty(&mut out, &v).is_err() || writeln!(out).is_err() {
                std::process::exit(1)
            }
            if code != 0 {
                std::process::exit(code)
            }
        }
        Err(e) => {
            eprintln!("盘序 • {e:#}");
            std::process::exit(2)
        }
    }
}
