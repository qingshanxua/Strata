//! Lazy cover grid. No disk-wide scan, disk cache, autoplay or Shell extension.
use super::*;
use std::collections::BTreeMap;

struct Work {
    index: usize,
    meter: Meter,
    receiver: Receiver<Option<image::RgbaImage>>,
}
impl Drop for Work {
    fn drop(&mut self) {
        self.meter.stop.store(true, Ordering::Relaxed)
    }
}
#[derive(Default)]
pub(super) struct Tiles {
    pub on: bool,
    pending: Option<Work>,
    textures: BTreeMap<usize, Option<TextureHandle>>,
    order: VecDeque<usize>,
}
fn extension(v: &Item) -> String {
    if v.dir {
        String::new()
    } else {
        v.name.rsplit_once('.').map_or_else(String::new, |p| {
            p.1.chars().take(8).collect::<String>().to_ascii_lowercase()
        })
    }
}
fn film(ext: &str) -> bool {
    matches!(
        ext,
        "mp4"
            | "mov"
            | "avi"
            | "m4v"
            | "3gp"
            | "mkv"
            | "webm"
            | "lrv"
            | "lrf"
            | "osv"
            | "m2p"
            | "mpg"
            | "mpeg"
    )
}
fn visible(v: &Item, ext: &str) -> bool {
    !v.dir
        && v.readable()
        && (1..=32 << 20).contains(&v.size)
        && (film(ext)
            || matches!(
                ext,
                "png"
                    | "jpg"
                    | "jpeg"
                    | "jpe"
                    | "bmp"
                    | "gif"
                    | "ico"
                    | "webp"
                    | "tiff"
                    | "tif"
                    | "jxr"
                    | "wdp"
                    | "hdp"
                    | "heic"
                    | "heif"
                    | "avif"
                    | "pdf"
                    | "cr2"
                    | "cr3"
                    | "nef"
                    | "arw"
                    | "dng"
                    | "orf"
                    | "rw2"
                    | "raf"
                    | "pef"
            ))
}
impl Tiles {
    pub fn waiting(&self) -> bool {
        self.pending.is_some()
    }
    fn request(&mut self, idx: usize, disk: &Media, item: &Item, ctx: &eg::Context) {
        if self.pending.is_some() || self.textures.contains_key(&idx) {
            return;
        }
        let ctx = ctx.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let meter = Meter::default();
        let m = meter.clone();
        let d = disk.clone();
        let src = item.clone();
        let _ = std::thread::Builder::new()
            .name("strata-cover".into())
            .spawn(move || {
                let im = src.tile_pixels(&d, &m).ok();
                if sender.send(im).is_ok() {
                    ctx.request_repaint()
                }
            });
        self.pending = Some(Work {
            index: idx,
            meter,
            receiver,
        });
    }
    fn poll(&mut self, ctx: &eg::Context) {
        let Some(work) = self.pending.as_ref() else {
            return;
        };
        let (idx, result) = (work.index, work.receiver.try_recv());
        if matches!(result, Err(mpsc::TryRecvError::Empty)) {
            ctx.request_repaint_after(Duration::from_millis(80));
            return;
        }
        let texture = result.ok().flatten().map(|image| {
            let size = [image.width() as usize, image.height() as usize];
            ctx.load_texture(
                format!("cover-{idx}"),
                ColorImage::from_rgba_unmultiplied(size, image.as_raw()),
                TextureOptions::LINEAR,
            )
        });
        self.pending = None;
        self.textures.insert(idx, texture);
        self.order.push_back(idx);
        if self.order.len() > 96
            && let Some(expired) = self.order.pop_front()
        {
            self.textures.remove(&expired);
        }
    }
}

impl Browser {
    pub fn preparing_tiles(&self) -> bool {
        self.tiles.on && self.tiles.waiting()
    }
    pub fn snapshot_grid(&mut self) {
        self.tiles.on = true;
        self.all = true;
        self.invalid = true;
    }
    pub(super) fn grid(
        &mut self,
        ui: &mut Ui,
        t: Theme,
        d: &Media,
        l: &Listing,
        loading: bool,
    ) -> Option<(usize, usize)> {
        self.tiles.poll(ui.ctx());
        if self.filtered.is_empty() {
            t.tip(ui, "此范围没有匹配的文件记录。");
            return None;
        }
        let mut action = None;
        let width = ui.available_width().max(110.);
        let columns = ((width / 145.).floor() as usize).clamp(1, 10);
        let cell = (width - 11.) / columns as f32;
        let height = (ui.ctx().screen_rect().height() - ui.cursor().top() - 46.).clamp(180., 620.);
        let rows = self.filtered.len().div_ceil(columns);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            ScrollArea::vertical()
                .id_salt("entries_cover_grid")
                .max_height(height)
                .auto_shrink([false, true])
                .show_rows(ui, 150., rows, |ui, range| {
                    for row in range {
                        let (strip, _) =
                            ui.allocate_exact_size(vec2(width - 11., 150.), Sense::hover());
                        for col in 0..columns {
                            let Some(&idx) = self.filtered.get(row * columns + col) else {
                                break;
                            };
                            let item = &l.rows[idx];
                            let checked = self.mark.contains(&idx);
                            let rect = Rect::from_min_size(
                                strip.min + vec2(cell * col as f32 + 3., 3.),
                                vec2(cell - 6., 142.),
                            );
                            if !ui.is_rect_visible(rect) {
                                continue;
                            }
                            let response =
                                ui.interact(rect, ui.id().with(("cover", idx)), Sense::click());
                            let pad = rect.min + vec2(7., 7.);
                            let stage = Rect::from_min_size(pad, vec2(rect.width() - 14., 87.));
                            let txtpos = pos2(rect.left() + 10., rect.bottom() - 33.);
                            let p = ui.painter();
                            let active = response.hovered() || checked;
                            p.rect_filled(rect, 9, if checked { t.tint } else { t.card });
                            p.rect_stroke(
                                rect,
                                9,
                                Stroke::new(
                                    if active { 1.4_f32 } else { 0.8_f32 },
                                    if active { t.accent } else { t.border },
                                ),
                                StrokeKind::Inside,
                            );
                            let ext = extension(item);
                            let can_load = visible(item, &ext);
                            if loading && can_load {
                                self.tiles.request(idx, d, item, ui.ctx())
                            }
                            let video = film(&ext);
                            let shade = if item.deleted {
                                t.warm
                            } else if item.dir {
                                t.tint
                            } else if matches!(ext.as_str(), "csv" | "xls" | "xlsx" | "ods") {
                                t.mint
                            } else {
                                t.low
                            };
                            let ink = if item.deleted {
                                t.alert
                            } else if item.dir {
                                t.accent
                            } else if matches!(ext.as_str(), "csv" | "xls" | "xlsx" | "ods") {
                                t.green
                            } else {
                                t.muted
                            };
                            p.rect_filled(stage, 5, shade);
                            if let Some(Some(tex)) = self.tiles.textures.get(&idx) {
                                let original = tex.size_vec2();
                                let scale =
                                    (stage.width() / original.x).min(stage.height() / original.y);
                                let dest = Rect::from_center_size(stage.center(), original * scale);
                                p.image(
                                    tex.id(),
                                    dest,
                                    Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
                                    Color32::WHITE,
                                );
                                if video {
                                    let pt = pos2(stage.right() - 13., stage.bottom() - 13.);
                                    p.circle_filled(pt, 10., Color32::from_black_alpha(154));
                                    icon(p, Icon::Play, pt, 12., Color32::WHITE)
                                }
                            } else if can_load
                                && self.tiles.pending.as_ref().is_some_and(|w| w.index == idx)
                            {
                                label(
                                    p,
                                    stage.center(),
                                    Align2::CENTER_CENTER,
                                    loc("读取中…"),
                                    font(12.),
                                    t.muted,
                                )
                            } else if item.dir {
                                let mid = stage.center();
                                p.rect_filled(
                                    Rect::from_min_size(mid - vec2(23., 16.), vec2(22., 13.)),
                                    4,
                                    ink.gamma_multiply(0.85),
                                );
                                p.rect_filled(
                                    Rect::from_min_size(mid - vec2(23., 11.), vec2(46., 26.)),
                                    4,
                                    ink.gamma_multiply(0.8),
                                );
                                p.rect_filled(
                                    Rect::from_min_size(mid - vec2(23., 6.), vec2(46., 22.)),
                                    4,
                                    ink,
                                );
                            } else {
                                let f = Rect::from_center_size(stage.center(), vec2(40., 49.));
                                p.rect_filled(f, 4, t.card);
                                p.rect_stroke(
                                    f,
                                    4,
                                    Stroke::new(1_f32, t.border),
                                    StrokeKind::Inside,
                                );
                                for y in [9., 14.] {
                                    p.line_segment(
                                        [f.left_top() + vec2(7., y), f.right_top() + vec2(-9., y)],
                                        Stroke::new(1.7_f32, t.border),
                                    );
                                }
                                let mid = stage.center() + vec2(0., 7.);
                                let tag = if ext.is_empty() {
                                    "FILE".into()
                                } else {
                                    ext.chars().take(6).collect::<String>().to_ascii_uppercase()
                                };
                                let width = if tag.len() > 4 { 54. } else { 43. };
                                p.rect_filled(
                                    Rect::from_center_size(mid, vec2(width, 19.)),
                                    4,
                                    ink,
                                );
                                label(p, mid, Align2::CENTER_CENTER, tag, bold(11.5), t.card)
                            }
                            let marker = Rect::from_center_size(
                                stage.left_top() + vec2(13., 13.),
                                vec2(16., 16.),
                            );
                            p.rect_filled(marker, 5, if checked { BLUE } else { t.card });
                            p.rect_stroke(
                                marker,
                                5,
                                Stroke::new(
                                    1_f32,
                                    if checked {
                                        BLUE
                                    } else {
                                        t.muted.gamma_multiply(0.55)
                                    },
                                ),
                                StrokeKind::Inside,
                            );
                            if checked {
                                icon(p, Icon::Check, marker.center(), 12., Color32::WHITE)
                            }
                            if !item.dir && (item.deleted || item.is_signature()) {
                                let (hl, fg, bg) = health_style(item.recovery.level, t);
                                let bw = (hl.chars().count() as f32 * 10. + 10.).min(62.);
                                let hb = Rect::from_min_size(
                                    pos2(stage.right() - bw - 5., stage.top() + 5.),
                                    vec2(bw, 17.),
                                );
                                p.rect_filled(hb, 4, bg);
                                label(p, hb.center(), Align2::CENTER_CENTER, hl, bold(10.), fg);
                            }
                            clip(
                                p,
                                txtpos,
                                &item.name,
                                13.5,
                                true,
                                t.text,
                                rect.width() - 18.,
                            );
                            let label = if item.dir {
                                loc("文件夹")
                            } else if item.deleted {
                                format!("{}  ·  {}", loc("已删除"), bytes(item.size))
                            } else {
                                bytes(item.size)
                            };
                            clip(
                                p,
                                txtpos + vec2(0., 19.),
                                &label,
                                11.5,
                                false,
                                if item.deleted { t.alert } else { t.muted },
                                rect.width() - 16.,
                            );
                            if response.clicked() {
                                if response
                                    .interact_pointer_pos()
                                    .is_some_and(|pos| marker.expand(6.).contains(pos))
                                    || ui.input(|i| i.modifiers.command)
                                {
                                    if !self.mark.remove(&idx) {
                                        self.mark.insert(idx);
                                    }
                                } else {
                                    action = Some((idx, 0))
                                }
                            }
                            response.context_menu(|ui| {
                                for (k, caption) in [
                                    (0, "打开 / 预览"),
                                    (1, "导出到…"),
                                    (2, "定位数据扇区"),
                                    (3, "定位元数据扇区"),
                                    (4, "查看属性和片段"),
                                    (5, "复制完整路径"),
                                    (6, "复制到桌面"),
                                    (7, "复制到文档"),
                                ] {
                                    if k == 1 && item.dir {
                                        continue;
                                    }
                                    if ui.button(loc(caption)).clicked() {
                                        action = Some((idx, k));
                                        ui.close_menu()
                                    }
                                }
                            });
                            response
                                .on_hover_text(item.details())
                                .on_hover_cursor(CursorIcon::PointingHand);
                        }
                    }
                });
        });
        action
    }
}
