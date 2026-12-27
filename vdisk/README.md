# vdisk

[验证结果与互操作记录](VALIDATION.md)

这是 Strata 的虚拟磁盘与卷读取库。它在进程内把选定的镜像组合成 Rust `Read + Seek + Send` 对象。源文件始终只读，导出面向新建的空普通文件。库不挂载卷、不注册驱动、不执行镜像里的内容，也不会根据镜像中给出的路径访问其他文件。

## 使用

```rust
use std::{fs::File, io, path::Path};
use vdisk::{Disk, Format, convert_with_sector};

fn export_vhdx(src: &Path, dst: &Path) -> io::Result<()> {
    let mut image = Disk::open(src)?;
    let size = image.len();
    let sector = image.sector_size();
    let mut out = File::create_new(dst)?;
    convert_with_sector(&mut image, size, &mut out, Format::Vhdx, "disk.vhdx", sector,
        |done, total| {
            eprintln!("{done} / {total}");
            true
        })?;
    out.sync_all()
}
```

回调接收已处理和总逻辑字节数，返回 `false` 触发 `Interrupted`。中断、空间不足或源读取错误可能留下未完成文件。应用应使用独占创建的临时文件，成功后再确认为成品。调用方负责选择本地普通文件，检查剩余磁盘空间，避免对同一源并发写入。虚拟容量可远大于容器大小，导出 RAW 和固定 VHD 时尤其需要注意。

- `Disk::open(path)` 根据签名检查本地镜像，扩展名为已知容器而签名不符时返回错误。
- `Disk::from_file(file)` 仅通过内容探测，未知内容默认为 RAW。`Disk::raw(file)` 可强制按原始字节读取。`Disk::raw_sector` 用于指定原始盘逻辑扇区长度。`Disk::slice` 把分区的起始字节与长度限定为独立读取范围。
- `create` / `convert` 按 512 字节逻辑扇区创建空白磁盘或转换镜像。`*_named` 在生成 VMDK 时传入最终文件名，`*_with_sector` 可给 RAW 或 VHDX 指定 4 KiB 扇区。转换保留逻辑字节，不调整文件系统或引导器。两种扇区尺寸之间的转换需要额外迁移分区与卷结构。
- `Disk::with_parent(child, parent)` 要求调用方显式打开父盘，逐层传入，最多 32 层。VHD、VHDX、VDI、VMDK 检查可用的标识或版本。QCOW2 的 backing file 字段缺少可校验的唯一标识，请先独立确认父盘。导出差分盘会把读取到的父盘内容一起写入新镜像，不保留快照树。
- `vmdk_parts(descriptor)` 只列出描述符里的分片信息。`Disk::from_vmdk_parts` 仅使用按描述符顺序明确提供的文件。分片名称可能来源不明，请勿将其直接作为文件路径打开。
- `resize(src, out, format, name, target_len, progress)` 接受已打开的 `Disk`，以原容量重建时跳过全零块。扩容只读原来的逻辑字节，新增尾部为零，保留原扇区大小。目标小于原容量会立即报错。请在新副本中另行检查 GPT 备份头和文件系统，扩容不会移动分区或改变原来的卷大小。重建保留来宾未分配空间中的非零字节，最终文件大小取决于数据分布。
- `compress_qcow2(src, out, progress)` 生成独立的 DEFLATE 压缩镜像，适用于不超过 4 TiB 且逻辑扇区为 512 B 的源。每个 4 KiB 数据簇独立压缩，压缩无收益时使用普通簇。多个压缩片段可共用同一物理簇，引用计数会随之更新。

## 格式范围

|格式|读取|新建和转换输出|
|---|---|---|
|RAW|线性原始字节，512 或 4096 字节逻辑扇区|线性镜像|
|VHD|固定、动态、差分，校验页脚和动态头，按扇区位图读取|固定、动态|
|VHDX|固定、动态、差分，支持 4Kn 和部分分配块。检查双头、区域表与 CRC32C|动态，512 或 4096 字节逻辑扇区|
|VDI|1.1 固定、动态和带父盘信息的差分布局|动态|
|VMDK|单文件稀疏、流式压缩、显式父盘与受支持的手动分片|单文件稀疏|
|QCOW2|v2、v3、DEFLATE 压缩簇、扩展二级表及显式父盘|v3 稀疏及可选 DEFLATE 压缩|
|Parallels|单个 HDS/HDD 数据区|单个 HDS 稀疏数据文件|

遇到需回放日志的 VHDX、加密 QCOW2、未知必需特性、检测出的损坏映射或 QCOW2 外置数据文件时，读取会停止。VMDK 手动分片识别 SPARSE、FLAT、VMFS 和 ZERO，组合时仅为非 ZERO 项依次提供文件，暂不支持多片差分链。Parallels 虚拟机目录、快照管理、VMware 专有加密和向原容器写回均不在本库范围内。解析采用按需映射，打开成功仅代表已读取的头部通过检查，完整转换才会遍历全部逻辑数据。

## 阵列和卷

- `raid` 和 `raid_delayed` 支持顺序拼接、RAID 0、RAID 1、相邻成对镜像的 RAID 10、四种左右及对称配置的 RAID 5、Linux 左对称 RAID 6。成员顺序和条带大小决定结果。缺盘位置应保留为空，RAID 5 最多重建一盘，RAID 6 最多两盘。镜像组须至少保留一份数据。`rebuild_member` 和 `rebuild_member_delayed` 只输出缺失成员的数据区，不包含控制器元数据。成功读出字节不等同于证明阵列顺序或所有成员内容一致。
- `detect_md` 和 `open_md` 解析 Linux md 1.0、1.1、1.2 超级块，校验设备身份、成员槽位、校验和及事件计数。请选择成员所在的整盘镜像或分区切片。旧版 0.90 和未实现的 reshape、布局变种需要另行分析。
- `lvm_volumes` 和 `open_lvm` 读取 Linux LVM2 物理卷标签和文本元数据，支持线性、条带、传统镜像和部分 dm-thin 布局。精简配置卷查询会按块查找映射树。未映射区域返回零。损坏的元数据或未实现的卷类型会报错。
- `ldm_volumes` 和 `open_ldm` 解析 Windows 动态磁盘的 PRIVHEAD、TOCBLOCK、VMDB、VBLK，关联所选磁盘组和卷。支持 512 字节扇区的 MBR 及 GPT 镜像、简单卷、跨区卷、条带卷、镜像卷、RAID-5 卷。读取副本时须留意磁盘组是否经历缺盘或重建。镜像副本不一致时，优先独立保存各副本。
- `ldm_simple_ranges` 仅为单盘连续简单卷提供起始字节与长度，用于外层应用在新镜像上重建基本分区。分区类型映射、盘符、引导、加密、分区数量和未使用区域需由外层应用检查。跨盘卷需先导出逻辑数据。

### 阵列核验和参数候选

`verify_raid` 要求全部原始成员。RAID 1 对比镜像，RAID 10 对比相邻的双副本，RAID 5 逐字节核对 P，RAID 6 同时核对 P 与 Q。按最短成员能覆盖的完整条带行检查，RAID 1 每行最多 1 MiB。回调进度是所有成员已读与应读字节数。返回值含检查行数、不一致行数、首个不一致位置和累计读取量。首个位置以单个成员文件开头为零点，已包括公共偏移。校验失败说明有分歧，缺少独立证据时很难确定哪一份数据正确。RAID 5 的异或结果与成员顺序无关。

`guess_raid` 需要已知 RAID 级别、公共起点、校验轮换间隔，以及 2 到 6 个完整成员。支持 RAID 0、四种 RAID 5、Linux 左对称 RAID 6、相邻双副本 RAID 10。它枚举候选成员顺序和 512 B 到 1 MiB 范围内的二次幂条带单元，跳过短于逻辑扇区或长于成员的单元。RAID 10 合并每对副本内的等价顺序。回调进度是已评估候选数和总数。

- 核对 GPT 主备头与分区数组 CRC、NTFS 引导扇区和连续 MFT 样本、FAT 镜像表、exFAT 引导区校验和、ext 备份超级块、XFS 分配组、Btrfs 标识、LVM2 标签，以及可用的镜像或 P/Q 样本。最多探测前四个已识别分区，缓存上限 16 MiB。
- 返回的 `order` 按阵列槽位列出原输入的零基下标。`score` 是按观测到的结构累加的排序积分，`tied` 是本分数的候选总数，`tested` 是尝试数。函数最多返回 12 个候选。采样只反映局部数据，积分没有概率含义。空白、加密、破坏严重、非标准元数据或多种等价布局均可能缺乏区分信息。
- 证据不足会返回空列表。即便首项比其他项高分，也建议预览不同区域的文件并核对独立校验值。程序不会自行重排输入或写入阵列。若存在可用的 md 超级块，优先核对其校验和、成员槽位与事件序列。

## 公开格式规范参考

本库采用纯 Rust 独立实现主流虚拟磁盘容器解析、格式转换、差分链展平以及软件 RAID / LVM2 / LDM 只读组装，主要参考以下公开规范与开源实现：

- 微软 [VHD](https://www.microsoft.com/en-us/download/details.aspx?id=23850)、VHDX 的[头部](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-vhdx/39d641c2-093c-4d4a-8c9d-bd4b9fc2ff31)、[块分配表](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-vhdx/af7334e6-ad2c-4378-9b81-afc1334a6ee7)、[扇区位图](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-vhdx/43b647c6-6e6c-48c3-a436-3deebd622f44)和[父盘标识](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-vhdx/b6332a98-624d-46b8-bd0e-b77b573662f9)。
- QEMU [QCOW2](https://www.qemu.org/docs/master/interop/qcow2.html)、[Parallels](https://github.com/qemu/qemu/blob/master/block/parallels.c)、[VHD 几何参数兼容性](https://github.com/qemu/qemu/blob/v8.2.2/block/vpc.c)，VirtualBox [VDI](https://github.com/VirtualBox/virtualbox/blob/main/src/VBox/Storage/VDI.cpp)，VMDK [稀疏区段](https://fileformats.org/system/disk-image/vmdk/sparse-extent/)。
- Linux [md](https://github.com/torvalds/linux/blob/master/drivers/md/md.c)、[RAID 5/6](https://github.com/torvalds/linux/blob/master/drivers/md/raid5.c)、[dm-thin](https://github.com/torvalds/linux/blob/master/drivers/md/dm-thin-metadata.c)、[LDM 数据结构](https://github.com/torvalds/linux/blob/master/block/partitions/ldm.h)、[LVM2 数据结构](https://formats.kaitai.io/lvm2/index.html)与 [libldm](https://github.com/mdbooth/libldm)。

## 可复现测试

以下命令从此目录运行。使用 Windows GNU 工具链时先确保 MinGW 的 assembler、dlltool 在 PATH 内。外部互操作脚本使用 Python 3.11 或以上版本和 QEMU 的 `qemu-img` 和 `qemu-io`。它们仅在本地生成或读取普通镜像，无需挂载。请选择全新的空闲工作路径，避免覆盖旧测试结果。

```powershell
cargo +stable-x86_64-pc-windows-gnu test -j 1 -- --test-threads=1
wsl.exe -d Ubuntu --exec python3 tests/make_qemu.py ../vdisk-qemu-check
$env:VDISK_QEMU_LAB = (Resolve-Path ../vdisk-qemu-check).Path
cargo +stable-x86_64-pc-windows-gnu test -j 1 --test interop -- --ignored --nocapture
wsl.exe -d Ubuntu --exec python3 tests/verify_qemu.py ../vdisk-qemu-check
python tests/verify_windows.py ../vdisk-qemu-check
python tests/make_windows.py ../vdisk-qemu-check
cargo +stable-x86_64-pc-windows-gnu test -j 1 --test windows -- --ignored --nocapture
```

QEMU 先从固定字节模式生成不同格式与压缩选项的参考镜像。Rust 逐字节验证逻辑内容，再向新文件写出镜像。QEMU 反向转换并核对长度、SHA-256，支持内部一致性检查的格式还可通过 `qemu-img check` 复查。Windows 脚本以仅查询信息模式调用 OpenVirtualDisk，核对容量与扇区几何参数，并验证测试前后文件摘要一致。可选的 Windows x64 互操作测试通过 [CreateVirtualDisk](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-createvirtualdisk) 在新目录创建一个固定 VHDX、三个差分盘。`make_windows.py` 使用上一步生成的文件副本，SourcePath 为空，未连接设备。

外部卷样本来自 [libldm 的测试镜像](https://github.com/mdbooth/libldm/blob/1eafb653ac6347a9d4281848c8295f9daffb1613/test/data/ldm-data.tar.xz) 和 [dissect.volume 的测试数据](https://github.com/fox-it/dissect.volume/tree/9f5366f3935612a6186de0e51e26af47e9f5e2af/tests/_data)。本包不附带上述测试数据。外部测试默认标记为 ignored，需先在单独的工作目录准备这些指定版本。

将 `ldm-data.tar.xz` 和上游 `tests/_data/lvm`、`tests/_data/md` 中 `tests/unpack_fixtures.py` 列出的 8 个 `.bin.gz` 文件放入同一个目录。Python 3.11 及以上的解包脚本会逐个核对固定 SHA-256、文件类型、文件名、尺寸和数量。选用全新工作路径并为 19 个 50 MiB 的 LDM 样本和 Linux 样本预留约 1.2 GiB。

```powershell
python tests/unpack_fixtures.py ../vdisk-archives ../vdisk-samples
$env:VDISK_VOLUME_FIXTURES = (Resolve-Path ../vdisk-samples).Path
$env:VDISK_LDM_FIXTURES = $env:VDISK_VOLUME_FIXTURES
cargo +stable-x86_64-pc-windows-gnu test -j 1 --test reference -- --ignored --test-threads=1
cargo +stable-x86_64-pc-windows-gnu test -j 1 --test ldm -- --ignored --test-threads=1
```

### Windows 系统分区布局的互操作测试

以下测试使用 512 MiB 的缩小样本。ESP 为 260 MiB FAT32，MSR 为 16 MiB，数据区为 234 MiB NTFS。样本只放测试文本，没有 Windows 安装文件、启动器或恢复环境。它用于核对容器、扇区和文件系统字节。实际部署容量及启动要求参见[微软 UEFI / GPT 分区要求](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/configure-uefigpt-based-hard-drive-partitions?view=windows-11)。

需准备 x64 Windows、Python 3.11 以上版本、WSL Ubuntu 内的 gdisk、fdisk、dosfstools、mtools、ntfs-3g 和 qemu-utils。先为测试文件预留至少 3 GiB。脚本只操作新的工作目录内自行生成的文件。生成分区与文件系统的工具只接收新建的普通镜像文件。

```powershell
wsl.exe -d Ubuntu --exec python3 tests/system_fixture.py make ../vdisk-system-check
$env:VDISK_SYSTEM_FIXTURE = (Resolve-Path ../vdisk-system-check).Path
cargo +stable-x86_64-pc-windows-gnu test -j 1 --test system -- --ignored --nocapture
python tests/system_windows.py ../vdisk-system-check
wsl.exe -d Ubuntu --exec python3 tests/system_fixture.py verify ../vdisk-system-check
```

Windows 测试通过 [GetVirtualDiskInformation](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-getvirtualdiskinformation) 核对容量和扇区，再把本库生成的 VHDX 测试副本作为 [CreateVirtualDisk](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-createvirtualdisk) 的 SourcePath，独立转换为另一个新建的固定 VHD。去除固定 VHD 页脚后核对完整来宾数据的 SHA-256。Linux 测试独立进行 QEMU 反向转换、双 GPT 完整性检查、三种分区的类型及范围检查，并在 FAT32 和 NTFS 上读回测试文本。全程不挂载。
