# layout 分区与卷引擎

这是 Strata 使用的 Rust 库。它只接受调用者提供的可定位字节流，库的生产代码没有设备路径、网络访问、广告、提权、驱动安装或开机任务。只读检查使用 `Read + Seek`。写操作额外要求 `Write`，文件操作要求 `Send`。

## 使用约定

- Disk.size 的单位是字节。分区 start、sectors、first_usable 和 last_usable 使用磁盘的逻辑扇区，结束 LBA 包含在内。GPT 分区类型为 GUID，MBR 类型为两位十六进制字符串。请按 number 选择分区，不要将数组下标当作分区号。
- 读操作只检查磁盘布局和卷头。未发现表时会尝试读取起始为零的单卷镜像。只有一份 GPT 有效时使用已验证的副本。两份内容冲突、循环 EBR、混合 MBR/GPT、含未知扩展字段的 GPT 等情形保留只读。
- 所有写操作都要求调用方事先创建完整、独立、可丢弃的镜像副本。先对副本完成数据移动、文件系统变更、分区表保存，再刷新文件并重新打开校验，全部成功后才发布。执行中断、取消、校验不符或磁盘写满时丢弃该副本。库没有事务回滚。
- 分区表操作 `add`、`remove`、`convert`、`quick`、`recover` 只改内存。移动、调整容量、格式化会改变数据区及内存副本。最后调用 `save` 将表写入副本。写入后重新 `read`，保留 issues 并检查 primary_valid 和 backup_valid。
- 直接改 start 或 sectors 只会改变分区表字段。需要移动内容或调整文件系统时请使用 `move_partition` 或 `resize`。转换表类型只完成数据结构转换，启动代码、系统引导配置和固件启动项由上层单独处理。
- 回调返回 false 会取消操作。分区搜索的进度单位为扇区，文件导入为字节。格式化、移动和调整容量的阶段进度按卷字节数归一化。执行时间不会与百分比完全成比例。

## 支持范围

| 功能 | 实现与边界 |
| --- | --- |
| 布局 | MBR 主分区、扩展链和 GPT。处理 512、1024、2048、4096 字节逻辑扇区。分区数上限 4096，单份 GPT 条目区上限 8 MiB。解析前检查 LBA、数组大小、校验和和 EBR 循环。 |
| 备份 | STRAPT01 是本项目的独立备份格式。保存 MBR、EBR 或主备 GPT，可附加每个分区的首个逻辑扇区。记录清单按表结构复算，整体 CRC32 仅用于发现偶发损坏。还原要求镜像大小及逻辑扇区完全相同。与第三方私有备份格式不互通。 |
| 分区管理 | 1 MiB 对齐均分、主分区与逻辑分区、类型及标志、分区 GUID、磁盘 ID、GPT 标签、活动或隐藏属性、MBR 与 GPT 已知类型映射。GPT 名称等 MBR 无对应字段的信息不随转为 MBR 保留。 |
| 搜索 | 通过卷头、簇几何和超级块定位 FAT、exFAT、NTFS、ext、Btrfs 等候选卷。全盘步长为 1，快速模式可用 1 MiB 对应的扇区数。候选位置可重叠，证据不足时需要预览和人工选择。搜索不会自动写表、修补卷头或证明文件完整。 |
| 移动 | 支持重叠区的双向分块复制。FAT、exFAT、NTFS 同步卷起始位置及相应备份。保留旧位置残余数据。BitLocker、LUKS、LVM2 等容器仅作识别。NTFS 和 exFAT 额外执行完整性检查。 |
| FAT 容量 | 保留 FAT12、FAT16 或 FAT32 的原有类型和簇大小。扩容时可扩大 FAT 表并整体移动数据区。缩容前检查待截断簇，遇到占用、坏簇或跨越格式界线会停止。 |
| exFAT 容量 | 支持干净的单 FAT 卷。要求两组引导区通过校验且分配位图连续，目录项位于根目录首簇前 64 KiB 内。可扩大 FAT、移动簇堆和分配位图，缩小时保留用户文件的原簇号。 |
| NTFS 容量 | 暂限 512 字节逻辑扇区。移动和调整前后检查引导镜像、休眠、日志和元数据一致性。可重建 `$Bitmap` 和全稀疏 `$BadClus:$Bad`，缩容时可搬移单段的 `$MFTMirr` 和已完整初始化的连续 `$LogFile`。具备兼容记录的普通非驻留数据流，可以从卷尾搬入前方空闲区并逐字节校验。存在不支持的尾部元数据、坏簇、日志未提交或映射过于复杂时停止。 |
| 校验预算 | exFAT 和 NTFS 调整容量最多处理 128 MiB 簇位图。NTFS 整卷校验还限制文件记录数在 2,097,152 以内。移动和调整均不保证操作系统可从结果启动。 |
| 格式化 | FAT12/16/32、exFAT、NTFS、ext2/3/4、Btrfs。FAT 可自动选型，FAT、exFAT、NTFS 可指定分配单元。NTFS 格式化限 512 字节逻辑扇区。ext 和 Btrfs 在写入元数据前初始化整个分区，耗时随容量增加。 |
| 文件更新 | FAT、exFAT、NTFS 可创建目录、流式导入新文件、改名及删除文件或空目录。拒绝覆盖同名文件和递归删除。FAT 文件大小受 32 位字段限制，FAT 目录仅同级改名。支持 FAT、exFAT、NTFS、ext 系列卷标修改。 |
| 卷序列号 | `volume_serial` 和 `set_serial` 读取或替换 FAT12/16/32、exFAT 的 32 位卷序列号及 NTFS 的完整 64 位卷序列号。写入前核对位置、卷类型和引导备份，exFAT 重算两套引导校验和，完成后回读。此字段与磁盘 ID 及 GPT 分区 GUID 分开。 |
| 合并 | FAT12/16/32、exFAT 普通数据分区支持同类及跨类合并。左侧保留文件系统、卷标与目录，扩展到右侧末端。右侧目录树存入左侧根目录下的新文件夹。保留空目录、空文件、文件内容、只读、隐藏、系统、存档属性和目标格式可表示的时间。 |
| 引导冗余 | `inspect_boot` 比较 FAT32 的引导扇区、FSInfo 和后续扇区，每侧共 3 扇区。exFAT 每侧检查 12 扇区和校验和。NTFS 检查首尾引导扇区和文件表位置。仅单侧通过且布局无冲突时，`repair_boot` 从有效一侧恢复损坏一侧并再次读取。 |
| 数据保护 | 写操作受分区边界约束。文件系统损坏、卷未正常卸载或扫描出现读错误时，优先使用只读恢复流程。底层库有各自的检查范围，任何测试都不构成真实硬盘可无损修改的保证。 |

## 合并操作约定

两个相邻 NTFS 卷合并时，限 512 字节逻辑扇区和兼容的根目录权限。要求右侧文件与目录可在目标卷中继承同一描述符。拒绝多硬链接、重解析点、附加流和特殊属性。结果保留普通文件、空目录与四个 NTFS 时间值。对系统卷或复杂权限树，请先做扇区备份。

- `disk.merge(&mut image, left, right, "归档", progress)` 在内存中暂存右侧的全部文件，默认上限为 128 MiB。更大卷请传入 `disk.merge_with_scratch(&mut image, left, right, "归档", &mut scratch, progress)`。临时流须独立、可定位、可读写且初始长度为零。它包含右侧的文件明文，无论成功、失败或取消，均由调用方负责销毁。
- 两边都应是普通数据分区，按起始位置从左至右选择。允许最多 1 MiB 的空白间隔，可包含右侧逻辑分区的 EBR。活动、固件、保留或只读分区、重叠布局、占用的间隔、重复目录名及 FAT 短文件名冲突都会导致停止。左侧是 FAT 时，扩大后须仍符合原 FAT 位数的簇数限制。
- 合并前遍历两侧目录、核对分配状态、记录每个文件的长度和 CRC32，再暂存右侧数据。合并后重新遍历，左侧核对路径、长度和 CRC32，右侧还与暂存内容逐字节比较。校验通过后仍需保存新分区表。此流程不迁移已删除文件或原有空闲区内容。
- 合并后的总路径数最多 65,536，路径文本合计最多 16 MiB，单条路径深度最多 128。文件系统大小写规则冲突或编码有歧义时停止。FAT 短别名由写入器重新生成，FAT 修改时间只有 2 秒粒度，访问时间只保留日期。任何出错结果都要丢弃整份镜像副本。

## 引导区恢复约定

- `disk.inspect_boot(&mut image, number)` 以分区逻辑范围为界，返回两边的绝对 LBA、每侧扇区数、有效性、逐字节一致性、冲突及诊断。主引导已丢失时仍可按分区表中的编号检查。原始单卷镜像若边界不明，请先通过卷搜索确认位置。
- `report.repairable()` 为真时才可在副本上调用 `disk.repair_boot(&mut image, number)`。写入前再次执行结构检查。两边均有效但内容不同、两边均损坏、独立位置证据有歧义、介质读取失败都会停止。FAT32 的 FSInfo 计数及 exFAT 的状态位可能只在主区更新，单纯出现这类差异同样不会自动选边。
- FAT32 默认备份位于卷内第 6 号扇区，支持 FSInfo 在第 1 号扇区的连续 3 扇区布局。检查 BPB、根目录分配状态和分配表头。单 FAT 的 exFAT 1.0 检查扩展引导签名、簇堆和根目录。NTFS 检查末尾 64 KiB 中与长度字段相符的备用引导扇区，要求文件表及其镜像的首记录均可识别。此流程不重建 MBR 启动程序、BCD、EFI 文件或受损文件表。

## 规范与实现说明

本库采用纯 Rust 独立实现分区表管理、卷格式化、无损调整大小、主备引导检查与一致性体检。均分规则、校验上限、备份容器与安全副本写入策略均由本项目自行设计。

布局与文件系统依据 [UEFI 2.11 第 5 章](https://uefi.org/specs/UEFI/2.11/05_GUID_Partition_Table_Format.html)、[Microsoft FAT 1.03](https://www.pcjs.org/documents/papers/microsoft/MS_FAT_OVERVIEW_103-2000-12-06.pdf)、[Microsoft exFAT 规范](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification)、[NTFS 文件表](https://learn.microsoft.com/en-us/windows/win32/devnotes/master-file-table)、[NTFS 属性记录头](https://learn.microsoft.com/en-us/windows/win32/devnotes/attribute-record-header)、[Linux ext 超级块](https://www.kernel.org/doc/html/latest/filesystems/ext4/super.html)。

Rust 依赖版本由 Cargo.lock 固定。[ferrosys](https://github.com/gregordinary/ferrosys) 负责多种文件系统格式化和独立读取，[fatfs](https://github.com/rafalh/rust-fatfs) 处理 FAT 目录操作，[rust-fs-exfat](https://github.com/antimatter-studios/rust-fs-exfat) 和 [rust-fs-ntfs](https://github.com/antimatter-studios/rust-fs-ntfs) 负责相应卷的文件写入及结构检查。布局序列化、备份容器、分区识别、定位搜索、容量调整与新建 FAT 目录的兼容处理在本库实现。

引导区的补充参考包括 [Microsoft FAT 规范第 3.6 和第 5 节](https://jyywiki.cn/pages/OS/manuals/MSFAT-spec.pdf#page=15)、[Microsoft exFAT 主备引导区](https://learn.microsoft.com/en-us/windows/win32/fileio/exfat-specification) 和 [NTFS 引导及文件表恢复说明](https://www.cgsecurity.org/wiki/Advanced_NTFS_Boot_and_MFT_Repair)。

## 离线复核

在此子目录运行 `cargo test`、`cargo clippy --all-targets -- -D warnings` 和 `cargo fmt --check`。互操作测试另需工作目录和独立的磁盘格式检查工具。示例只创建新目录和新文件。

```sh
cargo run --example interoperability -- ./fixtures
bash examples/verify.sh ./fixtures
```

验证脚本读取生成的镜像文件。需要 sgdisk、fdisk、sfdisk、blkid、fsck.fat、mtools、fsck.exfat、ntfs-3g 工具、e2fsck、btrfs-progs。Windows 下可使用 WSL 运行该脚本。脚本无需挂载任何卷。不要把真实设备或已有业务目录传给这些样例。

反向复核使用 Linux 的 mkntfs 和 mkfs.exfat 创建基础卷，再由 Rust 对新副本逐次调整容量。最后用 [ntfsresize 只读检查模式](https://manpages.debian.org/bookworm/ntfs-3g/ntfsresize.8.en.html)、ntfsfix、ntfscat 和 fsck.exfat 在每个容量点复核，并比较 NTFS 测试文件的内容。元数据角色可参见 [Microsoft NTFS 系统文件](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/b04c3bd0-79dc-4e58-b8ed-74f19fc2ea0a)。

```sh
bash examples/verify_resize.sh prepare ./independent
cargo run --example resize -- ./independent/ntfs-linux.img ./independent/nt
cargo run --example resize -- ./independent/exfat-linux.img ./independent/ex
bash examples/verify_resize.sh verify ./independent
```

合并示例另需 Sleuth Kit 的 fls 和 icat、Python 3，用于从生成的文件系统独立列出目录、读取文件并与期望内容比较。引导区示例先使用三套外部格式化器生成普通文件。Rust 在内存副本中清除一侧，恢复后再导出新文件。复核脚本逐字节对比整卷。

```sh
cargo run --example merge -- ./joined
bash examples/verify_merge.sh ./joined
bash examples/verify_boot.sh prepare ./boot
cargo run --example boot -- ./boot
bash examples/verify_boot.sh verify ./boot
```

## 本次复核

在 Windows x86_64 GNU、Rust 1.100.1 上使用锁定依赖运行。所有样本均为临时普通文件或内存字节流，独立工具在 WSL Ubuntu 中执行。

| 项目 | 结果 |
| --- | --- |
| Rust 测试 | 30 项通过，包括 3 项损坏输入与边界、7 项分区表与移动、11 项格式化与卷操作、5 项合并、4 项引导区检查与恢复。覆盖双 GPT 的头和数组 CRC、异常大小、循环 EBR、备份篡改、中文文件名、重叠移动、取消、损坏的引导镜像及占用卷尾。 |
| 格式和静态检查 | `cargo fmt --check`、`cargo clippy --locked --all-targets -- -D warnings` 通过。 |
| 分区表互操作 | sgdisk 校验 9 份 512 字节扇区的 GPT。fdisk 按 4096 字节逻辑扇区读取另外 2 份 GPT，起点和容量吻合。sfdisk 检查包含 7 个数据分区的 MBR 与扩展链。 |
| 文件系统互操作 | 11 份卷全部被 blkid 识别。fsck.fat、fsck.exfat、ntfsfix、e2fsck、btrfs check 分别完成对应格式的只读检查。mtype 和 ntfscat 读到了改名后的测试文件。 |
| 反向复核 | mkntfs 与 mkfs.exfat 独立生成 64 MiB 基准卷。两个卷分别连续调整到 160、40、16、32 MiB，8 个结果均通过各自的只读检查。四份 NTFS 结果里的测试文件与原内容逐字节一致。另有一份从 64 MiB 缩到 20 MiB 的 NTFS 样本，两个普通文件原本位于截断点以外，搬移后四份文件均通过独立提取和比对。另用 Rust 独立读取器复核 exFAT 两种扇区大小的卷在调整后仍保留全部 128,321 字节。 |
| 卷序列号 | blkid 读回 FAT12/16/32、exFAT 的 `2468-ACE1` 和 NTFS 的 `13579BDF2468ACE1`。另验 32 位越界输入在写入前中止。 |
| 合并 | Rust 覆盖 FAT12、FAT16、FAT32、exFAT 的同类合并以及两个方向的 FAT16/exFAT 合并。另验同名冲突、空目录、空文件、取消、暂存流占用、中文路径、只读/系统/隐藏属性和日期。四份独立样本的检查脚本用 Sleuth Kit 4.12.1 读取同名文本、嵌套空目录和 2,097,275 字节文件，均与预期一致。第五份 NTFS 合并样本还通过 ntfsfix -n、ntfsresize --info --no-action 和 ntfscat 比对。 |
| 引导区 | mkfs.fat、mkfs.exfat、mkntfs 各生成一份 64 MiB 原始镜像。分别模拟主区和备区全丢失，6 个恢复结果与各自原卷逐字节相同，SHA-256 也分别吻合，文件系统检查通过。另验双边损坏、两个有效副本互相矛盾及读取失败时停止写入。 |

这些结果覆盖受控样本。真实系统盘启动、异常断电、存在物理坏道的设备和多设备 Btrfs 阵列均未测试。Linux 样本属于数据卷，创建工具会提示缺少可启动设备几何参数。

