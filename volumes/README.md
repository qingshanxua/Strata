# 盘序 · 只读卷浏览与文件恢复

`volumes` 从可定位的字节流读取分区，扫描目录、查看文件布局、预览、导出和计算已分配区段。主程序负责选择输入和新建输出。运行库使用 Rust，直接依赖 `encoding_rs` 解析 FAT 中文短文件名及 `ferrosys` 读取 Btrfs 和 APFS。Linux 工具和 Python 只用于独立镜像测试。

## 可用范围

| 文件系统 | 目录与读取 | 删除记录和限制 |
| --- | --- | --- |
| FAT12、FAT16、FAT32 | 固定根目录、簇链、长文件名、GBK 或 CP437 短名、活动 FAT 和镜像一致性提示 | 查找删除目录槽。首字节丢失的短名用下划线表示。簇链释放后按连续空闲簇推测，碎片文件有混入旧内容的风险 |
| exFAT | 文件目录集、UTF-16 名称、连续簇与 FAT 簇链、有效数据长度、主备引导区检查 | 读取非活动目录项并核对分配位图。缺少位图或候选簇已被占用时保留记录，停止导出 |
| NTFS | MFT、镜像首记录回退、更新序列校验、数据段、硬链接名称、命名流、常驻数据、稀疏文件、标准 LZNT1 压缩单元 | 识别已释放记录。常规扫描对非常驻删除文件核对分配位图。EFS、WOF 等重解析点只列元数据。扩展属性缺失或映射冲突会限制读取 |
| ext2、ext3、ext4 | 块组、直接及一至三级间接块、区段树、稀疏文件、内联数据、符号链接内容、可用时的超级块与 inode 校验 | 查找目录项间隙及孤立删除 inode。文件和 inode 位图显示已复用、区段清空或原长度缺失时保留记录，停止导出。未回放日志的卷可能只有部分更新 |
| XFS v4、v5 | 分配组、短目录、单块与多块目录、inode 区段及 B+ 树、符号链接文本、v5 元数据 CRC32C | 仅读取现存目录项。未回放日志，实时设备上的文件只列元数据 |
| HFS+、HFSX | UTF-16BE 名称、目录及扩展区段 B 树、资源分支、HFS 外层嵌套分区 | 仅读取当前目录。未回放日志，部分系统压缩文件和目录硬链接只列元数据。扩展区段索引本身需位于前八段内 |
| Btrfs | 单设备卷，从顶层子卷 ID 5 浏览当前可达的子卷和快照。按需校验和读取数据 | 未搜索历史根、删除项或多设备布局。保留严格校验，未回放活动日志 |
| APFS | 浏览当前检查点中可访问的未加密卷。容器存在多个卷时按卷槽位分组 | 未展开历史快照、删除项或任意扩展属性。启用加密或处于加密迁移状态的卷仅列出卷头信息 |
| ReFS | 实验性读取 3.4、3.7、3.14 的目录与普通主数据流。检查卷头、主备超级块、检查点、容器表及对象页。识别已验证的内联与区段记录布局 | 仅验证 64 MiB 容器、4 KiB 或 64 KiB 簇的测试布局。未支持删除记录、存储空间拼装、任意属性树、命名流、加密、完整性流、压缩、稀疏和重解析数据。部分对象仅显示元数据 |
| ISO 9660、Joliet | 逻辑扇区、UTF-16BE 名称、连续或多段文件 | 未处理原始 CD 音轨、交错文件或 Rock Ridge 语义 |
| UDF | 物理分区映射、普通和扩展文件记录、内联数据及区段、目录项校验、备用锚点 | 仅列出还能读到的删除名称。未支持虚拟分区、可替换分区和元数据分区映射。混合光盘优先读取 UDF，打开失败时可回退至 ISO 目录 |

时间字段按介质保存方式显示。NTFS、ReFS、ext、XFS、HFS+、Btrfs 和 APFS 以 UTC 表示，FAT 系列用磁盘保存的本地日期时间，UDF 显示有效时区偏移。创建、访问、修改时间、短文件名或属性缺失时对应字段留空。FAT 访问时间精确到日期。Windows 文件属性采用字母简写，POSIX 权限显示符号及八进制形式。目录名是展示路径，多个删除候选可能同名。导出由调用方按每级 `safe_filename` 清理名称，并使用新目标和排重策略。

## 调用示例

```rust
use std::{fs::File, io, sync::atomic::AtomicBool};
use volumes::{scan, preview, export, ScanOptions};

fn copy_first_readable(image: &str, new_file: &str) -> io::Result<()> {
    let mut r = File::open(image)?;
    let len = r.metadata()?.len();
    let cancel = AtomicBool::new(false);
    let options = ScanOptions { include_deleted: true, ..Default::default() };
    let c = scan(&mut r, 0, len, &options, &cancel)?;
    if let Some(e) = c.entries.iter().find(|e| e.readable()) {
        let _prefix = preview(&mut r, e, 4096, &cancel)?;
        let mut output = File::create_new(new_file)?;
        export(&mut r, e, &mut output, &cancel)?;
    }
    Ok(())
}
```

- 所有分区起点和长度均为字节。查询及导出要传入同一份未改变的源。文件数据和元数据偏移均相对于整个输入。常驻内容以及压缩、稀疏起点可能没有直接可用的绝对地址。
- `scan_with_progress` 的回调可读取目录条数、元数据读取量、已扫描和总记录数。达到资源上限、遇到损坏记录时检查 `Catalog.truncated` 与 `warnings`。默认最多返回 10 万条记录，目录深度 128，元数据读取上限 2 GiB，MFT 或孤立 inode 扫描上限 200 万条。
- `read_range` 支持按文件逻辑位置分段预览，单次最多 64 MiB。`export_with_progress` 分块写出并报告完成字节数与总量。取消时返回 `Interrupted`。发生取消或写入错误时，调用方应清理未提交的临时输出。
- `Entry::fragments` 返回已掌握的文件底层区段。Btrfs 与 APFS 文件按事务身份及 inode 重新定位，暂不展示物理区段。最后一个簇可以比有效文件数据长，NTFS 压缩区段和稀疏区段也不适合直接拼成文件。提取内容始终使用 `preview`、`read_range` 或 `export`。
- `Catalog::fat_file_ranges` 仅适用于刚取得的、完整且无警告的 FAT 目录，检查与其他文件、目录及根目录的区段是否重叠。它只返回范围。调用方决定如何使用这些范围。

## 扫描残留 FILE 记录

`scan_ntfs_remnants` 用于分区引导区受损、误格式化或当前 MFT 未涵盖旧记录的场景。它以选中分区起点为基准，每 512 字节检查一次 FILE 签名，并校验记录大小、更新序列和属性边界。只有物理连续、结构仍可解析的记录才可能列出。参数 `cluster_size` 与 `record_size` 均为字节，填 0 启用自动判断。

簇大小优先取自主引导扇区，再检查卷末备用引导扇区，最后尝试用残留 MFT 的自身位置和数据段推测。缺少足够依据时只允许导出常驻文件。若重新格式化前后的几何参数不同，应提供原始簇大小，并确认分区起点。扫描可能包含正常文件、历史副本、重复条目或已被其他文件覆盖的内容。删除标记仅反映这条记录最后保留下来的状态。凭记录找到的大小或名称不足以证明内容完好。

## 已分配块计划

`allocation` 和 `allocation_with_progress` 返回 `ranges`，每项为输入的绝对字节起点与长度。将一段分区镜像复制到从零开始的新文件时，输出位置为 `源绝对位置 - 分区起点`。先创建与原区域等长、空白处为零的新文件。计划含保留区、卷尾和分区末尾未纳入文件系统的字节。已用和空闲统计分别表示计划保留和可跳过的字节量。

- FAT 检查镜像表和根目录。exFAT 校验主备引导区并保留根目录、分配位图和大写表。
- NTFS 读取卷分配位图，核对 MFT 及系统元数据所在区域，保留备用引导扇区。
- ext 检查块组描述符、分配位图和空闲计数。对未初始化位图的块组，按全部已校验描述符推导备份及跨组元数据，计数相符才跳过空闲空间。缺少足够依据时完整保留该组。
- XFS、HFS+、HFSX、APFS、Btrfs、ReFS、UDF 和 ISO 当前完整保留整个输入区间并给出提示。此时统计的可跳过字节为零，卷自身仍可能有空闲空间。
- 遇到分配信息冲突时返回错误。该计划依赖文件系统自身的分配记录，无法证明损坏的位图未遗漏某个普通文件。恢复删除内容或保全镜像时需逐扇区复制，避免跳过空闲簇。

## 复现测试

普通测试可在该 crate 目录运行 `cargo test`。独立工具测试在 Linux 或 WSL 生成全新普通文件，无需挂载设备或安装到被测卷。已用工具包括 dosfstools、mtools、e2fsprogs、exfatprogs、ntfs-3g 及其 libntfs-3g.so.89、genisoimage、xfsprogs、btrfs-progs、xorriso、7-Zip、apfsprogs、udftools、udfclient 和 Python 3。测试目录及克隆目标必须尚未存在。建议为常规镜像预留 9 GiB，完整生成 ReFS 样例再预留 12 GiB。

ReFS 外部测试另用 [linux-refs v2.0.0-beta3](https://github.com/nvaert1986/linux-refs/tree/v2.0.0-beta3) 用户态工具。将工具源代码单独解到测试目录，在 `userspace` 子目录通过 `make -j1 CFLAGS=-O0 VERSION=2.0.0-beta3 REFS_NO_EFS=1 build/mkfs.refs build/refs-wstep build/refs-info build/refs-ls build/refs-extract` 编译后，将该 `build` 目录加入测试终端的 PATH。无需启用驱动。外部源码、可执行文件和大型镜像均不随本库分发。没有这些工具时可略过 `refs.sh`，并在下述测试命令末尾加 `--skip compare_refs_v3`。

```bash
bash tests/oracle/generate.sh ./fixture
bash tests/oracle/edges.sh ./fixture
bash tests/oracle/extra.sh ./fixture
bash tests/oracle/media.sh ./fixture
bash tests/oracle/refs.sh ./fixture
export VOLUMES_FIXTURES="$PWD/fixture"
export VOLUMES_COPY_DIR="$PWD/clone"
export VOLUMES_APFS_IMAGE="$VOLUMES_FIXTURES/media/known128.apfs"
cargo test -- --include-ignored --nocapture --test-threads=1
bash tests/oracle/check-apfs.sh "$VOLUMES_FIXTURES"
bash tests/oracle/check-clones.sh "$VOLUMES_FIXTURES" "$VOLUMES_COPY_DIR"
bash tests/oracle/check-edges.sh "$VOLUMES_COPY_DIR.edge"
```

使用 Windows 构建时，可在 WSL 运行各生成脚本，在 PowerShell 里将环境变量设为对应 Windows 绝对路径，并以 `cargo +stable-x86_64-pc-windows-gnu test -- --include-ignored --nocapture --test-threads=1` 执行。仅比较文件内容时可省略 `VOLUMES_COPY_DIR`、`VOLUMES_APFS_IMAGE` 及相应外部校验脚本，此时测试只在内存中比较。

## 格式规范与参考资料

本库采用纯 Rust 独立编写多文件系统只读目录解析、已用块识别、已删记录恢复与流式导出逻辑，其中 Btrfs 和 APFS 采用 [ferrosys 0.10.1](https://docs.rs/ferrosys/0.10.1/ferrosys/) 作为底层读取器，主要参考以下公开格式规范：

- [FAT 文件系统结构](https://www.win.tue.nl/~aeb/linux/fs/fat/fat-1.html) 和 [Microsoft exFAT 规范](https://learn.microsoft.com/windows/win32/fileio/exfat-specification)
- [Microsoft 主文件表](https://learn.microsoft.com/windows/win32/fileio/master-file-table) 及 [libfsntfs 格式记录](https://github.com/libyal/libfsntfs/blob/main/documentation/New%20Technologies%20File%20System%20%28NTFS%29.asciidoc)
- Linux 内核文档中的 [块组](https://docs.kernel.org/filesystems/ext4/group_descr.html)、[inode 和区段](https://docs.kernel.org/filesystems/ext4/ifork.html)、[目录记录](https://docs.kernel.org/filesystems/ext4/directory.html)、[校验](https://docs.kernel.org/filesystems/ext4/checksums.html) 与 [内联数据](https://docs.kernel.org/filesystems/ext4/inlinedata.html)
- [ECMA-119](https://ecma-international.org/wp-content/uploads/ECMA-119_5th_edition_december_2024.pdf) 和 [Joliet 规范](https://littlesvr.ca/isomaster/resources/JolietSpecification.html)
- Linux 内核中的 [XFS 超级块、inode 和区段](https://github.com/torvalds/linux/blob/master/fs/xfs/libxfs/xfs_format.h) 与 [XFS 目录结构](https://github.com/torvalds/linux/blob/master/fs/xfs/libxfs/xfs_da_format.h)
- Apple [HFS Plus 卷格式 TN1150](https://developer.apple.com/library/archive/technotes/tn/tn1150.html) 和 [APFS 参考](https://developer.apple.com/support/downloads/Apple-File-System-Reference.pdf)
- [Btrfs 磁盘格式](https://btrfs.readthedocs.io/en/latest/dev/On-disk-format.html)
- [ECMA-167](https://ecma-international.org/publications-and-standards/standards/ecma-167/) 与 [Linux UDF 结构说明](https://github.com/torvalds/linux/blob/master/fs/udf/ecma_167.h)
- ReFS 结构参考 [libfsrefs 文件格式记录](https://github.com/libyal/libfsrefs/blob/main/documentation/Resilient%20File%20System%20%28ReFS%29.asciidoc) 以及 [linux-refs](https://github.com/nvaert1986/linux-refs/tree/v2.0.0-beta3) 的用户态工具与校验说明。公开资料与不同版本实际布局有差异，代码仅接受在测试记录中列出的版本和校验形式。
