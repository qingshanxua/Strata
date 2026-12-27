<div align="center">

# 盘序 · Strata

**纯 Rust 打造的现代磁盘分区管理、虚拟磁盘、坏盘抢救与数据恢复工作台**  
**A Pure Rust Modern Disk Partitioning, Virtual Disk, Rescue & Data Recovery Workbench**

[![Release](https://img.shields.io/github/v/release/qingshanxua/Strata?style=flat-square&color=6366f1)](https://github.com/qingshanxua/Strata/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-Edition%202024%20%7C%2096k%20LOC-ea580c?style=flat-square)](#技术架构--architecture)
[![Platform](https://img.shields.io/badge/GUI-Windows%20x64-0ea5e9?style=flat-square)](#安装与下载--download--installation)
[![Core Crates](https://img.shields.io/badge/Core%20Crates-Win%20%7C%20macOS%20%7C%20Linux-10b981?style=flat-square)](#核心跨平台引擎库--cross-platform-core-crates)
[![License](https://img.shields.io/badge/License-PolyForm%20Noncommercial%201.0.0-f59e0b?style=flat-square)](./LICENSE)

[下载最新版本 / Download Latest](https://github.com/qingshanxua/Strata/releases/latest) · [核心特性 / Features](#核心特性--key-features) · [安全设计 / Safety-First Model](#安全至上原则--safety-first-design) · [源码构建 / Build from Source](#源码构建--build-from-source) · [许可协议 / License](#开源协议--license)

</div>

---

## 界面预览 / Preview

<div align="center">
  <img src="docs/screenshots/strata-dark.png" alt="Strata Dark Fluent UI" width="95%" />
  <br />
  <sub>Windows 11 Fluent 暗黑主题：交互式磁盘拓扑、4K 对齐检测、分区列表与只读安全沙箱 / Dark Fluent UI with interactive partition topology, 4K alignment indicators, and read-only safety badge.</sub>
  <br /><br />
  <img src="docs/screenshots/strata-light.png" alt="Strata Light Fluent UI" width="95%" />
  <br />
  <sub>清爽浅色主题与内置合成练习盘（<code>--practice</code>），零风险上手全部高级功能 / Clean Light theme running on the built-in synthetic practice image (<code>--practice</code>).</sub>
</div>

---

## 为什么选择盘序 Strata？ / Why Strata?

**盘序 Strata** 使用 **96,000+ 行纯 Rust** 独立编写，零广告、零账号绑定、零商业功能锁、全部 198 个依赖 crate 均为零 GPL 传染性的宽松许可。同时提供现代化 Windows 桌面工作台（`Strata.exe`）与可脚本化的全流程 JSON 命令行工具（`strata-cli.exe`）。  
**Strata** is written from scratch in **96,000+ lines of pure Rust**—zero ads, zero paywalls, zero GPL dependencies—delivering both a sleek Fluent desktop GUI (`Strata.exe`) and a scriptable JSON CLI (`strata-cli.exe`).

---

## 安全至上原则 / Safety-First Design

- **默认原盘只读不变 / Non-Destructive by Default**：所有分区调整、格式化与修复操作默认进入可撤销的变更队列（支持 Undo/Redo 与 Diff 预览），并输出至独立工作副本镜像，最大程度防止误操作毁盘。
- **内置合成练习盘 / Built-In Practice Mode**：随包附带 256 MiB 精简合成镜像 `practice.sdi`，运行 `Strata.exe --practice` 即可在不触碰本机任何真实物理磁盘的情况下完整体验分区、恢复与扇区分析。

---

## 核心特性 / Key Features

- **多文件系统深度读取与操作 / Multi-Filesystem Read, Format & Resize (`v0.4.0`)**
  - 支持读取与解析 `FAT12/16/32`、`exFAT`、`NTFS`、`ext2/3/4`、`Btrfs`、`XFS`、`HFS+`、`APFS（未加密）`、`ReFS`；支持 8 组主流文件系统基于真实已用块（`used_blocks`）的智能备份与克隆；`v0.4.0` 新增 `ext2/3/4` 写入/无损扩缩与 `XFS` / `HFS+` 格式化能力。
  - Deep inspection across `FAT`, `exFAT`, `NTFS`, `ext2/3/4`, `Btrfs`, `XFS`, `HFS+`, `APFS (unencrypted)`, and `ReFS`, smart `used_blocks` cloning, plus `v0.4.0` `ext2/3/4` resize/write and `XFS`/`HFS+` formatting.
- **数据恢复与坏盘四阶段抢救 / Data Recovery & 4-Phase Bad-Sector Rescue**
  - 支持现代文件系统已删除文件元数据恢复 + **109 种文件签名深度雕刻（File Carving）**与多路哈希去重，并展示恢复可信度徽章与坏块热力图。
  - Deleted-file recovery across modern filesystems, **109-signature file carving** with deduplication, confidence badges, and 4-phase bad-sector rescue with visual heatmaps.
- **6 种虚拟磁盘、软 RAID 与存储池 / 6 Virtual Disk Formats, RAID & Pools**
  - 原生解析 `VHD`、`VHDX`、`VDI`、`VMDK`、`QCOW2`、`Parallels` 及差分链展平；支持 `RAID 0/1/5（含降级）/6/10` 自动识别、`LVM2` 与多列 `Storage Spaces` 只读组装、BitLocker 元数据健康校验及 32 代 SDI 增量备份链。
  - Native `VHD/VHDX/VDI/VMDK/QCOW2/Parallels` chain flattening, automatic `RAID 0/1/5/6/10` assembly, `LVM2` & `Storage Spaces` inspection, BitLocker metadata checks, and 32-generation SDI incremental chains.
- **多模态文件预览、扇区编辑与局域网只读共享 / Rich File Preview, Hex Editor & TLS LAN Share**
  - 缩略图详情抽屉支持图片、PDF、Office、相机 RAW、SQLite、TAR 与音视频预览；内置扇区十六进制查看与引导结构解析；支持基于 `rustls` TLS 1.3 的局域网只读文件共享。
  - Inline preview drawer for images, PDF, Office, RAW, SQLite, TAR, and media; built-in hex/structure inspector; and `rustls` TLS 1.3 read-only LAN sharing.

---

## 核心跨平台引擎库 / Cross-Platform Core Crates

本仓库采用解耦多 crate 架构，底层三大纯 Rust 引擎库**零 Windows 专属依赖**，每次发布均由 GitHub Actions 在 **Windows / macOS / Linux** 三端执行全量 Release 回归测试：

| Crate | 职责 / Responsibility | 平台支持 / Platforms |
|---|---|---|
| `layout/` | 分区表（MBR/GPT/APM）、引导区诊断、对齐分析、ext/xfs/hfs 格式化与扩缩引擎 | Windows / macOS / Linux |
| `vdisk/` | 6 种虚拟磁盘容器解析、差分链展平、RAID 自动识别与 LVM2 组装 | Windows / macOS / Linux |
| `volumes/` | 多文件系统只读/删除恢复引擎、已用块位图与文件雕刻引擎 | Windows / macOS / Linux |
| `strata` (GUI + CLI) | `eframe/egui` 桌面工作台与 `strata-cli` 命令行（当前发布 Windows x64，后续规划抽离 Win32 I/O 扩展至 macOS/Linux） | Windows x64 |

---

## 安装与下载 / Download & Installation

前往 [**GitHub Releases**](https://github.com/qingshanxua/Strata/releases/latest) 下载便携包（附 `SHA256SUMS.txt`）：  
Download portable binaries with `SHA256SUMS.txt` from [**GitHub Releases**](https://github.com/qingshanxua/Strata/releases/latest):

| 发行包 / Package | 内含文件 / Contents | 快速上手 / Quick Start |
|---|---|---|
| `Strata-v*-win-x64-portable.zip` | `Strata.exe`、`strata-cli.exe`、`practice.sdi`、`LICENSE`、`THIRD_PARTY.txt` | 解压后双击 `Strata.exe`，或运行 `.\Strata.exe --practice --dark` 零风险体验 |

```powershell
# 命令行模式快速检视练习镜像（输出标准 JSON）/ Inspect image via CLI JSON output
.\strata-cli.exe inspect practice.sdi
```

---

## 源码构建 / Build from Source

要求 / Prerequisites：**Rust 1.85+ (Edition 2024)** + Windows GNU 工具链（`x86_64-pc-windows-gnu` + MinGW-w64）

```bash
git clone https://github.com/qingshanxua/Strata.git
cd Strata

# 三端通用：测试纯 Rust 跨平台核心库 / Run cross-platform core crate tests (Win/macOS/Linux)
cargo test --release --locked --manifest-path layout/Cargo.toml
cargo test --release --locked --manifest-path vdisk/Cargo.toml
cargo test --release --locked --manifest-path volumes/Cargo.toml

# Windows：编译桌面 GUI 与 CLI / Build Windows GUI & CLI binaries
cargo build --release --locked --bins
```

---

## 开源协议 / License

本项目采用 **[PolyForm Noncommercial License 1.0.0](./LICENSE)**（`SPDX: PolyForm-Noncommercial-1.0.0`）发布；全部第三方 Rust 依赖许可清单详见 [docs/THIRD_PARTY.txt](./docs/THIRD_PARTY.txt)。  
- ✅ 允许个人学习、研究与**非商业用途**下的免费使用、修改与分发。  
- ❌ **严禁任何商业用途**。

Licensed under the **[PolyForm Noncommercial License 1.0.0](./LICENSE)**. Free for personal and **noncommercial** use; **commercial use is strictly prohibited**.

---

## 作者开源桌面工具矩阵 / More Desktop Tools by [@qingshanxua](https://github.com/qingshanxua)

| 项目 / Project | 定位 / Category | 平台 / Platforms | 技术栈 / Stack |
|---|---|---|---|
| [**Lumina**](https://github.com/qingshanxua/Lumina) | 画廊级视觉资产库与极速看图器 / Visual Asset Manager & Viewer | Win / macOS / Linux | Electron + React 19 + Three.js |
| [**Strata (盘序)**](https://github.com/qingshanxua/Strata) | 纯 Rust 磁盘分区管理与数据恢复工作台 / Pure Rust Disk & Recovery Suite | Win (Core: Cross-Platform) | Rust (Edition 2024) + egui |
| [**PrismSnap (棱镜截图)**](https://github.com/qingshanxua/PrismSnap) | 全能截屏、长图拼接、离线 OCR 与录屏剪辑 / Screenshot, OCR & Recorder | Windows + macOS | .NET 10 + WPF / Avalonia |
| [**NeoArc**](https://github.com/qingshanxua/NeoArc) | 现代双主题多格式归档压缩管理器 / Modern Multi-Format Archive Studio | Windows | .NET 9 + WPF |
| [**BoltDL**](https://github.com/qingshanxua/BoltDL) | 零依赖多线程分段与 HLS 极速下载器 / Zero-Dep Multi-Thread & HLS Downloader | Windows + MV3 Ext | .NET 9 + WinForms |
