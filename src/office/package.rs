//! Read Office Open XML relationships and values without extracting a ZIP.
mod opendoc;
use super::*;
use crate::preview::Display;
use quick_xml::{Reader, escape::unescape, events::Event};
use std::io::{Cursor, Read};
type Archive<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;
type Fields = BTreeMap<String, String>;
enum Node {
    Open(String, Fields),
    Close(String),
    Text(String),
}

fn part(z: &mut Archive<'_>, name: &str, remaining: &mut usize) -> Option<Vec<u8>> {
    if name.len() > 384
        || name.contains([':', '\\'])
        || name
            .split('/')
            .any(|s| s == ".." || s == "." || s.is_empty())
    {
        return None;
    }
    let file = z.by_name(name).ok()?;
    let n = usize::try_from(file.size()).ok()?;
    if n > *remaining || n > 6 << 20 || file.is_dir() || file.encrypted() {
        return None;
    }
    *remaining -= n;
    let mut data = Vec::with_capacity(n);
    file.take(n as u64 + 1).read_to_end(&mut data).ok()?;
    if data.len() == n { Some(data) } else { None }
}

fn walk(raw: &[u8], mut handler: impl FnMut(Node) -> Option<bool>) -> Option<()> {
    let mut xml = Reader::from_reader(raw);
    xml.config_mut().expand_empty_elements = true;
    let mut depth = 0usize;
    for _ in 0..900_000 {
        let node = match xml.read_event().ok()? {
            Event::Start(t) => {
                depth += 1;
                if depth > 64 || t.name().as_ref().len() > 160 {
                    return None;
                }
                let name = std::str::from_utf8(t.local_name().as_ref())
                    .ok()?
                    .to_owned();
                let mut attr = Fields::new();
                for a in t.attributes() {
                    let a = a.ok()?;
                    if a.key.as_ref().len() > 160 || a.value.len() > 16 << 10 || attr.len() >= 128 {
                        return None;
                    }
                    let key = std::str::from_utf8(a.key.as_ref()).ok()?.to_owned();
                    let value = unescape(std::str::from_utf8(&a.value).ok()?)
                        .ok()?
                        .into_owned();
                    attr.insert(key, value);
                }
                Node::Open(name, attr)
            }
            Event::End(e) => {
                depth = depth.checked_sub(1)?;
                Node::Close(
                    std::str::from_utf8(e.local_name().as_ref())
                        .ok()?
                        .to_owned(),
                )
            }
            Event::Text(e) => Node::Text(e.decode().ok()?.into_owned()),
            Event::CData(e) => Node::Text(e.decode().ok()?.into_owned()),
            Event::GeneralRef(e) => Node::Text(
                unescape(&format!("&{};", e.decode().ok()?))
                    .ok()?
                    .into_owned(),
            ),
            Event::DocType(_) => return None,
            Event::Eof => return (depth == 0).then_some(()),
            _ => continue,
        };
        if !handler(node)? {
            return Some(());
        }
    }
    None
}
fn rich_table(data: &[u8]) -> Option<Vec<String>> {
    let mut result = vec![];
    let mut current = String::new();
    let mut in_text = false;
    let mut phonetic = false;
    walk(data, |e| {
        match e {
            Node::Open(n, _) if n == "rPh" => phonetic = true,
            Node::Close(n) if n == "rPh" => phonetic = false,
            Node::Open(n, _) if n == "t" => in_text = true,
            Node::Close(n) if n == "t" => in_text = false,
            Node::Close(n) if n == "si" => {
                if result.len() >= 100_000 {
                    return None;
                }
                result.push(std::mem::take(&mut current));
            }
            Node::Text(t) if in_text && !phonetic => {
                current.push_str(&t);
                if current.len() > 128 << 10 {
                    return None;
                }
            }
            _ => (),
        }
        Some(true)
    })?;
    Some(result)
}
fn links(bytes: &[u8], folder: &str, component: &str) -> Option<Fields> {
    let mut map = Fields::new();
    walk(bytes, |e| {
        if let Node::Open(n, a) = e
            && n == "Relationship"
        {
            if a.get("TargetMode").is_some_and(|t| t != "Internal") {
                return Some(true);
            }
            if !a.get("Type")?.ends_with(component) {
                return Some(true);
            }
            let raw = a.get("Target")?;
            let target = if let Some(v) = raw.strip_prefix('/') {
                v.to_owned()
            } else {
                format!("{folder}/{raw}")
            };
            if !target.starts_with(&format!("{folder}/"))
                || target.contains("..")
                || target.contains([':', '\\'])
                || target.len() > 384
                || map.len() >= 8192
            {
                return None;
            }
            if map.insert(a.get("Id")?.clone(), target).is_some() {
                return None;
            }
        }
        Some(true)
    })?;
    Some(map)
}
fn relid(fields: &Fields) -> Option<&str> {
    fields
        .iter()
        .find(|(k, _)| k.ends_with(":id"))
        .map(|(_, v)| v.as_str())
}
fn coord(s: &str) -> Option<(u32, u16)> {
    let at = s.as_bytes().iter().position(|v| v.is_ascii_digit())?;
    if !(1..=3).contains(&at) {
        return None;
    }
    let mut col = 0u16;
    for &c in s.as_bytes().get(..at)? {
        if !c.is_ascii_alphabetic() {
            return None;
        }
        col = col * 26 + u16::from(c.to_ascii_uppercase() - b'A' + 1)
    }
    let row = s.get(at..)?.parse().ok()?;
    valid(row, col).then_some((row, col))
}
fn parse_sheet(book: &mut Book, raw: &[u8], labels: &[String]) -> Option<()> {
    let mut row = 0u32;
    let mut col = 0u16;
    let mut value = String::new();
    let mut kind = String::new();
    let (mut cell, mut inside, mut in_phonetic, mut formula, mut sheet_data) =
        (false, false, false, false, false);
    walk(raw, |e| {
        match e {
            Node::Open(n, _) if n == "sheetData" => sheet_data = true,
            Node::Close(n) if n == "sheetData" => return Some(false),
            Node::Open(n, a) if n == "row" && sheet_data => {
                row = if let Some(r) = a.get("r") {
                    r.parse().ok()?
                } else {
                    row.checked_add(1)?
                };
                col = 0;
            }
            Node::Open(n, a) if n == "c" && sheet_data => {
                if cell {
                    return None;
                }
                cell = true;
                formula = false;
                inside = false;
                in_phonetic = false;
                value.clear();
                if let Some(pos) = a.get("r") {
                    (row, col) = coord(pos)?
                } else {
                    col = col.checked_add(1)?
                }
                kind = a.get("t").cloned().unwrap_or_default();
            }
            Node::Open(n, _) if cell => match n.as_str() {
                "v" | "t" => inside = true,
                "rPh" => in_phonetic = true,
                "f" => formula = true,
                _ => (),
            },
            Node::Text(s) if cell && inside && !in_phonetic => {
                if value.len() + s.len() > 131072 {
                    return None;
                }
                value.push_str(&s)
            }
            Node::Close(n) if cell => match n.as_str() {
                "t" | "v" => inside = false,
                "rPh" => in_phonetic = false,
                "c" => {
                    let display = match kind.as_str() {
                        _ if formula && value.is_empty() => "〔无缓存〕",
                        "s" => labels.get(value.trim().parse::<usize>().ok()?)?.as_str(),
                        "b" => match value.as_str() {
                            "1" | "true" => "TRUE",
                            "0" | "false" => "FALSE",
                            _ => return None,
                        },
                        _ => &value,
                    };
                    book.put(row, col, display)?;
                    cell = false;
                }
                _ => (),
            },
            _ => (),
        }
        Some(!book.full())
    })?;
    if cell {
        return None;
    }
    Some(())
}
fn xlsx(z: &mut Archive<'_>, budget: &mut usize) -> Option<Display> {
    let rels = links(
        &part(z, "xl/_rels/workbook.xml.rels", budget)?,
        "xl",
        "/worksheet",
    )?;
    let workbook = part(z, "xl/workbook.xml", budget)?;
    let mut sheets = vec![];
    let mut limited = false;
    walk(&workbook, |node| {
        if let Node::Open(n, fields) = node
            && n == "sheet"
        {
            if sheets.len() == MAX_SHEETS {
                limited = true;
                return Some(false);
            }
            if let Some(path) = rels.get(relid(&fields)?) {
                let name = fields.get("name")?.clone();
                let hidden = fields.get("state").is_some_and(|s| s != "visible");
                sheets.push((name, hidden, path.clone()));
            }
        }
        Some(true)
    })?;
    let shared = if z.index_for_name("xl/sharedStrings.xml").is_some() {
        rich_table(&part(z, "xl/sharedStrings.xml", budget)?)?
    } else {
        vec![]
    };
    let mut book = Book::new("XLSX");
    book.limited = limited;
    for (name, hidden, path) in sheets {
        if book.full() {
            book.limited = true;
            break;
        }
        let Some(data) = part(z, &path, budget) else {
            book.limited = true;
            continue;
        };
        book.add(&name, hidden)?;
        parse_sheet(&mut book, &data, &shared)?;
    }
    book.finish()
}
fn paragraphs(xml: &[u8]) -> Option<String> {
    let mut text = String::new();
    let mut take = false;
    walk(xml, |node| {
        match node {
            Node::Open(n, _) => match n.as_str() {
                "t" => take = true,
                "br" | "cr" => text.push('\n'),
                "tab" => text.push('\t'),
                _ => (),
            },
            Node::Close(n) => match n.as_str() {
                "t" => take = false,
                "p" | "tr" => text.push('\n'),
                "tc" => text.push('\t'),
                _ => (),
            },
            Node::Text(v) if take => {
                let rem = 65536usize.saturating_sub(text.len());
                text.extend(v.chars().take(rem));
            }
            _ => (),
        }
        Some(text.len() < 65536)
    })?;
    Some(text)
}
fn pptx(z: &mut Archive<'_>, budget: &mut usize) -> Option<Display> {
    let rels = links(
        &part(z, "ppt/_rels/presentation.xml.rels", budget)?,
        "ppt",
        "/slide",
    )?;
    let mut slides = vec![];
    walk(&part(z, "ppt/presentation.xml", budget)?, |node| {
        if let Node::Open(n, f) = node
            && n == "sldId"
        {
            slides.push(rels.get(relid(&f)?)?.clone())
        }
        Some(slides.len() <= 64)
    })?;
    let mut text = String::new();
    for (i, filename) in slides.iter().take(64).enumerate() {
        if text.len() >= 60000 {
            break;
        }
        let Some(body) = part(z, filename, budget) else {
            break;
        };
        let s = paragraphs(&body)?;
        let num = i + 1;
        text.push_str(&format!("第 {num} 页\n"));
        text.push_str(s.trim());
        text.push_str("\n\n");
    }
    if text.is_empty() {
        return None;
    }
    if slides.len() > 64 || text.len() >= 60000 {
        text.push_str("…  仅显示部分文本")
    }
    Some(Display::Text(text))
}
pub(super) fn title(z: &mut Archive<'_>) -> Option<String> {
    let mut budget = 256 << 10;
    let body =
        part(z, "docProps/core.xml", &mut budget).or_else(|| part(z, "meta.xml", &mut budget))?;
    let mut value = String::new();
    let mut active = false;
    walk(&body, |n| {
        match n {
            Node::Open(k, _) if k == "title" => active = true,
            Node::Close(k) if k == "title" => return Some(false),
            Node::Text(s) if active => value.push_str(&s),
            _ => (),
        }
        Some(value.len() < 1024)
    })?;
    super::clean_title(&value)
}
pub fn open(z: &mut Archive<'_>) -> Option<Display> {
    let mut budget = 14 << 20;
    if z.index_for_name("content.xml").is_some() && z.index_for_name("mimetype").is_some() {
        return opendoc::open(z, &mut budget);
    }
    if z.index_for_name("xl/workbook.xml").is_some() {
        return xlsx(z, &mut budget);
    }
    if z.index_for_name("ppt/presentation.xml").is_some() {
        return pptx(z, &mut budget);
    }
    let body = part(z, "word/document.xml", &mut budget)?;
    paragraphs(&body)
        .filter(|s| !s.trim().is_empty())
        .map(Display::Text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worksheet() {
        let labels=rich_table(br#"<sst><si><r><t>Report &amp; </t></r><r><t>cost</t></r><rPh><t>omit</t></rPh></si></sst>"#).unwrap();
        let mut book = Book::new("XLSX");
        book.add("test", false).unwrap();
        parse_sheet(&mut book,br#"<worksheet><sheetData><row r="4"><c r="B4" t="s"><v>0</v></c><c t="inlineStr"><is><t>hello</t></is></c><c r="Y4"><f>2+4</f><v>6</v></c></row></sheetData></worksheet>"#,&labels).unwrap();
        assert_eq!(book.sheets[0].rows[&4][&2], "Report & cost");
        assert_eq!(book.sheets[0].rows[&4][&3], "hello");
        assert_eq!(book.sheets[0].rows[&4][&25], "6");
        for name in ["AB0", "XFE1", "a4b", "A1048577", "111", "Z", "=2"] {
            assert!(coord(name).is_none())
        }
        assert_eq!(coord("xfd1048576"), Some((1048576, 16384)));
    }
    #[test]
    fn ignore_external() {
        let rel=links(br#"<Relationships><Relationship Id="r1" TargetMode="External" Target="external" Type="urn/worksheet"/></Relationships>"#,"xl","/worksheet").unwrap();
        assert!(rel.is_empty());
        assert!(
            links(
                br#"<Relationship Id="r1" Target="../outside" Type="urn/worksheet"/>"#,
                "xl",
                "/worksheet"
            )
            .is_none()
        );
        assert!(
            paragraphs(br#"<!DOCTYPE doc><w:document><w:t>not processed</w:t></w:document>"#)
                .is_none()
        );
    }
}
