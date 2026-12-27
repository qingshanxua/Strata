use super::lang::loc;
use eframe::egui::{self as eg, epaint::PathShape, *};
use std::sync::Arc;
pub const NAVY: Color32 = Color32::from_rgb(19, 32, 53);
pub const SEA: Color32 = Color32::from_rgb(77, 218, 191);
pub const BLUE: Color32 = Color32::from_rgb(61, 103, 231);
pub const COLORS: [Color32; 8] = [
    Color32::from_rgb(60, 99, 218),
    Color32::from_rgb(9, 132, 119),
    Color32::from_rgb(120, 87, 199),
    Color32::from_rgb(173, 96, 25),
    Color32::from_rgb(11, 119, 164),
    Color32::from_rgb(190, 67, 100),
    Color32::from_rgb(62, 109, 171),
    Color32::from_rgb(49, 126, 68),
];
pub fn rgb(n: u32) -> Color32 {
    Color32::from_rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)
}
#[derive(Clone, Copy)]
pub struct Theme {
    pub bg: Color32,
    pub card: Color32,
    pub low: Color32,
    pub surface2: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub hint: Color32,
    pub border: Color32,
    pub accent: Color32,
    pub tint: Color32,
    pub green: Color32,
    pub mint: Color32,
    pub alert: Color32,
    pub warm: Color32,
    pub danger: Color32,
    pub danger_bg: Color32,
    pub info: Color32,
    pub info_bg: Color32,
    pub shadow: Color32,
    pub dark: bool,
}
impl Theme {
    pub fn new(dark: bool) -> Self {
        let c = |day, night| rgb(if dark { night } else { day });
        Self {
            bg: c(0xf2f5fa, 0x0c1422),
            card: c(0xffffff, 0x162235),
            low: c(0xf6f8fc, 0x1d2b40),
            surface2: c(0xedf2f9, 0x22334c),
            text: c(0x142238, 0xeaf2ff),
            muted: c(0x5e6e88, 0x9ab0cc),
            hint: c(0x98a6bc, 0x627794),
            border: c(0xdce3ef, 0x293b55),
            accent: c(0x2f5be0, 0x82a8ff),
            tint: c(0xeaf0ff, 0x1e3660),
            green: c(0x0b7a68, 0x4fd9ba),
            mint: c(0xdef6ef, 0x133d3b),
            alert: c(0xb25c09, 0xffbe6b),
            warm: c(0xfff3de, 0x3e2d1e),
            danger: c(0xc42b1c, 0xff7b72),
            danger_bg: c(0xfde8ea, 0x3e1d22),
            info: c(0x1b65b8, 0x6cb6ff),
            info_bg: c(0xe6f2ff, 0x19324d),
            shadow: if dark {
                Color32::from_black_alpha(64)
            } else {
                Color32::from_rgba_unmultiplied(19, 32, 53, 14)
            },
            dark,
        }
    }
    pub fn apply(self, ctx: &Context) {
        let theme = if self.dark {
            eg::Theme::Dark
        } else {
            eg::Theme::Light
        };
        ctx.set_theme(theme);
        let mut v = if self.dark {
            Visuals::dark()
        } else {
            Visuals::light()
        };
        v.override_text_color = Some(self.text);
        v.window_fill = self.card;
        v.panel_fill = self.bg;
        v.faint_bg_color = self.low;
        v.extreme_bg_color = self.low;
        v.selection.bg_fill = BLUE;
        v.selection.stroke = Stroke::new(1.3_f32, Color32::WHITE);
        v.window_corner_radius = CornerRadius::same(14);
        v.window_stroke = Stroke::new(1_f32, self.border);
        v.window_shadow = epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: self.shadow,
        };
        v.popup_shadow = epaint::Shadow {
            offset: [0, 4],
            blur: 14,
            spread: 0,
            color: self.shadow,
        };
        v.hyperlink_color = self.accent;
        v.button_frame = true;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1_f32, self.border);
        v.widgets.inactive.weak_bg_fill = self.low;
        v.widgets.inactive.bg_fill = self.low;
        v.widgets.inactive.fg_stroke = Stroke::new(1.3_f32, self.muted);
        v.widgets.inactive.bg_stroke = Stroke::new(1_f32, self.border);
        v.widgets.hovered.bg_stroke = Stroke::new(1_f32, self.accent);
        v.widgets.hovered.weak_bg_fill = self.tint;
        v.widgets.hovered.bg_fill = self.tint;
        v.widgets.active.bg_fill = self.tint;
        v.widgets.active.weak_bg_fill = self.tint;
        for item in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            item.corner_radius = CornerRadius::same(7);
            item.expansion = 0.
        }
        let mut style = (*ctx.style_of(theme)).clone();
        style.visuals = v;
        style.spacing.item_spacing = vec2(9., 8.);
        style.spacing.button_padding = vec2(10., 6.);
        style.spacing.interact_size = vec2(35., 34.);
        style.spacing.combo_height = 320.;
        style.spacing.combo_width = 108.;
        style.spacing.scroll.bar_width = 7.;
        style.text_styles.insert(TextStyle::Body, font(14.));
        style.text_styles.insert(TextStyle::Small, font(12.));
        style.text_styles.insert(TextStyle::Button, font(14.));
        style.text_styles.insert(TextStyle::Heading, bold(19.));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(14.));
        ctx.set_style_of(theme, style);
    }
    pub fn frame(self, pad: i8) -> Frame {
        Frame::new()
            .fill(self.card)
            .corner_radius(13)
            .stroke(Stroke::new(1_f32, self.border))
            .shadow(epaint::Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: self.shadow,
            })
            .inner_margin(pad)
    }
    pub fn pill(self, ui: &mut Ui, label: impl Into<String>, color: Color32, bg: Color32) {
        Frame::new()
            .fill(bg)
            .corner_radius(6)
            .stroke(Stroke::new(0.75_f32, color.gamma_multiply(0.22)))
            .inner_margin(Margin::symmetric(9, 3))
            .show(ui, |ui| {
                ui.label(txt(label, 12., color));
            });
    }
    pub fn badge(self, ui: &mut Ui, label: impl Into<String>, color: Color32, bg: Color32) -> Response {
        Frame::new()
            .fill(bg)
            .corner_radius(5)
            .stroke(Stroke::new(0.75_f32, color.gamma_multiply(0.28)))
            .inner_margin(Margin::symmetric(7, 2))
            .show(ui, |ui| {
                ui.label(strong(label, 11.5, color));
            })
            .response
    }
    pub fn chip(self, ui: &mut Ui, sel: bool, label: impl Into<String>) -> bool {
        let text = loc(label.into());
        let bg = if sel { self.tint } else { self.low };
        let fg = if sel { self.accent } else { self.muted };
        let stroke = Stroke::new(
            if sel { 1.15_f32 } else { 0.85_f32 },
            if sel { self.accent.gamma_multiply(0.6) } else { self.border },
        );
        ui.add(
            Button::new(if sel {
                strong(text, 12.5, fg)
            } else {
                txt(text, 12.5, fg)
            })
            .fill(bg)
            .stroke(stroke)
            .corner_radius(14)
            .min_size(vec2(38., 26.)),
        )
        .on_hover_cursor(CursorIcon::PointingHand)
        .clicked()
    }
    pub fn metric_card(
        self,
        ui: &mut Ui,
        width: f32,
        title: &str,
        value: &str,
        sub: &str,
        accent: Color32,
    ) {
        let (r, _) = ui.allocate_exact_size(vec2(width.max(108.), 68.), Sense::hover());
        let p = ui.painter();
        p.rect_filled(r, 10, self.low);
        p.rect_stroke(r, 10, Stroke::new(0.9_f32, self.border), StrokeKind::Inside);
        p.rect_filled(
            Rect::from_min_size(r.min + vec2(0., 12.), vec2(3., r.height() - 24.)),
            2,
            accent,
        );
        clip(
            p,
            pos2(r.left() + 13., r.top() + 16.),
            &loc(title),
            12.,
            false,
            self.muted,
            r.width() - 20.,
        );
        clip(
            p,
            pos2(r.left() + 13., r.top() + 36.),
            value,
            18.,
            true,
            self.text,
            r.width() - 20.,
        );
        if !sub.is_empty() {
            clip(
                p,
                pos2(r.left() + 13., r.bottom() - 13.),
                sub,
                11.,
                false,
                accent,
                r.width() - 20.,
            );
        }
    }
    pub fn section(self, ui: &mut Ui, title: &str) {
        ui.label(strong(loc(title), 17., self.text));
    }
    pub fn tip(self, ui: &mut Ui, description: impl Into<String>) {
        ui.label(txt(description, 13., self.muted));
    }
    pub fn note(self, ui: &mut Ui, description: impl Into<String>) {
        let width = ui.available_width();
        Frame::new()
            .corner_radius(9)
            .stroke(Stroke::new(0.85_f32, self.alert.gamma_multiply(0.32)))
            .inner_margin(11)
            .fill(self.warm)
            .show(ui, |ui| {
                ui.set_width((width - 22.).max(0.));
                ui.label(txt(description, 13., self.alert));
            });
    }
    pub fn danger_note(self, ui: &mut Ui, description: impl Into<String>) {
        let width = ui.available_width();
        Frame::new()
            .corner_radius(9)
            .stroke(Stroke::new(0.85_f32, self.danger.gamma_multiply(0.38)))
            .inner_margin(11)
            .fill(self.danger_bg)
            .show(ui, |ui| {
                ui.set_width((width - 22.).max(0.));
                ui.label(txt(description, 13., self.danger));
            });
    }
    pub fn tab(self, ui: &mut Ui, sel: bool, text: &str) -> bool {
        let text = loc(text);
        let color = if sel { self.accent } else { self.muted };
        let r = ui.add(
            Button::new(if sel {
                strong(text, 14., color)
            } else {
                txt(text, 14., color)
            })
            .fill(if sel { self.tint } else { Color32::TRANSPARENT })
            .stroke(Stroke::NONE)
            .min_size(vec2(48., 34.)),
        );
        r.on_hover_cursor(CursorIcon::PointingHand).clicked()
    }
    pub fn btn(self, ui: &mut Ui, text: &str) -> bool {
        self.button(ui, Icon::None, text, false).clicked()
    }
    pub fn primary(self, ui: &mut Ui, text: &str) -> bool {
        self.button(ui, Icon::None, text, true).clicked()
    }
    pub fn button(self, ui: &mut Ui, ic: Icon, text: &str, primary: bool) -> Response {
        let text = loc(text);
        let width = ui
            .painter()
            .layout_no_wrap(text.clone(), font(14.), self.text)
            .size()
            .x
            + if ic == Icon::None { 26. } else { 49. };
        let (r, res) = ui.allocate_exact_size(vec2(width.max(46.), 36.), Sense::click());
        let hot = res.hovered();
        let down = res.is_pointer_button_down_on();
        let enabled = ui.is_enabled();
        let bg = if primary {
            if !enabled {
                BLUE.gamma_multiply(0.45)
            } else if down {
                rgb(0x2143ad)
            } else if hot {
                rgb(0x2b53cf)
            } else {
                BLUE
            }
        } else if !enabled {
            self.low
        } else if down {
            self.surface2
        } else if hot {
            self.tint
        } else {
            self.card
        };
        let fg = if primary {
            Color32::WHITE
        } else if !enabled {
            self.hint
        } else if hot {
            self.accent
        } else {
            self.text
        };
        let p = ui.painter();
        p.rect_filled(r, 8, bg);
        if primary {
            p.rect_stroke(
                r,
                8,
                Stroke::new(0.8_f32, Color32::from_white_alpha(if self.dark { 36 } else { 48 })),
                StrokeKind::Inside,
            );
        } else {
            p.rect_stroke(
                r,
                8,
                Stroke::new(
                    1_f32,
                    if hot && enabled { self.accent } else { self.border },
                ),
                StrokeKind::Inside,
            );
        }
        if ic != Icon::None {
            icon(p, ic, pos2(r.left() + 20., r.center().y), 17., fg)
        }
        label(
            p,
            r.center() + vec2(if ic == Icon::None { 0. } else { 11. }, 0.),
            Align2::CENTER_CENTER,
            text,
            font(14.),
            fg,
        );
        if enabled {
            res.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            res
        }
    }
    pub fn mini(self, ui: &mut Ui, ic: Icon, hint: &str) -> bool {
        let (r, res) = ui.allocate_exact_size(vec2(34., 34.), Sense::click());
        let hot = res.hovered();
        if hot {
            ui.painter().rect_filled(r, 8, self.tint);
        }
        icon(
            ui.painter(),
            ic,
            r.center(),
            18.,
            if hot { self.accent } else { self.muted },
        );
        res.on_hover_text(loc(hint))
            .on_hover_cursor(CursorIcon::PointingHand)
            .clicked()
    }
    pub fn line(self, ui: &mut Ui) {
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.), Sense::hover());
        ui.painter()
            .hline(r.x_range(), r.top(), Stroke::new(1_f32, self.border));
    }
}
pub fn setup_fonts(ctx: &Context) {
    let mut f = FontDefinitions::default();
    let root = std::path::PathBuf::from(
        std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()),
    )
    .join("Fonts");
    for (name, file) in [
        ("UI", "segoeui.ttf"),
        ("UIB", "seguisb.ttf"),
        ("ZH", "msyh.ttc"),
        ("ZHB", "msyhbd.ttc"),
        ("ZH2", "msjh.ttc"),
        ("CN", "simhei.ttf"),
        ("Mono", "consola.ttf"),
    ] {
        if let Ok(v) = std::fs::read(root.join(file)) {
            f.font_data
                .insert(name.into(), Arc::new(FontData::from_owned(v)));
        }
    }
    let existing = f.families[&FontFamily::Proportional].clone();
    let mono = f.families[&FontFamily::Monospace].clone();
    for (family, names) in [
        (FontFamily::Proportional, &["UI", "ZH", "ZH2", "CN"][..]),
        (
            FontFamily::Name("bold".into()),
            &["UIB", "ZHB", "ZH", "ZH2", "CN"][..],
        ),
        (FontFamily::Monospace, &["Mono", "ZH", "ZH2", "CN"][..]),
    ] {
        let mut list: Vec<String> = names
            .iter()
            .filter(|&&k| f.font_data.contains_key(k))
            .map(|s| s.to_string())
            .collect();
        list.extend(if family == FontFamily::Monospace {
            mono.clone()
        } else {
            existing.clone()
        });
        f.families.insert(family, list);
    }
    ctx.set_fonts(f);
}
pub fn font(pt: f32) -> FontId {
    FontId::proportional(pt)
}
pub fn bold(pt: f32) -> FontId {
    FontId::new(pt, FontFamily::Name("bold".into()))
}
pub fn txt(s: impl Into<String>, pt: f32, c: Color32) -> RichText {
    RichText::new(s).font(font(pt)).color(c)
}
pub fn strong(s: impl Into<String>, pt: f32, c: Color32) -> RichText {
    RichText::new(s).font(bold(pt)).color(c)
}
pub fn label(p: &Painter, at: Pos2, align: Align2, s: impl ToString, f: FontId, c: Color32) {
    p.text(at, align, s.to_string(), f, c);
}
pub fn elide(p: &Painter, s: &str, f: &FontId, max: f32) -> String {
    if max < 10. {
        return String::new();
    }
    let fit = |a: &str| {
        p.layout_no_wrap(a.to_owned(), f.clone(), Color32::WHITE)
            .size()
            .x
            <= max
    };
    if fit(s) {
        return s.into();
    }
    let split: Vec<_> = s.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0;
    let mut hi = split.len().saturating_sub(1);
    while hi > lo {
        let mid = (lo + hi).div_ceil(2);
        if fit(&format!("{}…", &s[..split[mid]])) {
            lo = mid
        } else {
            hi = mid - 1
        }
    }
    format!("{}…", &s[..split[lo]])
}
pub fn clip(p: &Painter, at: Pos2, text: &str, size: f32, b: bool, c: Color32, w: f32) {
    let f = if b { bold(size) } else { font(size) };
    let s = elide(p, text, &f, w);
    label(p, at, Align2::LEFT_CENTER, s, f, c);
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    None,
    Grid,
    Drive,
    Files,
    Restore,
    Part,
    Copy,
    Stack,
    Pulse,
    Hex,
    Tool,
    History,
    Open,
    Add,
    Refresh,
    Sun,
    Moon,
    Shield,
    Check,
    Left,
    Right,
    Close,
    Down,
    Play,
    Book,
    Search,
    Info,
    Arrow,
    Chip,
    Usb,
    Save,
    Trash,
    Undo,
    Redo,
    Eye,
}
pub fn icon(p: &Painter, ic: Icon, center: Pos2, sz: f32, c: Color32) {
    let pos = |x: f32, y: f32| center + vec2(x - 12., y - 12.) * (sz / 24.);
    let stroke = Stroke::new((sz * 0.082).clamp(1.25, 2.6), c);
    let line = |v: &[(f32, f32)]| {
        p.add(PathShape::line(
            v.iter().map(|q| pos(q.0, q.1)).collect(),
            stroke,
        ));
    };
    let rect = |a: f32, b: f32, w: f32, h: f32, r: f32| {
        p.rect_stroke(
            Rect::from_min_max(pos(a, b), pos(a + w, b + h)),
            r,
            stroke,
            StrokeKind::Middle,
        );
    };
    let dot = |x, y, r| {
        p.circle_filled(pos(x, y), sz * r / 24., c);
    };
    let ring = |x, y, r| {
        p.circle_stroke(pos(x, y), sz * r / 24., stroke);
    };
    let arc = |x: f32, y: f32, r: f32, a: f32, b: f32| {
        line(
            &(0..=30)
                .map(|i| {
                    let t = a + (b - a) * i as f32 / 30.;
                    (x + r * t.cos(), y + r * t.sin())
                })
                .collect::<Vec<_>>(),
        )
    };
    use Icon::*;
    match ic {
        Grid => {
            for a in [3., 14.] {
                for b in [3., 14.] {
                    rect(a, b, 7., 7., 2.)
                }
            }
        }
        Drive => {
            line(&[(2., 14.), (5.5, 5.), (18.5, 5.), (22., 14.)]);
            rect(2., 13., 20., 7., 2.);
            dot(6., 16.5, 1.);
            line(&[(15., 16.5), (18., 16.5)])
        }
        Files | Open => {
            line(&[
                (3., 19.),
                (3., 5.),
                (10., 5.),
                (12., 8.),
                (20., 8.),
                (20., 10.),
            ]);
            line(&[(3., 19.), (6., 11.), (22., 11.), (19., 19.), (3., 19.)]);
        }
        Restore => {
            arc(12., 12., 9., -2.85, 2.5);
            line(&[(3., 4.), (3., 10.), (9., 10.)]);
            line(&[(12., 8.), (12., 16.), (9., 13.)]);
            line(&[(12., 16.), (15., 13.)])
        }
        Part => {
            arc(11., 13., 9., 0., std::f32::consts::TAU * 0.75);
            line(&[(11., 4.), (11., 13.), (20., 13.)]);
            arc(
                15.,
                9.,
                6.,
                std::f32::consts::TAU * 0.75,
                std::f32::consts::TAU,
            );
            line(&[(15., 3.), (15., 9.), (21., 9.)])
        }
        Copy => {
            rect(8., 8., 13., 13., 2.);
            line(&[(5., 16.), (3., 16.), (3., 3.), (16., 3.), (16., 5.)]);
        }
        Stack => {
            line(&[(2., 7.), (12., 2.), (22., 7.), (12., 12.), (2., 7.)]);
            for y in [12., 17.] {
                line(&[(2., y), (12., y + 5.), (22., y)])
            }
        }
        Pulse => line(&[
            (1., 13.),
            (6., 13.),
            (9., 4.),
            (14., 20.),
            (17., 10.),
            (19., 13.),
            (23., 13.),
        ]),
        Hex => {
            line(&[(7., 6.), (2., 12.), (7., 18.)]);
            line(&[(17., 6.), (22., 12.), (17., 18.)]);
            line(&[(14., 4.), (10., 20.)])
        }
        Tool => {
            line(&[
                (16., 3.),
                (12., 4.),
                (10., 8.),
                (10.5, 11.),
                (3., 18.5),
                (3., 20.),
                (5., 22.),
                (7., 21.),
                (14., 14.),
                (18., 14.),
                (21., 11.),
                (21., 8.),
                (17., 10.),
                (14., 7.),
                (16., 3.),
            ]);
        }
        History | Refresh => {
            arc(12., 12., 9., -2.87, 2.57);
            line(&[(3., 4.), (3., 10.), (9., 10.)]);
            if ic == History {
                line(&[(12., 7.), (12., 12.), (16., 15.)])
            }
        }
        Add => {
            line(&[(4., 12.), (20., 12.)]);
            line(&[(12., 4.), (12., 20.)])
        }
        Sun => {
            ring(12., 12., 4.);
            for i in 0..8 {
                let (sy, sx) = (i as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
                line(&[
                    (12. + sx * 7., 12. + sy * 7.),
                    (12. + sx * 10., 12. + sy * 10.),
                ])
            }
        }
        Moon => {
            arc(12., 12., 9., 0.30, 4.45);
            arc(16., 8., 8., 1.02, 3.79)
        }
        Shield => {
            line(&[
                (12., 2.),
                (20., 5.),
                (20., 12.),
                (18., 17.),
                (12., 22.),
                (6., 17.),
                (4., 12.),
                (4., 5.),
                (12., 2.),
            ]);
            line(&[(8., 11.), (11., 14.), (16., 9.)])
        }
        Check => line(&[(4., 12.), (10., 18.), (21., 6.)]),
        Left => line(&[(15., 5.), (8., 12.), (15., 19.)]),
        Right => line(&[(9., 5.), (16., 12.), (9., 19.)]),
        Close => {
            line(&[(5., 5.), (19., 19.)]);
            line(&[(5., 19.), (19., 5.)])
        }
        Down | Save => {
            line(&[(12., 2.), (12., 15.), (7., 10.)]);
            line(&[(12., 15.), (17., 10.)]);
            line(&[(3., 15.), (3., 20.), (21., 20.), (21., 15.)])
        }
        Play => line(&[(6., 3.), (20., 12.), (6., 21.), (6., 3.)]),
        Book => {
            rect(4., 3., 16., 18., 2.);
            line(&[(8., 3.), (8., 21.)]);
            line(&[(12., 8.), (16., 8.)])
        }
        Search => {
            ring(10., 10., 7.);
            line(&[(15., 15.), (21., 21.)])
        }
        Info => {
            ring(12., 12., 9.);
            line(&[(12., 11.), (12., 17.)]);
            dot(12., 7.5, 1.)
        }
        Arrow => line(&[(5., 18.), (18., 5.), (18., 15.), (18., 5.), (8., 5.)]),
        Chip => {
            rect(5., 5., 14., 14., 2.);
            rect(9., 9., 6., 6., 1.);
            for v in [8., 12., 16.] {
                line(&[(v, 2.), (v, 5.)]);
                line(&[(v, 19.), (v, 22.)]);
                line(&[(2., v), (5., v)]);
                line(&[(19., v), (22., v)])
            }
        }
        Usb => {
            rect(6., 8., 12., 14., 2.);
            rect(8., 2., 8., 6., 0.);
            dot(12., 17., 1.2)
        }
        Trash => {
            line(&[(3., 6.), (21., 6.)]);
            rect(6., 6., 12., 15., 2.);
            line(&[(9., 6.), (9., 3.), (15., 3.), (15., 6.)]);
            line(&[(10., 10.), (10., 17.)]);
            line(&[(14., 10.), (14., 17.)])
        }
        Undo => {
            arc(13., 14., 7., -2.6, 0.8);
            line(&[(4., 6.), (4., 12.), (10., 12.)]);
        }
        Redo => {
            arc(11., 14., 7., -0.5, 2.3);
            line(&[(20., 6.), (20., 12.), (14., 12.)]);
        }
        Eye => {
            line(&[(2., 12.), (6., 7.), (12., 5.), (18., 7.), (22., 12.), (18., 17.), (12., 19.), (6., 17.), (2., 12.)]);
            ring(12., 12., 3.);
        }

        None => {}
    }
}
pub fn mark(p: &Painter, center: Pos2, sz: f32) {
    for (y, c) in [
        (0.35, rgb(0x628cff)),
        (0.0, rgb(0x3bcfba)),
        (-0.35, rgb(0xadf7e7)),
    ] {
        let pos = |x: f32, v: f32| center + vec2(x, v + y) * sz / 2.;
        p.add(Shape::convex_polygon(
            vec![pos(-0.96, 0.), pos(0., -0.47), pos(0.96, 0.), pos(0., 0.47)],
            c,
            Stroke::new(2_f32, NAVY),
        ));
    }
}
pub fn field(ui: &mut Ui, s: &mut String, w: f32, hint: &str) -> Response {
    let hint_color = if ui.visuals().dark_mode {
        rgb(0x697f9c)
    } else {
        rgb(0x98a6bc)
    };
    ui.add(
        eg::TextEdit::singleline(s)
            .hint_text(RichText::new(loc(hint)).color(hint_color))
            .desired_width(w.max(42.))
            .margin(Margin::symmetric(9, 6)),
    )
}
pub fn combo<T: PartialEq + Clone>(
    ui: &mut Ui,
    key: &str,
    selected: &mut T,
    choices: &[(T, &str)],
) {
    let cur = choices
        .iter()
        .find(|a| a.0 == *selected)
        .map_or("请选择", |s| s.1);
    ComboBox::from_id_salt(key)
        .selected_text(cur)
        .show_ui(ui, |ui| {
            for (v, name) in choices {
                ui.selectable_value(selected, v.clone(), *name);
            }
        });
}
pub fn card<R>(ui: &mut Ui, t: Theme, pad: i8, f: impl FnOnce(&mut Ui) -> R) -> R {
    let w = ui.available_width();
    t.frame(pad)
        .show(ui, |ui| {
            ui.set_width((w - pad as f32 * 2. - 2.).max(10.));
            f(ui)
        })
        .inner
}
pub fn right<R>(ui: &mut Ui, run: impl FnOnce(&mut Ui) -> R) -> R {
    ui.with_layout(Layout::right_to_left(Align::Center), run)
        .inner
}
