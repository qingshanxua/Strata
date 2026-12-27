//! Bounded interpreter for the menu-related subset of an offline BCD.
//! No live registry, firmware API, or boot configuration utility is invoked.
use crate::flow::{hex, new_file, read_limited};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Seek, Write},
    ops::Range,
    path::Path,
};

const MANAGER: &str = "{9dea862c-5cdd-4e70-acc1-f32b344d4795}";
const CAP: usize = 16 << 20;
const DESCRIPTION: u32 = 0x12000004;
const LOADER: u32 = 0x12000002;
const TIMEOUT: u32 = 0x25000004;
const ORDER: u32 = 0x24000001;
const DEFAULT: u32 = 0x23000003;
const DEVICE: u32 = 0x11000001;
const WINPE: u32 = 0x26000022;
const SYSTEM: u32 = 0x22000002;
const LANG: u32 = 0x12000005;
fn get(v: &[u8], p: usize, n: usize) -> Result<&[u8]> {
    v.get(p..p.checked_add(n).context("长度溢出")?)
        .context("BCD 数据不完整")
}
fn w(v: &[u8], p: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(get(v, p, 2)?.try_into()?))
}
fn d(v: &[u8], p: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(get(v, p, 4)?.try_into()?))
}
fn unicode(bytes: &[u8]) -> Result<String> {
    ensure!(bytes.len().is_multiple_of(2), "BCD 文本有残缺字节");
    Ok(String::from_utf16(
        &bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect::<Vec<_>>(),
    )?)
}
fn key_name(v: &[u8], start: usize, n: usize, ascii: bool) -> Result<String> {
    ensure!(n <= 1024, "BCD 键名过长");
    let data = get(v, start, n)?;
    if ascii {
        ensure!(data.is_ascii(), "BCD 的压缩键名含非 ASCII 字符");
        Ok(std::str::from_utf8(data)?.to_owned())
    } else {
        unicode(data)
    }
}
#[derive(Clone, Debug)]
struct Slot {
    kind: u32,
    data: Range<usize>,
    size_at: usize,
    inline: bool,
}
impl Slot {
    fn value<'a>(&self, b: &'a [u8]) -> &'a [u8] {
        &b[self.data.clone()]
    }
    fn text(&self, b: &[u8], multi: bool) -> Result<String> {
        ensure!(
            self.kind == if multi { 7 } else { 1 },
            "BCD 的文本类型与元素不匹配"
        );
        let s = unicode(self.value(b))?;
        ensure!(s.ends_with('\0'), "BCD 文本缺少结束标记");
        let s = s.trim_end_matches('\0');
        ensure!(multi || !s.contains('\0'), "BCD 文本含嵌入式空字符");
        Ok(s.to_string())
    }
    fn integer(&self, b: &[u8]) -> Result<u64> {
        let data = self.value(b);
        ensure!(
            matches!(self.kind, 3 | 4 | 11) && (1..=8).contains(&data.len()),
            "BCD 的数字长度或类型无效"
        );
        Ok(data.iter().rev().fold(0, |n, &x| (n << 8) | u64::from(x)))
    }
    fn write_string(&self, b: &mut [u8], s: &str, shorten: bool) -> Result<()> {
        ensure!(!self.inline, "仅调整独立的 BCD 字符串");
        let data = s
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        ensure!(
            data.len() <= self.data.len() && (shorten || data.len() == self.data.len()),
            "新名称超过原有字段容量，或列表编码与原值不符"
        );
        let k = data.len() as u32;
        let buf = &mut b[self.data.clone()];
        buf.fill(0);
        buf[..data.len()].copy_from_slice(&data);
        b[self.size_at..self.size_at + 4].copy_from_slice(&k.to_le_bytes());
        Ok(())
    }
}
struct Hive<'a> {
    data: &'a [u8],
    cells: BTreeMap<u32, Range<usize>>,
    root: u32,
}
impl<'a> Hive<'a> {
    fn from(data: &'a [u8]) -> Result<Self> {
        ensure!(
            (8192..=CAP).contains(&data.len()) && data.starts_with(b"regf"),
            "请选择完整的离线 BCD 文件"
        );
        ensure!(
            d(data, 4)? == d(data, 8)?,
            "文件有未合并的事务。请使用干净的 BCD 备份"
        );
        ensure!(
            d(data, 20)? == 1
                && matches!(d(data, 24)?, 3..=5)
                && d(data, 28)? == 0
                && d(data, 32)? == 1,
            "不支持此 BCD 存储版本"
        );
        let mut sum = 0;
        for i in (0..508).step_by(4) {
            sum ^= d(data, i)?;
        }
        sum = match sum {
            0 => 1,
            u32::MAX => u32::MAX - 1,
            _ => sum,
        };
        ensure!(sum == d(data, 508)?, "BCD 文件头校验失败");
        let limit = 4096 + d(data, 40)? as usize;
        ensure!(
            limit <= data.len() && limit.is_multiple_of(4096) && limit > 4096,
            "BCD 存储长度异常"
        );
        let mut cells = BTreeMap::new();
        let mut base = 4096;
        while base < limit {
            ensure!(
                get(data, base, 4)? == b"hbin" && d(data, base + 4)? as usize == base - 4096,
                "BCD 数据块位置不符"
            );
            let len = d(data, base + 8)? as usize;
            ensure!(
                len > 0 && len.is_multiple_of(4096) && len <= limit - base,
                "BCD 数据块大小无效"
            );
            let mut p = base + 32;
            while p < base + len {
                let val = d(data, p)? as i32;
                let n = val.unsigned_abs() as usize;
                ensure!(
                    n >= 8 && n.is_multiple_of(8) && n <= base + len - p,
                    "BCD 数据单元边界无效"
                );
                if val < 0 {
                    ensure!(cells.len() < 160_000, "BCD 数据单元超出限制");
                    cells.insert((p - 4096) as u32, p + 4..p + n);
                }
                p += n;
            }
            base += len;
        }
        Ok(Self {
            data,
            cells,
            root: d(data, 36)?,
        })
    }
    fn span(&self, id: u32) -> Result<Range<usize>> {
        self.cells.get(&id).cloned().context("BCD 引用的单元未分配")
    }
    fn cell(&self, id: u32) -> Result<&'a [u8]> {
        Ok(&self.data[self.span(id)?])
    }
    fn key(&self, id: u32) -> Result<&'a [u8]> {
        let b = self.cell(id)?;
        ensure!(b.starts_with(b"nk") && b.len() >= 76, "BCD 键记录无效");
        Ok(b)
    }
    fn list(&self, id: u32, root: bool, out: &mut Vec<u32>, limit: usize) -> Result<()> {
        let b = self.cell(id)?;
        let sig = get(b, 0, 2)?;
        let stride = match sig {
            b"ri" if root => 4,
            b"li" => 4,
            b"lf" | b"lh" => 8,
            _ => bail!("BCD 子键索引类型无效"),
        };
        let n = w(b, 2)? as usize;
        ensure!(n > 0 && n <= limit, "BCD 子键数量异常");
        for i in 0..n {
            let child = d(b, 4 + stride * i)?;
            if sig == b"ri" {
                self.list(child, false, out, limit)?
            } else {
                ensure!(out.len() < limit, "BCD 子键索引重复");
                out.push(child)
            }
        }
        Ok(())
    }
    fn children(&self, id: u32, limit: usize) -> Result<BTreeMap<String, u32>> {
        let key = self.key(id)?;
        let n = d(key, 20)? as usize;
        ensure!(n <= limit, "BCD 索引数量超限");
        let mut map = BTreeMap::new();
        if n > 0 {
            let mut refs = Vec::with_capacity(n);
            self.list(d(key, 28)?, true, &mut refs, n)?;
            ensure!(refs.len() == n, "BCD 实际子键数不符");
            for child in refs {
                let v = self.key(child)?;
                ensure!(d(v, 16)? == id, "BCD 子键的上级不符");
                let name =
                    key_name(v, 76, w(v, 72)? as usize, w(v, 2)? & 32 != 0)?.to_ascii_lowercase();
                ensure!(map.insert(name, child).is_none(), "BCD 子键重名");
            }
        }
        Ok(map)
    }
    fn element(&self, id: u32) -> Result<Slot> {
        let key = self.key(id)?;
        ensure!(d(key, 36)? == 1, "BCD 元素的值数量异常");
        let val = d(self.cell(d(key, 40)?)?, 0)?;
        let v = self.cell(val)?;
        ensure!(
            v.starts_with(b"vk")
                && key_name(v, 20, w(v, 2)? as usize, w(v, 16)? & 1 != 0)?
                    .eq_ignore_ascii_case("Element"),
            "BCD 元素值无效"
        );
        let field = self.span(val)?.start + 4;
        let raw = d(v, 4)?;
        let inline = raw & 0x80000000 != 0;
        let n = (raw & 0x7fffffff) as usize;
        ensure!((1..=16344).contains(&n), "BCD 元素为空或跨多个单元");
        let storage = if inline {
            field + 4..field + 8
        } else {
            self.span(d(v, 8)?)?
        };
        ensure!(n <= storage.len(), "BCD 元素超出单元范围");
        Ok(Slot {
            kind: d(v, 12)?,
            size_at: field,
            data: storage.start..storage.start + n,
            inline,
        })
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub loader: String,
    pub language: String,
    pub system: String,
    pub winpe: bool,
    pub image_hint: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Menu {
    pub sha256: String,
    pub count: usize,
    pub timeout: Option<u64>,
    pub default: Option<String>,
    pub order: Vec<String>,
    pub items: Vec<Item>,
}
impl Menu {
    pub fn item(&self, id: &str) -> Option<&Item> {
        self.items
            .iter()
            .find(|obj| obj.id.eq_ignore_ascii_case(id))
    }
}
#[derive(Clone, Default, Debug)]
pub struct Changes {
    pub timeout: Option<u64>,
    pub default: Option<String>,
    pub order: Option<Vec<String>>,
    pub rename: Option<(String, String)>,
}
fn guid(s: &str) -> Result<String> {
    let val = uuid::Uuid::parse_str(s)?;
    let id = val.braced().to_string();
    ensure!(s.eq_ignore_ascii_case(&id), "BCD 对象标识格式无效");
    Ok(id)
}
// Device records have multiple encodings. Offer a display hint only and never
// resolve a path or mount any image named by a record.
fn image_hint(b: &[u8]) -> Option<String> {
    let wide = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect::<Vec<_>>();
    for text in wide.split(|&x| x < 32) {
        if !(5..=1024).contains(&text.len()) {
            continue;
        }
        let Ok(s) = String::from_utf16(text) else {
            continue;
        };
        if [".wim", ".vhd", ".vhdx"]
            .iter()
            .any(|suffix| s.to_ascii_lowercase().ends_with(suffix))
            && let Some(i) = s.find('\\')
        {
            return Some(s[i..].to_owned());
        }
    }
    None
}
type Index = BTreeMap<String, BTreeMap<u32, Slot>>;
fn parse(b: &[u8]) -> Result<(Menu, Index)> {
    let hive = Hive::from(b)?;
    let objects = *hive
        .children(hive.root, 32)?
        .get("objects")
        .context("未找到 BCD Objects")?;
    let ids = hive.children(objects, 1024)?;
    let mut menu = Menu {
        sha256: hex(&Sha256::digest(b)),
        count: ids.len(),
        timeout: None,
        default: None,
        order: vec![],
        items: vec![],
    };
    let mut index = Index::new();
    let mut seen = BTreeSet::new();
    let mut total = 0usize;
    for (name, key) in ids {
        let id = guid(&name)?;
        let children = hive.children(key, 32)?;
        let Some(&elements) = children.get("elements") else {
            continue;
        };
        let mut slots = BTreeMap::new();
        for (tag, rec) in hive.children(elements, 512)? {
            let Ok(tag) = u32::from_str_radix(&tag, 16) else {
                continue;
            };
            if !matches!(
                tag,
                DESCRIPTION | LOADER | TIMEOUT | ORDER | DEFAULT | DEVICE | WINPE | SYSTEM | LANG
            ) {
                continue;
            }
            let slot = hive.element(rec)?;
            ensure!(seen.insert(slot.data.start), "BCD 多个元素复用同一数据单元");
            total += slot.data.len();
            ensure!(total <= CAP, "BCD 数据总量超限");
            ensure!(slots.insert(tag, slot).is_none(), "BCD 元素重名");
        }
        let text = |tag| -> Result<String> {
            Ok(slots
                .get(&tag)
                .map(|s| s.text(b, false))
                .transpose()?
                .unwrap_or_default())
        };
        if id == MANAGER {
            menu.timeout = slots.get(&TIMEOUT).map(|s| s.integer(b)).transpose()?;
            if let Some(s) = slots.get(&DEFAULT) {
                menu.default = Some(guid(&s.text(b, false)?)?)
            }
            if let Some(s) = slots.get(&ORDER) {
                for entry in s.text(b, true)?.split('\0').filter(|s| !s.is_empty()) {
                    menu.order.push(guid(entry)?)
                }
                let set = menu.order.iter().collect::<BTreeSet<_>>();
                ensure!(set.len() == menu.order.len(), "启动菜单含重复项");
            }
        }
        let entry = Item {
            id: id.clone(),
            title: text(DESCRIPTION)?,
            loader: text(LOADER)?,
            language: text(LANG)?,
            system: text(SYSTEM)?,
            winpe: slots
                .get(&WINPE)
                .map(|s| s.integer(b))
                .transpose()?
                .is_some_and(|n| n != 0),
            image_hint: slots.get(&DEVICE).and_then(|s| image_hint(s.value(b))),
        };
        if !entry.title.is_empty() || !entry.loader.is_empty() || entry.image_hint.is_some() {
            menu.items.push(entry)
        }
        index.insert(id, slots);
    }
    ensure!(
        index.contains_key(MANAGER) || !menu.items.is_empty(),
        "未找到可显示的 BCD 启动项"
    );
    Ok((menu, index))
}
pub fn read(path: &Path) -> Result<Menu> {
    Ok(parse(&read_limited(path, CAP)?)?.0)
}
pub fn update(path: &Path, previous: &Menu, change: &Changes, dest: &Path) -> Result<Menu> {
    let mut b = read_limited(path, CAP)?;
    let (mut expect, index) = parse(&b)?;
    ensure!(&expect == previous, "BCD 已变化，请重新加载");
    let manager = index.get(MANAGER).context("缺少 Windows 启动管理器")?;
    if let Some(n) = change.timeout {
        let slot = manager.get(&TIMEOUT).context("原文件没有等待时间字段")?;
        let len = slot.data.len();
        ensure!(
            n <= 999 && (len == 8 || n < (1u64 << (len * 8))),
            "等待时间超过原字段范围或 999 秒"
        );
        b[slot.data.clone()].copy_from_slice(&n.to_le_bytes()[..len]);
        expect.timeout = Some(n)
    }
    if let Some(id) = &change.default {
        let id = guid(id)?;
        ensure!(
            expect.order.contains(&id) && expect.item(&id).is_some(),
            "默认项必须是原列表中可识别的项目"
        );
        manager
            .get(&DEFAULT)
            .context("没有默认启动项字段")?
            .write_string(&mut b, &id, false)?;
        expect.default = Some(id)
    }
    if let Some(new) = &change.order {
        let ids = new
            .iter()
            .map(|item| guid(item))
            .collect::<Result<Vec<_>>>()?;
        let mut a = ids.clone();
        a.sort();
        let mut before = expect.order.clone();
        before.sort();
        ensure!(a == before && !a.is_empty(), "只允许调整现有启动项的顺序");
        let encoded = ids.join("\0") + "\0";
        manager
            .get(&ORDER)
            .context("没有启动顺序字段")?
            .write_string(&mut b, &encoded, false)?;
        expect.order = ids;
    }
    if let Some((id, title)) = &change.rename {
        let id = guid(id)?;
        let title = title.trim();
        ensure!(
            expect.order.contains(&id)
                && !title.is_empty()
                && !title.chars().any(|c| c.is_control()),
            "请选择可识别的启动项，填写有效名称"
        );
        ensure!(
            !expect.items.iter().any(|other| other.id != id
                && expect.order.contains(&other.id)
                && other.title.trim().to_lowercase() == title.to_lowercase()),
            "已有同名的启动项"
        );
        let slot = index
            .get(&id)
            .and_then(|v| v.get(&DESCRIPTION))
            .context("该项没有标题字段")?;
        slot.write_string(&mut b, title, true)?;
        expect
            .items
            .iter_mut()
            .find(|e| e.id == id)
            .context("无此启动项")?
            .title = title.to_owned();
    }
    expect.sha256 = hex(&Sha256::digest(&b));
    ensure!(expect.sha256 != previous.sha256, "启动菜单没有变化");
    ensure!(parse(&b)?.0 == expect, "BCD 修改后结构不符");
    new_file(dest, |f| {
        f.write_all(&b)?;
        f.sync_all()?;
        f.rewind()?;
        let mut out = vec![];
        f.take((CAP + 1) as u64).read_to_end(&mut out)?;
        ensure!(b == out && parse(&out)?.0 == expect, "写出副本回读不符");
        Ok(expect)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bad_hives() {
        for n in [0, 4, 256, 4096, 8192, 16384] {
            let mut bytes = vec![0; n];
            if n >= 4 {
                bytes[..4].copy_from_slice(b"regf")
            }
            assert!(parse(&bytes).is_err());
        }
        assert_eq!(
            image_hint(
                &r"\Native Boot\Windows.vhdx"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>()
            ),
            Some(r"\Native Boot\Windows.vhdx".into())
        );
    }
}
