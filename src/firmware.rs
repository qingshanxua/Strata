//! Boot options in a COPY of a standard, split EDK II / OVMF VARS volume.
//! No driver or firmware API, physical target, Secure Boot configuration,
//! authenticated variable update, or flash operation is supported here.
//! See EDK II Guid/VariableFormat.h and Protocol/DevicePath.h.
use crate::{flow::*, media::Media};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, Write},
    path::Path,
};
use uuid::Uuid;

const VOLUME: u128 = 0xfff12b8d_7696_4c8b_a985_2747075b4f50;
const FORMAT1: u128 = 0xddcf3616_3275_4164_98b6_fe85707ffe7d;
const FORMAT2: u128 = 0xaaf32c78_947b_439a_a180_2e144ec37792;
const GLOBAL: u128 = 0x8be4df61_93ca_11d2_aa0d_00e098032b8c;
const LIMIT: usize = 16 << 20;
fn guid(n: u128) -> [u8; 16] {
    Uuid::from_u128(n).to_bytes_le()
}
fn u16at(b: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([b[p], b[p + 1]])
}
fn u32at(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(b[p..p + 4].try_into().unwrap())
}
fn align(p: usize) -> usize {
    (p + 3) & !3
}
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
fn decode(b: &[u8]) -> Result<String> {
    ensure!(
        b.len() >= 2 && b.len().is_multiple_of(2) && b.ends_with(&[0, 0]) && b.len() <= 4096,
        "启动项字符串长度有误"
    );
    let s = String::from_utf16(
        &b[..b.len() - 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16at(c, 0))
            .collect::<Vec<_>>(),
    )?;
    ensure!(!s.contains('\0'), "启动项包含多余的终止符");
    Ok(s)
}
fn managed(name: &str) -> bool {
    matches!(name, "BootOrder" | "BootNext" | "Timeout")
        || (name.len() == 8
            && name.starts_with("Boot")
            && name[4..]
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'A'..=b'F')))
}
#[derive(Clone, Debug)]
struct Variable {
    state_at: usize,
    data: Vec<u8>,
}
#[derive(Debug)]
struct Store {
    end: usize,
    tail: usize,
    size: usize,
    vars: BTreeMap<String, Variable>,
}
impl Store {
    fn parse(data: &[u8]) -> Result<Self> {
        ensure!(
            data.len() >= 4096
                && data.len() <= LIMIT
                && data.len().is_multiple_of(4096)
                && &data[40..44] == b"_FVH"
                && data[16..32] == guid(VOLUME),
            "需要独立的 EDK II / OVMF VARS 文件"
        );
        let size = u64::from_le_bytes(data[32..40].try_into()?);
        let start = u16at(data, 48) as usize;
        ensure!(
            size == data.len() as u64
                && (56..=4096).contains(&start)
                && start.is_multiple_of(4)
                && start + 28 <= data.len(),
            "变量卷尺寸不符，请勿使用整份固件"
        );
        ensure!(
            data[..start]
                .as_chunks::<2>()
                .0
                .iter()
                .fold(0u16, |sum, p| sum.wrapping_add(u16at(p, 0)))
                == 0,
            "变量卷头校验失败"
        );
        let header = &data[start..start + 28];
        let size = if header[..16] == guid(FORMAT2) {
            60
        } else if header[..16] == guid(FORMAT1) {
            32
        } else {
            bail!("不支持的变量存储格式")
        };
        let end = start + u32at(header, 16) as usize;
        let mut p = align(start + 28);
        let mut vars = BTreeMap::new();
        ensure!(
            end <= data.len()
                && end >= p
                && end.is_multiple_of(4)
                && header[20..22] == [0x5a, 0xfe],
            "变量存储区越界或状态异常"
        );
        let mut count = 0u32;
        while p < end {
            if data[p] == 0xff {
                ensure!(
                    data[p..end].iter().all(|&b| b == 0xff),
                    "变量区存在未识别的尾部数据"
                );
                break;
            }
            ensure!(
                p + size <= end && u16at(data, p) == 0x55aa,
                "变量记录头已损坏"
            );
            let state = data[p + 2];
            ensure!(
                matches!(state, 0x3f | 0x3c | 0x3d),
                "存在未完成的变量写入，已停止"
            );
            let namelen = u32at(data, p + size - 24) as usize;
            let len = u32at(data, p + size - 20) as usize;
            let first = p + size;
            let body = first + namelen;
            let next = align(body + len);
            count += 1;
            ensure!(
                namelen >= 2 && namelen.is_multiple_of(2) && next <= end && count <= 65536,
                "变量长度或数量异常"
            );
            // Preserve all other namespaces and opaque payloads byte for byte.
            if state == 0x3f && data[first - 16..first] == guid(GLOBAL) {
                let key = decode(&data[first..body])?;
                if managed(&key) {
                    ensure!(u32at(data, p + 4) == 7, "启动项具有特殊属性，停止处理");
                    ensure!(len <= 65536 && vars.len() < 2048, "启动记录数量或大小超限");
                    let old = vars.insert(
                        key,
                        Variable {
                            state_at: p + 2,
                            data: data[body..body + len].to_vec(),
                        },
                    );
                    ensure!(old.is_none(), "同一启动变量存在多个有效值");
                }
            }
            p = next;
        }
        Ok(Self {
            end,
            tail: p,
            size,
            vars,
        })
    }
    fn replace(&self, blob: &mut [u8], wanted: &BTreeMap<String, Vec<u8>>) -> Result<()> {
        let mut pos = self.tail;
        for (key, old) in &self.vars {
            if wanted.get(key) != Some(&old.data) {
                blob[old.state_at] = 0x3c;
            }
        }
        for (key, value) in wanted {
            if self.vars.get(key).is_some_and(|v| v.data == *value) {
                continue;
            }
            ensure!(
                managed(key) && !value.is_empty() && value.len() <= 65536,
                "启动项长度或名称异常"
            );
            let name = utf16(key);
            let next = align(pos + self.size + name.len() + value.len());
            ensure!(
                next <= self.end && self.end - next >= 2048,
                "变量区剩余空间不足，未执行压缩或回收"
            );
            let header = &mut blob[pos..pos + self.size];
            let n = self.size;
            header.fill(0);
            header[..4].copy_from_slice(&[0xaa, 0x55, 0x3f, 0]);
            header[4..8].copy_from_slice(&7u32.to_le_bytes());
            header[n - 24..n - 20].copy_from_slice(&(name.len() as u32).to_le_bytes());
            header[n - 20..n - 16].copy_from_slice(&(value.len() as u32).to_le_bytes());
            header[n - 16..].copy_from_slice(&guid(GLOBAL));
            let first = pos + n;
            let body = first + name.len();
            blob[first..body].copy_from_slice(&name);
            blob[body..body + value.len()].copy_from_slice(value);
            pos = next;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn blank(kind: u128) -> Vec<u8> {
        let mut b = vec![0xff; 16384];
        b[..100].fill(0);
        b[16..32].copy_from_slice(&guid(VOLUME));
        b[32..40].copy_from_slice(&16384u64.to_le_bytes());
        b[40..44].copy_from_slice(b"_FVH");
        b[48..50].copy_from_slice(&72u16.to_le_bytes());
        b[55] = 2;
        b[56..60].copy_from_slice(&4u32.to_le_bytes());
        b[60..64].copy_from_slice(&4096u32.to_le_bytes());
        let sum = b[..72]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |sum, p| sum.wrapping_sub(u16at(p, 0)));
        b[50..52].copy_from_slice(&sum.to_le_bytes());
        b[72..88].copy_from_slice(&guid(kind));
        b[88..92].copy_from_slice(&(8192u32 - 72).to_le_bytes());
        b[92..94].copy_from_slice(&[0x5a, 0xfe]);
        b[8192..].fill(0xab);
        b
    }
    #[test]
    fn two_layouts_and_source_guard() -> Result<()> {
        let d = tempfile::tempdir()?;
        for ty in [FORMAT1, FORMAT2] {
            let file = |s: &str| d.path().join(format!("{ty}_{s}.fd"));
            let mut bytes = blank(ty);
            let mut seed = BTreeMap::new();
            let mut raw = vec![1, 0, 0, 0, 4, 0];
            raw.extend(utf16("One"));
            raw.extend([0x7f, 0xff, 4, 0, 1, 2, 3, 4]);
            seed.insert("Boot0003".to_string(), raw);
            seed.insert("BootOrder".to_string(), vec![3, 0]);
            seed.insert("Timeout".to_string(), vec![9, 0]);
            Store::parse(&bytes)?.replace(&mut bytes, &seed)?;
            let end = Store::parse(&bytes)?.tail;
            // Stand-in for a foreign variable that must stay opaque.
            Store::parse(&bytes)?.replace(&mut bytes, &{
                let mut more = seed.clone();
                more.insert("BootNext".to_owned(), vec![3, 0]);
                more
            })?;
            bytes[end + Store::parse(&blank(ty))?.size - 16] ^= 0x10;
            let foreign = bytes[end..Store::parse(&bytes)?.tail].to_vec();
            save(&file("in"), &bytes)?;
            let mut menu = Menu::read(&file("in"))?;
            assert_eq!(menu.next, None);
            assert_eq!(menu.order, [3]);
            assert_eq!(menu.timeout, Some(9));
            menu.rename(3, "新名称")?;
            menu.next = Some(3);
            menu.timeout = Some(0);
            assert!(menu.save_as(&file("in"), &file("in")).is_err());
            let mut updated = menu.save_as(&file("in"), &file("out"))?;
            let blob = std::fs::read(file("out"))?;
            assert_eq!(&blob[end..end + foreign.len()], &foreign);
            assert_eq!(&blob[8192..], &bytes[8192..]);
            assert_eq!(&updated.entries[&3].title, "新名称");
            assert!(updated.entries[&3].raw.ends_with(&[1, 2, 3, 4]));
            assert_eq!(updated.next, Some(3));
            assert_eq!(updated.timeout, Some(0));
            assert_eq!(std::fs::read(file("in"))?, bytes);
            assert!(menu.save_as(&file("out"), &file("bad")).is_err());
            updated.order.push(3);
            assert!(updated.save_as(&file("out"), &file("bad")).is_err());
            assert!(!file("bad").exists());
            updated.remove(3)?;
            let empty = updated.save_as(&file("out"), &file("empty"))?;
            assert!(empty.entries.is_empty() && empty.order.is_empty() && empty.next.is_none());
        }
        Ok(())
    }
    #[test]
    fn malformed_volumes() {
        for (off, value) in [(40, 0), (50, 0), (92, 0), (100, 0), (120, 5)] {
            let mut b = blank(FORMAT2);
            b[off] = value;
            assert!(Menu::parse(&b).is_err());
        }
        let mut b = blank(FORMAT2);
        b[100..104].copy_from_slice(&[0xaa, 0x55, 0x3f, 0]);
        assert!(Menu::parse(&b).is_err());
        assert!(Menu::parse(&b[..4096]).is_err());
        assert!(parse_entry(0, &[1, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(parse_entry(0, &[1, 0, 0, 0, 0, 0, 0xff, 0xff]).is_err());
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub id: u16,
    pub title: String,
    pub active: bool,
    pub file: String,
    #[serde(skip)]
    raw: Vec<u8>,
}
fn label_end(b: &[u8]) -> Result<usize> {
    ensure!(b.len() >= 8, "启动项太短");
    Ok(b[6..]
        .as_chunks::<2>()
        .0
        .iter()
        .position(|z| *z == [0, 0])
        .context("启动项缺少名称终止符")?
        * 2
        + 8)
}
fn parse_entry(id: u16, b: &[u8]) -> Result<Entry> {
    let start = label_end(b)?;
    let title = decode(&b[6..start])?;
    let end = start + u16at(b, 4) as usize;
    ensure!(end <= b.len(), "设备路径越界");
    let mut pos = start;
    let mut file = String::new();
    let mut done = false;
    while pos < end {
        ensure!(end - pos >= 4 && !done, "设备路径节点损坏");
        let n = u16at(b, pos + 2) as usize;
        ensure!(n >= 4 && n <= end - pos, "设备路径节点长度不符");
        if b[pos..pos + 2] == [4, 4] {
            file.push_str(&decode(&b[pos + 4..pos + n])?);
        }
        if b[pos..pos + 2] == [0x7f, 0xff] {
            ensure!(n == 4, "设备路径结束标记错误");
            done = true;
        }
        pos += n;
    }
    ensure!(done || start == end, "设备路径未终止");
    Ok(Entry {
        id,
        title,
        active: u32at(b, 0) & 1 != 0,
        file,
        raw: b.to_owned(),
    })
}
fn clean_name(s: &str) -> Result<()> {
    ensure!(
        !s.trim().is_empty() && !s.chars().any(char::is_control) && s.encode_utf16().count() <= 100,
        "启动名称应为 1 到 100 个普通字符"
    );
    Ok(())
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Menu {
    pub entries: BTreeMap<u16, Entry>,
    pub order: Vec<u16>,
    pub next: Option<u16>,
    pub timeout: Option<u16>,
    pub available: usize,
    #[serde(skip)]
    digest: [u8; 32],
}
impl Menu {
    fn parse(data: &[u8]) -> Result<Self> {
        let store = Store::parse(data)?;
        let mut entries = BTreeMap::new();
        let mut order = Vec::new();
        let mut next = None;
        let mut timeout = None;
        for (name, v) in &store.vars {
            let b = &v.data;
            match name.as_str() {
                "BootOrder" => {
                    ensure!(b.len() % 2 == 0 && b.len() <= 4096, "启动顺序长度有误");
                    order = b.as_chunks::<2>().0.iter().map(|x| u16at(x, 0)).collect();
                }
                "BootNext" | "Timeout" => {
                    ensure!(b.len() == 2, "启动变量长度错误");
                    if name == "BootNext" {
                        next = Some(u16at(b, 0))
                    } else {
                        timeout = Some(u16at(b, 0))
                    }
                }
                _ => {
                    let id = u16::from_str_radix(&name[4..], 16)?;
                    entries.insert(id, parse_entry(id, b)?);
                }
            }
        }
        let menu = Self {
            entries,
            order,
            next,
            timeout,
            available: store.end - store.tail,
            digest: Sha256::digest(data).into(),
        };
        menu.validate()?;
        Ok(menu)
    }
    pub fn read(path: &Path) -> Result<Self> {
        Self::parse(&read_limited(path, LIMIT)?)
    }
    fn validate(&self) -> Result<()> {
        let ids: BTreeSet<_> = self.order.iter().copied().collect();
        ensure!(
            ids.len() == self.order.len() && ids.iter().all(|id| self.entries.contains_key(id)),
            "启动顺序有重复项或引用了不存在的启动项"
        );
        ensure!(
            self.next.is_none_or(|n| self.entries.contains_key(&n)),
            "一次性启动项不存在"
        );
        for (&id, e) in &self.entries {
            ensure!(
                e.id == id && parse_entry(id, &e.raw)? == *e,
                "启动记录与内容不符"
            );
        }
        Ok(())
    }
    pub fn rename(&mut self, id: u16, title: &str) -> Result<()> {
        clean_name(title)?;
        let e = self.entries.get_mut(&id).context("找不到启动项")?;
        let start = label_end(&e.raw)?;
        let mut raw = e.raw[..6].to_vec();
        raw.extend_from_slice(&utf16(title));
        raw.extend_from_slice(&e.raw[start..]);
        *e = parse_entry(id, &raw)?;
        Ok(())
    }
    pub fn remove(&mut self, id: u16) -> Result<()> {
        ensure!(self.entries.remove(&id).is_some(), "找不到启动项");
        self.order.retain(|i| *i != id);
        if self.next == Some(id) {
            self.next = None;
        }
        Ok(())
    }
    pub fn add(&mut self, d: &Media, part: u32, path: &str, title: &str, m: &Meter) -> Result<u16> {
        clean_name(title)?;
        ensure!(d.source.physical().is_none(), "请使用虚拟磁盘文件");
        let g = d.table.as_ref().context("请先读取 GPT 镜像")?;
        ensure!(
            g.scheme == layout::Scheme::Gpt
                && g.primary_valid
                && g.backup_valid
                && !g.read_only
                && g.issues.is_empty(),
            "GPT 主表或备份存在问题"
        );
        let p = g
            .partitions
            .iter()
            .find(|p| p.number == part && p.kind == layout::ESP)
            .context("找不到对应的 EFI 系统分区")?;
        let pid = Uuid::parse_str(&p.id)?;
        ensure!(!pid.is_nil(), "EFI 系统分区缺少 GUID");
        let path = path.replace('\\', "/");
        ensure!(
            path.starts_with('/')
                && path.to_ascii_lowercase().ends_with(".efi")
                && path.encode_utf16().count() <= 254
                && path[1..].split('/').all(|k| !k.is_empty()
                    && k != ".."
                    && k != "."
                    && !k.contains(':')
                    && !k.chars().any(char::is_control)),
            "请指定完整的 EFI 文件路径"
        );
        let a = crate::media::mapped(p, d.sector);
        let mut r = d.source.open(m)?;
        m.begin("校验 ESP 的启动文件", 0, false);
        let catalog = volumes::scan(
            &mut r,
            a.start,
            a.bytes,
            &volumes::ScanOptions {
                include_deleted: false,
                include_system: true,
                max_entries: 50000,
                ..Default::default()
            },
            &m.stop,
        )?;
        ensure!(
            !catalog.truncated && matches!(catalog.info.fs.as_str(), "FAT12" | "FAT16" | "FAT32"),
            "需要完整的 FAT 启动分区目录"
        );
        let mut choices = catalog
            .entries
            .iter()
            .filter(|e| !e.deleted && !e.is_dir && e.path.eq_ignore_ascii_case(&path));
        let e = choices.next().context("分区中未找到该 EFI 文件")?;
        ensure!(
            choices.next().is_none() && e.readable(),
            "启动路径重复或数据不可读"
        );
        let b = volumes::preview(&mut r, e, 65536, &m.stop)?;
        ensure!(b.len() >= 64 && b.starts_with(b"MZ"), "缺少 PE 文件头");
        let pe = u32at(&b, 0x3c) as usize;
        ensure!(
            pe >= 64
                && pe + 94 <= b.len()
                && &b[pe..pe + 4] == b"PE\0\0"
                && u16at(&b, pe + 4) == 0x8664
                && u16at(&b, pe + 20) >= 70
                && u16at(&b, pe + 24) == 0x20b
                && u16at(&b, pe + 24 + 68) == 10,
            "需要 x64 EFI 应用程序"
        );
        let file = utf16(&e.path.replace('/', "\\"));
        let mut nodes = vec![4, 1, 42, 0];
        nodes.extend_from_slice(&part.to_le_bytes());
        nodes.extend_from_slice(&p.start.to_le_bytes());
        nodes.extend_from_slice(&p.sectors.to_le_bytes());
        nodes.extend_from_slice(&pid.to_bytes_le());
        nodes.extend_from_slice(&[2, 2, 4, 4]);
        nodes.extend_from_slice(&u16::try_from(4 + file.len())?.to_le_bytes());
        nodes.extend_from_slice(&file);
        nodes.extend_from_slice(&[0x7f, 0xff, 4, 0]);
        let mut raw = 1u32.to_le_bytes().to_vec();
        raw.extend_from_slice(&u16::try_from(nodes.len())?.to_le_bytes());
        raw.extend_from_slice(&utf16(title));
        raw.extend_from_slice(&nodes);
        ensure!(self.entries.len() < 2040, "启动项过多");
        let id = (0..=u16::MAX)
            .find(|id| !self.entries.contains_key(id))
            .context("无可用的启动编号")?;
        m.check()?;
        self.entries.insert(id, parse_entry(id, &raw)?);
        self.order.push(id);
        Ok(id)
    }
    pub fn save_as(&self, source: &Path, output: &Path) -> Result<Self> {
        self.validate()?;
        let mut bytes = read_limited(source, LIMIT)?;
        ensure!(
            <[u8; 32]>::from(Sha256::digest(&bytes)) == self.digest,
            "变量文件已变化，请重新读取"
        );
        let store = Store::parse(&bytes)?;
        let mut wanted = BTreeMap::new();
        if !self.order.is_empty() {
            wanted.insert(
                "BootOrder".to_owned(),
                self.order.iter().flat_map(|n| n.to_le_bytes()).collect(),
            );
        }
        if let Some(v) = self.next {
            wanted.insert("BootNext".to_owned(), v.to_le_bytes().to_vec());
        }
        if let Some(v) = self.timeout {
            wanted.insert("Timeout".to_owned(), v.to_le_bytes().to_vec());
        }
        for (id, e) in &self.entries {
            wanted.insert(format!("Boot{id:04X}"), e.raw.clone());
        }
        store.replace(&mut bytes, &wanted)?;
        let check = Self::parse(&bytes)?;
        ensure!(
            check.entries == self.entries
                && check.order == self.order
                && check.next == self.next
                && check.timeout == self.timeout,
            "启动项回读不一致"
        );
        new_file(output, |out| {
            out.write_all(&bytes)?;
            out.sync_all()?;
            out.rewind()?;
            let mut actual = vec![0; bytes.len()];
            out.read_exact(&mut actual)?;
            ensure!(bytes == actual, "保存验证失败");
            Ok(check)
        })
    }
}
