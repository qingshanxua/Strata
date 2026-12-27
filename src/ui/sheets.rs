use super::*;
use strata::office::{Book, column_name};

// Render only occupied rows, keeping their original spreadsheet coordinates.
pub(super) fn draw(ui: &mut Ui, t: Theme, b: &mut Book, width: f32, height: f32) {
    if b.sheets.is_empty() {
        return;
    }
    let before = b.active;
    ui.horizontal(|ui| {
        t.pill(ui, b.kind, t.green, t.mint);
        let title = |i: usize| {
            let sheet = &b.sheets[i];
            format!(
                "{}{}",
                sheet.name,
                if sheet.hidden { "   ·  隐藏" } else { "" }
            )
        };
        if b.sheets.len() > 1 {
            let shown = elide(ui.painter(), &title(before), &font(14.), 192.);
            eg::ComboBox::from_id_salt("book_sheet")
                .width(209.)
                .selected_text(shown)
                .show_ui(ui, |ui| {
                    for n in 0..b.sheets.len() {
                        let text = elide(ui.painter(), &title(n), &font(14.), 300.);
                        ui.selectable_value(&mut b.active, n, text);
                    }
                });
        } else {
            ui.label(strong(
                elide(ui.painter(), &title(0), &bold(14.), 185.),
                14.,
                t.text,
            ));
        }
        if b.active != before {
            b.selected = None;
            b.page = 0
        }
        let sheet = &b.sheets[b.active];
        t.tip(ui, format!("{} 行有数据", sheet.rows.len()));
        if b.limited {
            t.pill(ui, "部分预览", t.alert, t.warm)
        }
    });
    let sheet = &b.sheets[b.active];
    if sheet.rows.is_empty() {
        t.note(ui, "当前表没有可预览的数据。");
        return;
    }
    let keys: BTreeSet<_> = sheet
        .rows
        .values()
        .flat_map(|row| row.keys().copied())
        .collect();
    let Some(&last) = keys.last() else { return };
    let sparse = last as usize > keys.len() + 5;
    let cols = if sparse {
        keys.into_iter().collect::<Vec<_>>()
    } else {
        (1..=last).collect()
    };
    let gutter = 65.;
    let w = width - 12.;
    let per_page = (((w - gutter) / 115.) as usize).clamp(2, 8).min(cols.len());
    let pages = cols.len().div_ceil(per_page);
    b.page = b.page.min(pages - 1);
    if !b
        .selected
        .is_some_and(|(r, c)| sheet.rows.get(&r).is_some_and(|row| row.contains_key(&c)))
    {
        b.selected = sheet
            .rows
            .iter()
            .find_map(|(&r, row)| Some((r, *row.keys().next()?)));
    }
    let Some((r, c)) = b.selected else { return };
    let display = &sheet.rows[&r][&c];
    let single_line = |s: &str| s.replace(['\n', '\t'], "  ");
    ui.horizontal(|ui| {
        t.pill(ui, format!("{}{r}", column_name(c)), t.accent, t.tint);
        let reserve = if pages > 1 { 330. } else { 190. };
        let clipped = elide(
            ui.painter(),
            &single_line(display),
            &font(14.),
            width - reserve,
        );
        ui.label(txt(clipped, 14., t.text)).on_hover_text(display);
        right(ui, |ui| {
            if pages > 1 {
                if t.mini(ui, Icon::Right, "后面的列") && b.page + 1 < pages {
                    b.page += 1
                }
                t.tip(ui, format!("{} / {pages}", b.page + 1));
                if t.mini(ui, Icon::Left, "前面的列") {
                    b.page = b.page.saturating_sub(1)
                }
            }
            if t.mini(ui, Icon::Copy, "复制此格预览文本") {
                ui.ctx().copy_text(display.clone());
            }
        });
    });
    let cols = &cols[b.page * per_page..((b.page + 1) * per_page).min(cols.len())];
    let cell_w = (w - gutter) / per_page as f32;
    let row_h = 31.;
    let line = Stroke::new(1_f32, t.border);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.;
        let (head, _) = ui.allocate_exact_size(vec2(w, row_h), Sense::hover());
        let p = ui.painter();
        p.rect_filled(head, 5., t.low);
        label(
            p,
            head.left_center() + vec2(gutter * 0.5, 0.),
            Align2::CENTER_CENTER,
            "行",
            font(12.),
            t.muted,
        );
        for (j, &col) in cols.iter().enumerate() {
            let x = head.left() + gutter + cell_w * j as f32;
            let rect = Rect::from_min_size(pos2(x, head.top()), vec2(cell_w, row_h));
            if c == col {
                p.rect_filled(rect, 2., t.tint);
            }
            label(
                p,
                rect.center(),
                Align2::CENTER_CENTER,
                column_name(col),
                bold(13.),
                if c == col { t.accent } else { t.muted },
            );
            p.vline(x, rect.y_range(), line);
        }
        p.hline(head.x_range(), head.bottom(), line);
        ScrollArea::vertical()
            .id_salt(("sheet_rows", b.active, &sheet.name))
            .auto_shrink([false, true])
            .max_height((height - 140.).max(60.))
            .show_rows(ui, row_h, sheet.rows.len(), |ui, range| {
                for (index, (&row, values)) in sheet
                    .rows
                    .iter()
                    .enumerate()
                    .skip(range.start)
                    .take(range.len())
                {
                    let (area, _) = ui.allocate_exact_size(vec2(w, row_h), Sense::hover());
                    let p = ui.painter();
                    if row == r {
                        p.rect_filled(area, 0., t.tint.gamma_multiply(0.55));
                    } else if index % 2 != 0 {
                        p.rect_filled(area, 0., t.low);
                    }
                    label(
                        p,
                        area.left_center() + vec2(gutter * 0.5, 0.),
                        Align2::CENTER_CENTER,
                        row,
                        font(12.),
                        if row == r { t.accent } else { t.muted },
                    );
                    p.hline(area.x_range(), area.bottom(), line);
                    for (j, &col) in cols.iter().enumerate() {
                        let x = area.left() + gutter + cell_w * j as f32;
                        let cel = Rect::from_min_size(pos2(x, area.top()), vec2(cell_w, row_h));
                        p.vline(x, cel.y_range(), line);
                        let Some(value) = values.get(&col) else {
                            continue;
                        };
                        let resp = ui
                            .interact(cel, ui.id().with((row, col)), Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand);
                        let active = (r, c) == (row, col);
                        if active || resp.hovered() {
                            p.rect_filled(cel, 2., t.tint);
                        }
                        if active {
                            p.rect_stroke(
                                cel,
                                3.,
                                Stroke::new(1.4_f32, t.accent),
                                StrokeKind::Inside,
                            );
                        }
                        if resp.clicked() {
                            b.selected = Some((row, col))
                        }
                        let num = value.len() < 48 && value.parse::<f64>().is_ok();
                        let short = elide(p, &single_line(value), &font(13.5), cell_w - 19.);
                        if short != *value {
                            resp.on_hover_text(value);
                        }
                        let (origin, at) = if num {
                            (cel.right_center() - vec2(10., 0.), Align2::RIGHT_CENTER)
                        } else {
                            (cel.left_center() + vec2(10., 0.), Align2::LEFT_CENTER)
                        };
                        label(
                            p,
                            origin,
                            at,
                            short,
                            font(13.5),
                            if active { t.accent } else { t.text },
                        );
                    }
                }
            });
    });
    let hints = if matches!(b.kind, "CSV" | "TSV") {
        "点选单元格查看内容"
    } else {
        "公式仅显示已存结果，日期可能显示为序号"
    };
    t.tip(
        ui,
        format!(
            "{hints}  ·  {}  ·  保留原行列号",
            if sparse {
                "省略空行和空列"
            } else {
                "省略空行"
            }
        ),
    );
}
