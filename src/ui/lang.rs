//! Switch static UI labels only. File paths, disk metadata and file content stay original.
use std::sync::atomic::{AtomicBool, Ordering};
static TRADITIONAL: AtomicBool = AtomicBool::new(false);
pub fn use_traditional() -> bool {
    TRADITIONAL.load(Ordering::Relaxed)
}
pub fn set_traditional(on: bool) {
    TRADITIONAL.store(on, Ordering::Relaxed)
}
pub fn loc(text: impl AsRef<str>) -> String {
    let s = text.as_ref();
    if !use_traditional() || s.is_ascii() {
        return s.to_owned();
    }
    let mut out = s.to_owned();
    // 优先替换存储与磁盘专业术语，再由系统表做其余简转繁，避免字面直译混杂
    for (sc, tc) in [
        ("文件系统", "檔案系統"),
        ("文件浏览", "檔案瀏覽"),
        ("文件时间点", "檔案時間點"),
        ("文件测速", "檔案測速"),
        ("文件名", "檔案名稱"),
        ("文件夹", "資料夾"),
        ("元文件", "中繼檔案"),
        ("文件", "檔案"),
        ("虚拟磁盘", "虛擬磁碟"),
        ("磁盘总览", "磁碟總覽"),
        ("物理磁盘", "實體磁碟"),
        ("动态磁盘", "動態磁碟"),
        ("基本磁盘", "基本磁碟"),
        ("磁盘", "磁碟"),
        ("硬盘", "硬碟"),
        ("驱动器", "磁碟機"),
        ("逻辑扇区", "邏輯磁區"),
        ("物理扇区", "實體磁區"),
        ("坏扇区", "壞磁區"),
        ("扇区", "磁區"),
        ("坏道", "壞軌"),
        ("坏块", "壞區塊"),
        ("未分配簇", "未配置叢集"),
        ("分配单元", "配置單位"),
        ("簇分配图", "叢集配置圖"),
        ("簇大小", "叢集大小"),
        ("卷标", "磁碟區標籤"),
        ("镜像", "映像"),
        ("数据恢复", "資料復原"),
        ("数据", "資料"),
        ("只读", "唯讀"),
        ("缓存", "快取"),
        ("内存", "記憶體"),
        ("默认", "預設"),
        ("视图", "檢視"),
        ("缩略图", "縮圖"),
        ("剪切板", "剪貼簿"),
        ("剪贴板", "剪貼簿"),
        ("引导区", "開機區"),
        ("引导记录", "開機記錄"),
        ("引导", "開機"),
        ("介质", "媒體"),
        ("固件", "韌體"),
        ("盘符", "磁碟機代號"),
        ("搜索", "搜尋"),
        ("查找", "尋找"),
        ("另存", "另存"),
        ("确认", "確認"),
        ("浏览", "瀏覽"),
        ("信息", "資訊"),
        ("创建", "建立"),
        ("删除", "刪除"),
        ("克隆", "複製"),
        ("还原", "還原"),
        ("备份", "備份"),
        ("校验", "驗證"),
        ("扩展", "延伸"),
        ("扩容", "擴充"),
    ] {
        if out.contains(sc) {
            out = out.replace(sc, tc);
        }
    }
    convert(&out, true)
}
pub fn search_key(s: &str) -> String {
    convert(s, false).to_lowercase()
}
fn convert(s: &str, tw: bool) -> String {
    use windows::Win32::Globalization::{
        LCMAP_SIMPLIFIED_CHINESE, LCMAP_TRADITIONAL_CHINESE, LCMapStringEx,
    };
    if s.is_empty() || s.is_ascii() || s.len() > 128 << 10 {
        return s.into();
    }
    let src: Vec<u16> = s.encode_utf16().collect();
    let mut dst = vec![0u16; src.len() * 2 + 1];
    let lang = windows::core::w!("zh-CN");
    let flags = if tw {
        LCMAP_TRADITIONAL_CHINESE
    } else {
        LCMAP_SIMPLIFIED_CHINESE
    };
    // The Windows mapping is synchronous, with explicit input and output bounds.
    let n = unsafe {
        LCMapStringEx(
            lang,
            flags,
            &src,
            Some(&mut dst),
            None,
            None,
            windows::Win32::Foundation::LPARAM(0),
        )
    };
    if n <= 0 {
        return s.into();
    }
    String::from_utf16_lossy(&dst[..n as usize])
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_only() {
        assert_eq!(convert("磁盘与文件夹", true), "磁盤與文件夾");
        set_traditional(true);
        assert_eq!(loc("虚拟磁盘与文件夹"), "虛擬磁碟與資料夾");
        assert_eq!(loc("扇区编辑"), "磁區編輯");
        assert_eq!(loc("文件系统"), "檔案系統");
        set_traditional(false);
        assert_eq!(search_key("磁盤分區 VHD"), "磁盘分区 vhd");
        assert_eq!(convert("RAW 123", true), "RAW 123");
    }
}
