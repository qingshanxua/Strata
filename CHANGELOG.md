# 更新日志 / Changelog

本文档记录 **盘序 Strata** 的版本演进与核心引擎升级。盘序为原生 Rust 独立实现的磁盘管理、多文件系统解析、虚拟磁盘与数据恢复工作台，坚持零广告、零登录、零内置购买，所有破坏性变更默认仅输出至独立工作副本。

---

## [0.4.0] - 2026-12-27

### 新增核心能力 / Highlights
- **ext2/3/4 离线文件写入与无损调整大小（`layout/src/{extwrite,extresize}.rs`）**：
  - 新增 ext2/3/4 镜像内目录创建、文件写入、重命名与删除能力，并校验块组描述符、位图与 inode 校验和。
  - 新增 ext2/3/4 离线无损扩容与收缩（含尾部数据块安全搬移与块组裁剪），并通过 `e2fsck -f -n` 与逐文件 SHA-256 交叉核验。
- **XFS v5 与 HFS+/HFSX 格式化引擎（`layout/src/{xfsfmt,hfsfmt}.rs`）**：
  - 支持在 512 B 与 4Kn 镜像上创建标准 XFS v5（含 CRC32C 校验与 AG 结构）及 HFS+/HFSX 卷，分别经 `xfs_repair -n` 与 `fsck.hfsplus -n` 独立校验。
- **现代文件系统历史快照与已删文件恢复增强（`volumes/src/{btrfs,apfs,xfs,hfs,refs}.rs`）**：
  - 新增 Btrfs 备份根（`backup_roots`）与未覆写叶节点扫描恢复已删文件与内联文件。
  - 新增 APFS 历史检查点（historical checkpoint）扫描恢复已删文件（未加密卷）。
  - 深化 XFS、HFS+ 与 ReFS 目录及已用块解析健壮性。
- **UI 与 CLI 同步升级（`src/ui/*`, `src/bin/strata-cli.rs`）**：
  - 更新分区管理、格式化选项、文件浏览与调整大小面板，同步适配 ext2/3/4 写入/扩缩与 XFS/HFS+ 格式化工作流。
  - 补充 `layout/tests/v040.rs` 与 `volumes/tests/deleted_modern_fs.rs` 专项自动化回归测试套件。

---

## [0.3.0] - 2026-12-27

### 一、数据恢复引擎全面升级（`volumes`、`src/carve*`、`src/progress.rs`、`src/smart_load.rs`）
- **结构化恢复可信度与覆盖风险评估**：新增 `RecoveryLevel`（`Active / Good / PartialOverwrite / HighRisk / MetadataOnly / Unknown`）、`RecoveryHealth` 与 `RecoverySummary`。
- **NTFS / FAT / exFAT / ext2·3·4 深度恢复**：支持 NTFS 多段 Data Runs、`0x20` Attribute List、版本化目录重建与 `$Bitmap` 冲突统计；FAT 已删 LFN 校验和切片与短名 `0xE5` 首字节数学反推；exFAT 位图分级；ext2/3/4 目录间隙与已删目录重建及备份超级块智能加载。
- **109 种文件签名雕刻库（7 大分类）**：覆盖常见图片/相机 RAW（9 种）、文档/数据库/邮件、工程 CAD/3D、压缩与磁盘镜像、音视频/电子书/字体，支持结构完整性预验 `verify_hit()`、多路去重合并与内容建议命名。
- **进度校验**：`.scan` 新增 SHA-256 防篡改校验，`.nscan` 严守不落盘明文路径与内容。

### 二、分区引擎与只读文件系统一致性体检（`layout`、`src/{edit,redistribute,space}.rs`）
- 新增 `Disk::assess_resize()` 调整前可行性评估与整数 GB 对齐辅助。
- 实现 FAT16/32、exFAT 与 NTFS 尾部安全搬移收缩、GPT 主备表深度诊断与 4 种修复模式、MBR↔GPT 转换差额诊断、丢失分区证据评分与 DP 最优推荐。
- 新增 `layout/src/fsck.rs` 只读一致性体检引擎（覆盖 FAT12/16/32、exFAT、NTFS、ext2/3/4）及变更队列 Undo/Redo 与提交前 Diff 预览。

### 三、多文件系统兼容、坏盘抢救与虚拟化（`volumes`、`vdisk`、`src/{rescue,vault,history,smart,pools}.rs`）
- 新增 Btrfs、XFS、HFS+/HFSX 真实已用块（`used_blocks`）识别（共 8 组 FS 支持按已用块备份/克隆/空闲区清零），并支持 Btrfs 子卷快照/xattr、XFS xattr、HFS+ NFC/硬链接、APFS 历史快照与 ReFS 备检查点回退。
- 新增四阶段自适应坏盘抢救引擎与可交互坏块热力图、最多 32 代 SDI 增量备份链与展平、BitLocker `-FVE-FS-` 元数据块只读健康校验（绝不接触用户密钥）、ext2/3/4 只读时间点采集与 GC、跨容量 GPT 智能克隆及多遍静态镜像覆写擦除。
- `vdisk` 支持 6 种虚拟磁盘（VHD/VHDX/VDI/VMDK/QCOW2/Parallels）快照检查与差分链 UUID 拓扑展平、RAID 0/1/5（含单缺盘降级）/6/10 跨级别自动识别、LVM2 与多列条带 Storage Spaces 合成样本只读组装。

### 四、桌面 UI 与 CLI
- Windows 11 Fluent Design 浅/深双主题与简繁中文专业术语切换、交互式磁盘拓扑图与 11 项右键菜单、拖拽分区标尺、右侧快速详情抽屉（支持图片/PDF/Office/相机 RAW/SQLite/TAR/视频预览）、内置可检索开源许可页；`strata-cli` 提供全套 UTF-8 JSON 命令行接口。

---

## [0.2.0] - 2026-12-26
- 首个可运行的原生 Windows x64 纯 Rust 离线磁盘与数据恢复工作台版本。
