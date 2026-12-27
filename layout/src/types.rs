use crate::util::*;
use std::io::Result;

/// Microsoft Basic Data.
pub const BASIC: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
pub const ESP: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const MSR: &str = "E3C9E316-0B5C-4DB8-817D-F92DF00215AE";
pub const RECOVERY: &str = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";
pub const LINUX: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
pub const SWAP: &str = "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F";
pub const LVM: &str = "E6D6D379-F507-44C2-A23C-238F2A3DF928";
pub const RAID: &str = "A19D880F-05FC-4D3B-A006-743F0F84911E";
pub const HFS: &str = "48465300-0000-11AA-AA11-00306543ECAC";
pub const APFS: &str = "7C3457EF-0000-11AA-AA11-00306543ECAC";
pub const REQUIRED: u64 = 1;
pub const HIDDEN: u64 = 1 << 62;
pub const NO_DRIVE_LETTER: u64 = 1 << 63;
pub const READ_ONLY: u64 = 1 << 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Raw,
    Mbr,
    Gpt,
}

impl std::fmt::Display for Scheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Raw => "RAW",
            Self::Mbr => "MBR",
            Self::Gpt => "GPT",
        })
    }
}

/// All LBAs and sector counts refer to the disk's logical sector size.
/// On MBR, primary slots are numbered 1..=4. Logical volumes start at 5.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Partition {
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    /// Upper-case type GUID (GPT), two-digit hexadecimal system ID (MBR), or empty on RAW.
    pub kind: String,
    pub id: String,
    pub name: String,
    pub attrs: u64,
    pub active: bool,
    pub logical: bool,
    pub fs: String,
    pub label: String,
    /// Byte length advertised by the volume, when available. The enclosing partition may be larger.
    pub fs_bytes: Option<u64>,
    pub cluster_size: Option<u32>,
    pub ebr: Option<u64>,
}

impl Partition {
    /// Inclusive end for display. Invalid entries cannot wrap around.
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.sectors.saturating_sub(1))
    }
    pub fn aligned_4k(&self, sector_size: u32) -> bool {
        ((self.start % 4096) * u64::from(sector_size)).is_multiple_of(4096)
    }
    /// 返回常见 GPT 系统/恢复分区的推荐属性位（如 MSR 无盘符、Recovery 必需+无盘符）。
    pub fn default_gpt_attrs(kind: &str) -> u64 {
        match kind.trim().to_ascii_uppercase().as_str() {
            MSR => NO_DRIVE_LETTER,
            RECOVERY => REQUIRED | NO_DRIVE_LETTER,
            _ => 0,
        }
    }
    pub fn hidden(&self) -> bool {
        if self.kind.len() > 4 {
            self.attrs & HIDDEN != 0
        } else {
            matches!(
                parse_hex(&self.kind),
                Ok(0x11 | 0x14 | 0x16 | 0x17 | 0x1b | 0x1c | 0x1e)
            )
        }
    }
    pub fn set_hidden(&mut self, hide: bool) -> Result<()> {
        if self.kind.len() > 4 {
            ensure(
                parse_guid(&self.kind)? == parse_guid(BASIC)?,
                "仅基本数据 GPT 分区支持隐藏标志",
            )?;
            if hide {
                self.attrs |= HIDDEN
            } else {
                self.attrs &= !HIDDEN
            }
        } else {
            let kind = code(&self.kind)? & !0x10;
            ensure(
                matches!(kind, 0x01 | 0x04 | 0x06 | 0x07 | 0x0b | 0x0c | 0x0e),
                "此 MBR 类型无对应隐藏分区类型",
            )?;
            self.kind = format!("{:02X}", kind | if hide { 0x10 } else { 0 });
        }
        Ok(())
    }
    pub fn kind_name(&self) -> &str {
        match self.kind.to_ascii_uppercase().as_str() {
            BASIC => "基本数据",
            ESP | "EF" => "EFI 系统",
            MSR => "Microsoft 保留",
            RECOVERY | "27" => "Windows 恢复",
            LINUX | "83" => "Linux 文件系统",
            SWAP | "82" => "Linux 交换",
            LVM | "8E" => "Linux LVM",
            RAID | "FD" => "Linux RAID",
            HFS | "AF" => "Apple HFS+",
            APFS => "Apple APFS",
            "01" | "11" => "FAT12",
            "04" | "06" | "0E" | "14" | "16" | "1E" => "FAT16",
            "0B" | "0C" | "1B" | "1C" => "FAT32",
            "07" | "17" => "NTFS / exFAT",
            "42" => "Windows 动态卷",
            "" => "整卷",
            _ => &self.kind,
        }
    }
}

pub(crate) fn code(s: &str) -> Result<u8> {
    let x = parse_hex(s)?;
    ensure(
        matches!(x, 1..=255) && !matches!(x, 0x05 | 0x0f | 0x85 | 0xee),
        "无效的 MBR 数据分区类型，扩展分区由程序维护",
    )?;
    Ok(x as u8)
}
pub(crate) fn mbr_kind(fs: &str) -> &'static str {
    match fs.to_ascii_uppercase().as_str() {
        "FAT12" => "01",
        "FAT16" => "0E",
        "FAT32" => "0C",
        "EXT2" | "EXT3" | "EXT4" | "XFS" | "BTRFS" | "F2FS" => "83",
        "LVM2" => "8E",
        "HFS+" | "HFSX" => "AF",
        _ => "07",
    }
}
pub(crate) fn to_gpt(kind: &str) -> Result<&'static str> {
    match code(kind)? {
        0x01 | 0x04 | 0x06 | 0x07 | 0x0b | 0x0c | 0x0e | 0x11 | 0x14 | 0x16 | 0x17 | 0x1b
        | 0x1c | 0x1e => Ok(BASIC),
        0x27 => Ok(RECOVERY),
        0x83 => Ok(LINUX),
        0x82 => Ok(SWAP),
        0x8e => Ok(LVM),
        0xfd => Ok(RAID),
        0xef => Ok(ESP),
        0xaf => Ok(HFS),
        _ => Err(bad(format!(
            "MBR 类型 {kind} 缺少明确的 GPT 映射，请先确认分区类型"
        ))),
    }
}
pub(crate) fn to_mbr(kind: &str, fs: &str) -> Result<&'static str> {
    let k = uuid::Uuid::from_bytes_le(parse_guid(kind)?)
        .to_string()
        .to_ascii_uppercase();
    match k.as_str() {
        BASIC => Ok(mbr_kind(fs)),
        RECOVERY => Ok("27"),
        LINUX => Ok("83"),
        SWAP => Ok("82"),
        LVM => Ok("8E"),
        RAID => Ok("FD"),
        ESP => Ok("EF"),
        HFS => Ok("AF"),
        _ => Err(bad(format!("GPT 类型 {kind} 缺少明确的 MBR 映射"))),
    }
}

pub(crate) fn normalize_kind(scheme: Scheme, kind: &str, fs: &str) -> Result<String> {
    let s = kind.trim().to_ascii_uppercase();
    let alias = match s.as_str() {
        "BASIC" | "DATA" => BASIC,
        "ESP" | "EFI" => ESP,
        "MSR" => MSR,
        "RECOVERY" => RECOVERY,
        "LINUX" => LINUX,
        "SWAP" => SWAP,
        "LVM" => LVM,
        "RAID" => RAID,
        "HFS+" => HFS,
        "APFS" => APFS,
        "FAT" | "FAT12" | "FAT16" | "FAT32" | "NTFS" | "EXFAT" | "EXT2" | "EXT3" | "EXT4"
        | "XFS" | "BTRFS" => mbr_kind(&s),
        "" => mbr_kind(fs),
        k => k,
    };
    match scheme {
        Scheme::Mbr if alias.len() <= 4 => Ok(format!("{:02X}", code(alias)?)),
        Scheme::Mbr => Ok(to_mbr(alias, fs)?.to_owned()),
        Scheme::Gpt if alias.len() <= 4 => Ok(to_gpt(alias)?.to_owned()),
        Scheme::Gpt => Ok(uuid::Uuid::from_bytes_le(parse_guid(alias)?)
            .to_string()
            .to_ascii_uppercase()),
        Scheme::Raw => Err(bad("请先选择分区表类型")),
    }
}

/// MBR ↔ GPT 转换前置检查阻塞项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertBlocker {
    pub partition: Option<u32>,
    pub reason: String,
    pub required_sectors: u64,
    pub suggestion: String,
}

/// MBR ↔ GPT 转换前置诊断结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertDiagnostic {
    pub from: Scheme,
    pub to: Scheme,
    pub can_convert: bool,
    pub blockers: Vec<ConvertBlocker>,
    pub warnings: Vec<String>,
}

/// 调整分区大小时的阻塞原因明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeBlocker {
    pub code: String,
    pub detail: String,
    pub blocking_sector: Option<u64>,
}

/// 分区调整大小前的安全可行性评估报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResizeAssessment {
    pub partition: u32,
    pub fs: String,
    pub current_sectors: u64,
    pub target_sectors: u64,
    pub min_sectors: u64,
    pub max_sectors: u64,
    pub feasible: bool,
    pub relocation_bytes: u64,
    pub warnings: Vec<String>,
    pub blockers: Vec<ResizeBlocker>,
}

/// 按 Windows 资源管理器整数 GiB 显示习惯计算对齐扇区数（1 MiB 对齐）。
/// FAT32/exFAT 在 Windows 显示整数 GiB 时需额外补偿 FAT 元数据开销（约 +4 MiB），
/// NTFS 卷则通常按精确 GiB + 1 MiB 尾部安全余量向上对齐。
pub fn windows_integer_gb_sectors(gb: u64, sector_size: u32, fs: &str) -> u64 {
    let ss = u64::from(sector_size.max(512));
    let mib_sectors = (1u64 << 20) / ss;
    let base_mib = gb.saturating_mul(1024);
    let extra_mib = match fs.trim().to_ascii_uppercase().as_str() {
        "FAT32" => ((gb.saturating_sub(1)) * 4).saturating_add(4),
        "NTFS" => 1,
        _ => 0,
    };
    base_mib
        .saturating_add(extra_mib)
        .saturating_mul(mib_sectors)
}
