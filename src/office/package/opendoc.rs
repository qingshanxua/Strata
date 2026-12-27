//! OpenDocument previews. Only in-package XML, text and cached values are used.
//! Repeated cells/rows are bounded independently of their advertised counts.
use super::*;
fn attr<'a>(fields: &'a Fields, name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find_map(|(k, v)| (k.rsplit(':').next()? == name).then_some(v.as_str()))
}
fn repeat(a: &Fields, key: &str, max: u32) -> Option<u32> {
    let count = attr(a, key).unwrap_or("1").parse::<u32>().ok()?;
    (1..=max).contains(&count).then_some(count)
}
fn run_text(body: &mut String, e: Node, in_p: &mut bool, max: usize) -> Option<()> {
    match e {
        Node::Open(n, _) if n == "p" || n == "h" => {
            if !body.is_empty() {
                body.push('\n');
            }
            *in_p = true;
        }
        Node::Close(n) if n == "p" || n == "h" => *in_p = false,
        Node::Open(n, a) if *in_p && n == "s" => {
            let count = repeat(&a, "c", 8192)?;
            body.extend(std::iter::repeat_n(' ', count as usize));
        }
        Node::Open(n, _) if *in_p && n == "line-break" => body.push('\n'),
        Node::Open(n, _) if *in_p && n == "tab" => body.push('\t'),
        Node::Text(t) if *in_p => body.push_str(&t),
        _ => (),
    }
    (body.len() <= max).then_some(())
}
fn paragraphs(data: &[u8]) -> Option<Display> {
    let mut body = String::new();
    let (mut active, mut in_p) = (false, false);
    walk(data, |node| {
        match node {
            Node::Open(k, _) if k == "body" => active = true,
            Node::Close(k) if k == "body" => return Some(false),
            n if active => run_text(&mut body, n, &mut in_p, 512 << 10)?,
            _ => (),
        }
        Some(body.len() < 64 << 10)
    })?;
    if body.len() >= 64 << 10 {
        body.push_str("\n…  仅显示部分文本");
    }
    (!body.trim().is_empty()).then_some(Display::Text(body))
}
struct Cell {
    col: u32,
    count: u32,
    text: String,
    cached: String,
    in_p: bool,
}
fn spreadsheet(data: &[u8]) -> Option<Display> {
    let mut book = Book::new("ODS");
    let (mut inside, mut tab, mut in_row) = (false, false, false);
    let mut row = 1u32;
    let mut col = 1u32;
    let mut rows = 1;
    let (mut staged, mut emitted) = (0usize, 0usize);
    let mut cells = Vec::<Cell>::new();
    let mut active: Option<Cell> = None;
    walk(data, |event| {
        match event {
            Node::Open(n, _) if n == "spreadsheet" => inside = true,
            Node::Close(n) if n == "spreadsheet" => return Some(false),
            _ if !inside => (),
            Node::Open(n, a) if n == "table" => {
                if tab {
                    return None;
                }
                if book.sheets.len() >= MAX_SHEETS {
                    book.limited = true;
                    return Some(false);
                }
                book.add(
                    attr(&a, "name").unwrap_or(""),
                    attr(&a, "display") == Some("false"),
                )?;
                tab = true;
                row = 1;
            }
            Node::Close(n) if n == "table" => {
                if in_row {
                    return None;
                }
                tab = false;
            }
            Node::Open(n, a) if tab && n == "table-row" => {
                if in_row {
                    return None;
                }
                rows = repeat(&a, "number-rows-repeated", 1_048_576)?;
                col = 1;
                in_row = true;
                cells.clear();
                staged = 0;
            }
            Node::Open(n, a)
                if in_row && matches!(n.as_str(), "table-cell" | "covered-table-cell") =>
            {
                if active.is_some() {
                    return None;
                }
                let count = repeat(&a, "number-columns-repeated", 1_048_576)?;
                let cached = [
                    "string-value",
                    "date-value",
                    "time-value",
                    "boolean-value",
                    "value",
                ]
                .into_iter()
                .find_map(|v| attr(&a, v))
                .unwrap_or("")
                .to_owned();
                active = Some(Cell {
                    col,
                    count,
                    cached,
                    text: String::new(),
                    in_p: false,
                });
                col = col.checked_add(count)?;
            }
            Node::Close(n)
                if in_row && matches!(n.as_str(), "table-cell" | "covered-table-cell") =>
            {
                let mut c = active.take()?;
                if c.text.is_empty() {
                    c.text = std::mem::take(&mut c.cached);
                }
                if !c.text.is_empty() {
                    staged = staged.checked_add(c.text.len() + c.cached.len())?;
                    if staged > MAX_TEXT {
                        return None;
                    }
                    if c.col > 16384 {
                        book.limited = true;
                    } else {
                        cells.push(c);
                    }
                }
            }
            Node::Close(n) if n == "table-row" && in_row => {
                if active.is_some() {
                    return None;
                }
                let end = row.checked_add(rows)?;
                if !cells.is_empty() {
                    if end > 1_048_577 {
                        book.limited = true;
                    }
                    'repeat: for i in row..end.min(1_048_577) {
                        if book.full() || book.sheets.last()?.rows.len() >= 1500 {
                            book.limited = true;
                            break;
                        }
                        for c in &cells {
                            let last = c.col.checked_add(c.count)?;
                            if last > 16385 {
                                book.limited = true;
                            }
                            for j in c.col..last.min(16385) {
                                emitted += 1;
                                if emitted > MAX_CELLS || book.full() {
                                    book.limited = true;
                                    break 'repeat;
                                }
                                book.put(i, j as u16, &c.text)?;
                            }
                        }
                    }
                }
                row = end;
                in_row = false;
            }
            node if active.is_some() => {
                let c = active.as_mut()?;
                run_text(&mut c.text, node, &mut c.in_p, 128 << 10)?;
            }
            _ => (),
        }
        Some(!book.full())
    })?;
    book.finish()
}
pub(super) fn open(z: &mut Archive<'_>, budget: &mut usize) -> Option<Display> {
    let mime = part(z, "mimetype", budget)?;
    let body = part(z, "content.xml", budget)?;
    match &mime[..] {
        b"application/vnd.oasis.opendocument.spreadsheet" => spreadsheet(&body),
        b"application/vnd.oasis.opendocument.text"
        | b"application/vnd.oasis.opendocument.presentation"
        | b"application/vnd.oasis.opendocument.graphics" => paragraphs(&body),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_values_and_cached_formula() {
        let doc=br#"<spreadsheet><table table:name="One"><table-row table:number-rows-repeated="2"><table-cell table:number-columns-repeated="2"><p>A<s text:c="2"/>B</p></table-cell><covered-table-cell/><table-cell office:value="42" table:formula="of:=20+22"/></table-row><table-row table:number-rows-repeated="20"/><table-row><table-cell><p>last</p></table-cell></table-row></table></spreadsheet>"#;
        let Display::Sheet(book) = spreadsheet(doc).unwrap() else {
            panic!()
        };
        let rows = &book.sheets[0].rows;
        assert_eq!(rows[&1][&1], "A  B");
        assert_eq!(rows[&2][&2], "A  B");
        assert_eq!(rows[&2][&4], "42");
        assert_eq!(rows[&23][&1], "last");
    }
    #[test]
    fn repetitions_capped_and_text_only() {
        let doc=br#"<spreadsheet><table><table-row table:number-rows-repeated="1048576"><table-cell table:number-columns-repeated="16384"><p>x</p></table-cell></table-row></table></spreadsheet>"#;
        let Display::Sheet(book) = spreadsheet(doc).unwrap() else {
            panic!()
        };
        assert!(book.limited && book.total == MAX_CELLS);
        let data =
            br#"<document><p>ignored</p><body><p>record<tab/>set</p><p>next</p></body></document>"#;
        let Display::Text(t) = paragraphs(data).unwrap() else {
            panic!()
        };
        assert_eq!(t, "record\tset\nnext");
    }
}
