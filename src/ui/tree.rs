use super::*;
use std::collections::HashMap;
use strata::browse::Item;

#[derive(Default)]
pub(super) struct Tree {
    // The single-level view for mounted drives is intentionally not recursive.
    children: HashMap<String, Vec<usize>>,
    open: BTreeSet<String>,
    rows: Vec<(usize, u8)>,
    focus: String,
    dirty: bool,
}
impl Tree {
    pub fn load(&mut self, items: &[Item]) {
        *self = Tree::default();
        for (i, item) in items
            .iter()
            .enumerate()
            .filter(|(_, x)| x.dir && !x.deleted)
        {
            if let Some((parent, _)) = item.path.rsplit_once('/') {
                self.children.entry(parent.to_owned()).or_default().push(i);
            }
        }
        for group in self.children.values_mut() {
            group.sort_by(|&a, &b| items[a].name.cmp(&items[b].name));
            group.dedup_by_key(|v| items[*v].path.as_str());
        }
        self.dirty = true;
    }
    pub fn present(&self) -> bool {
        !self.children.is_empty()
    }
    fn update(&mut self, dir: &str, items: &[Item]) {
        if dir != self.focus {
            self.focus = dir.to_owned();
            let mut parent = dir;
            while let Some((up, _)) = parent.rsplit_once('/') {
                self.open.insert(parent.to_owned());
                parent = up
            }
            self.dirty = true;
        }
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.rows.clear();
        let mut stack = vec![(usize::MAX, 0u8)];
        while let Some((i, depth)) = stack.pop() {
            self.rows.push((i, depth));
            let path = if i == usize::MAX { "" } else { &items[i].path };
            if depth < 64
                && (i == usize::MAX || self.open.contains(path))
                && let Some(list) = self.children.get(path)
            {
                stack.extend(list.iter().rev().map(|id| (*id, depth + 1)));
            }
        }
    }
    pub fn draw(
        &mut self,
        ui: &mut Ui,
        t: Theme,
        w: f32,
        h: f32,
        items: &[Item],
        dir: &str,
    ) -> Option<String> {
        self.update(dir, items);
        let mut choice = None;
        ui.set_width(w);
        let (title, _) = ui.allocate_exact_size(vec2(w, 30.), Sense::hover());
        ui.painter().rect_filled(title, 6, t.low);
        label(
            ui.painter(),
            pos2(title.min.x + 12., title.center().y),
            Align2::LEFT_CENTER,
            loc("目录"),
            font(12.5),
            t.muted,
        );
        ui.spacing_mut().item_spacing.y = 0.;
        ScrollArea::vertical()
            .auto_shrink([false, true])
            .max_height(h)
            .id_salt("folders")
            .show_rows(ui, 33., self.rows.len(), |ui, visible| {
                for (i, depth) in self.rows[visible].iter().copied() {
                    let (path, name) = if i == usize::MAX {
                        ("", "根目录")
                    } else {
                        (items[i].path.as_str(), items[i].name.as_str())
                    };
                    let active = path == dir;
                    let (r, res) = ui.allocate_exact_size(vec2(w, 33.), Sense::click());
                    let p = ui.painter();
                    if active || res.hovered() {
                        p.rect_filled(r.shrink2(vec2(2., 1.)), 7, if active { t.tint } else { t.low });
                    }
                    if active {
                        p.rect_filled(
                            Rect::from_center_size(pos2(r.left() + 4., r.center().y), vec2(3., 16.)),
                            1.5,
                            t.accent,
                        );
                    }
                    let x = r.left() + 14. + (depth.min(6) as f32) * 11.;
                    let y = r.center().y;
                    let branch = i != usize::MAX && self.children.contains_key(path);
                    if branch {
                        let glyph = if self.open.contains(path) { "▾" } else { "▸" };
                        label(
                            p,
                            pos2(x, y),
                            Align2::CENTER_CENTER,
                            glyph,
                            font(12.),
                            t.muted,
                        );
                    }
                    icon(
                        p,
                        if i == usize::MAX {
                            Icon::Drive
                        } else {
                            Icon::Files
                        },
                        pos2(x + 16., y),
                        16.,
                        if active { t.accent } else { t.muted },
                    );
                    let child_n = self.children.get(path).map_or(0, Vec::len);
                    let badge_space = if child_n > 0 && w > 170. { 26. } else { 0. };
                    clip(
                        p,
                        pos2(x + 31., y),
                        &loc(name),
                        13.,
                        active,
                        if active { t.accent } else { t.text },
                        (r.right() - x - 36. - badge_space).max(18.),
                    );
                    if badge_space > 0. {
                        label(
                            p,
                            pos2(r.right() - 8., y),
                            Align2::RIGHT_CENTER,
                            child_n,
                            font(11.),
                            t.muted,
                        );
                    }
                    if res.clicked() {
                        if branch
                            && res
                                .interact_pointer_pos()
                                .is_some_and(|point| point.x < x + 10.)
                        {
                            if !self.open.remove(path) {
                                self.open.insert(path.to_owned());
                            }
                            self.dirty = true;
                        } else {
                            choice = Some(path.to_owned())
                        }
                    }
                    res.on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(if path.is_empty() { "/" } else { path });
                }
            });
        choice
    }
}
