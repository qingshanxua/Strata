//! Small read-only Office previews. No process calls, external resources,
//! expression evaluation, format expansion or writes to the source.
mod binary;
mod package;
pub use binary::legacy;
pub use package::open;
use std::collections::BTreeMap;

pub struct Book {
    pub sheets: Vec<Sheet>,
    pub kind: &'static str,
    pub active: usize,
    pub selected: Option<(u32, u16)>,
    pub page: usize,
    pub limited: bool,
    total: usize,
    bytes: usize,
}
pub struct Sheet {
    pub name: String,
    pub rows: BTreeMap<u32, BTreeMap<u16, String>>,
    pub hidden: bool,
}
const MAX_SHEETS: usize = 16;
const MAX_CELLS: usize = 16000;
const MAX_TEXT: usize = 2 << 20;
const MAX_LABEL: usize = 1024;

pub fn column_name(mut n: u16) -> String {
    let mut text = String::new();
    while n > 0 {
        n -= 1;
        text.insert(0, (b'A' + (n % 26) as u8) as char);
        n /= 26
    }
    text
}
impl Book {
    fn new(kind: &'static str) -> Self {
        Self {
            sheets: vec![],
            kind,
            active: 0,
            selected: None,
            page: 0,
            limited: false,
            total: 0,
            bytes: 0,
        }
    }
    fn add(&mut self, name: &str, hidden: bool) -> Option<()> {
        if self.sheets.len() >= MAX_SHEETS {
            self.limited = true;
            return None;
        }
        let mut name = name
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect::<String>();
        if name.is_empty() {
            name = format!("工作表 {}", self.sheets.len() + 1)
        }
        self.sheets.push(Sheet {
            name,
            rows: BTreeMap::new(),
            hidden,
        });
        Some(())
    }
    fn full(&self) -> bool {
        self.total >= MAX_CELLS || self.bytes >= MAX_TEXT
    }
    fn put(&mut self, row: u32, col: u16, value: &str) -> Option<()> {
        if !valid(row, col) {
            return None;
        }
        if self.full() {
            self.limited = true;
            return Some(());
        }
        let sheet = self.sheets.last_mut()?;
        if sheet.rows.len() >= 1500 && !sheet.rows.contains_key(&row) {
            self.limited = true;
            return Some(());
        }
        let mut chars = value
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        let mut text = chars.by_ref().take(MAX_LABEL).collect::<String>();
        if chars.next().is_some() {
            text.push('…');
            self.limited = true
        }
        if !text.is_empty() {
            self.bytes += text.len();
            self.total += 1;
            if sheet
                .rows
                .entry(row)
                .or_default()
                .insert(col, text)
                .is_some()
            {
                return None;
            }
        }
        Some(())
    }
    fn finish(mut self) -> Option<crate::preview::Display> {
        if self.sheets.is_empty() || self.total == 0 {
            return None;
        }
        self.active = self
            .sheets
            .iter()
            .position(|s| !s.hidden && !s.rows.is_empty())
            .unwrap_or_default();
        self.limited |= self.full();
        Some(crate::preview::Display::Sheet(self))
    }
}

fn valid(row: u32, col: u16) -> bool {
    (1..=1_048_576).contains(&row) && (1..=16384).contains(&col)
}

pub fn delimited(data: &str, delimiter: char) -> Option<crate::preview::Display> {
    let mut book = Book::new(if delimiter == '\t' { "TSV" } else { "CSV" });
    book.add("数据", false)?;
    let mut row = 1u32;
    let mut col = 1u16;
    let mut field = String::new();
    let mut quotes = false;
    let mut it = data.chars().peekable();
    while let Some(ch) = it.next() {
        if book.full() || row > 1500 {
            book.limited = true;
            break;
        }
        match ch {
            '"' if quotes && it.peek() == Some(&'"') => {
                it.next();
                field.push('"')
            }
            '"' if quotes || field.is_empty() => quotes = !quotes,
            v if !quotes && (v == delimiter || v == '\n' || v == '\r') => {
                book.put(row, col, &field)?;
                field.clear();
                if v == delimiter {
                    col = col.checked_add(1)?
                } else {
                    if v == '\r' && it.peek() == Some(&'\n') {
                        it.next();
                    }
                    row += 1;
                    col = 1;
                }
            }
            _ => field.push(ch),
        }
        if field.len() > 65536 {
            return None;
        }
    }
    if quotes {
        return None;
    }
    if !field.is_empty() {
        book.put(row, col, &field)?
    }
    book.finish()
}

pub fn is_document(kind: &str) -> bool {
    matches!(
        kind,
        "doc"
            | "xls"
            | "ppt"
            | "docx"
            | "xlsx"
            | "pptx"
            | "docm"
            | "xlsm"
            | "pptm"
            | "odt"
            | "ods"
            | "odp"
            | "odg"
    )
}
fn clean_title(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut gap = false;
    let mut n = 0;
    for c in s.chars() {
        if c.is_alphanumeric() || matches!(c, '-' | '_' | '（' | '）' | '(' | ')' | '、') {
            if gap && !out.is_empty() {
                out.push(' ')
            }
            out.push(c);
            gap = false;
            n += 1;
            if n == 36 {
                break;
            }
        } else {
            gap = true
        }
    }
    if out.chars().filter(|c| c.is_alphanumeric()).count() < 2
        || !out.chars().any(char::is_alphabetic)
    {
        return None;
    }
    let t = out.trim_matches([' ', '-', '_']);
    let low = t.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "untitled"
            | "microsoft word"
            | "title"
            | "true"
            | "false"
            | "无缓存"
            | "无标题"
            | "文档"
            | "工作表"
    ) {
        return None;
    }
    Some(t.to_owned())
}
/// A content-derived label for a contiguous candidate, never an assertion
/// that the original path survived. Always append the physical byte offset.
pub fn suggest(data: &[u8], kind: &str, offset: u64) -> Option<String> {
    use crate::preview::Display;
    let build = |title: String| format!("{title}_{offset:012X}.{kind}");
    if !is_document(kind) || data.len() > 32 << 20 {
        return None;
    }
    let displayed = if !matches!(kind, "doc" | "xls" | "ppt") {
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(data)).ok()?;
        if z.len() > 100000 {
            return None;
        }
        if let Some(named) = package::title(&mut z) {
            return Some(build(named));
        }
        open(&mut z)?
    } else {
        legacy(data, kind)?
    };
    match displayed {
        Display::Sheet(b) => {
            let sheet = b.sheets.get(b.active)?;
            if !sheet.name.to_ascii_lowercase().starts_with("sheet")
                && !sheet.name.starts_with("工作表")
                && let Some(s) = clean_title(&sheet.name)
            {
                return Some(build(s));
            }
            sheet
                .rows
                .values()
                .take(5)
                .flat_map(|r| r.values())
                .take(24)
                .find_map(|s| clean_title(s))
                .map(build)
        }
        Display::Text(txt) => txt
            .lines()
            .skip(usize::from(kind == "ppt"))
            .take(32)
            .filter(|l| {
                !(matches!(kind, "pptx" | "pptm") && l.starts_with("第 ") && l.ends_with(" 页"))
            })
            .find_map(clean_title)
            .map(build),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::Display;
    #[test]
    fn title_safety() {
        assert_eq!(
            clean_title(r"..\你好/TEST.pdf:Z").as_deref(),
            Some("你好 TEST pdf Z")
        );
        assert_eq!(
            clean_title("\u{202e}foo\u{202c}.exe").as_deref(),
            Some("foo exe")
        );
        assert!(clean_title("???***").is_none());
        assert!(clean_title("512468").is_none());
        assert!(suggest(&[], "exe", 0).is_none());
    }
    #[test]
    fn csv_cells() {
        let Some(Display::Sheet(b)) =
            delimited("a,b,c\r\n\"A,b\",,\"中文\"\"列\"\n1,\"两\n行\",3", ',')
        else {
            panic!()
        };
        let s = &b.sheets[0].rows;
        assert_eq!(s[&2][&1], "A,b");
        assert_eq!(s[&2][&3], "中文\"列");
        assert!(!s[&2].contains_key(&2));
        assert_eq!(s[&3][&2], "两\n行");
        assert_eq!(&column_name(27), "AA");
        assert_eq!(&column_name(16384), "XFD");
        assert!(delimited("a,\"broken", ',').is_none());
    }
}
