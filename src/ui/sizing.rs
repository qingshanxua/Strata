use super::*;

/// Preserve exact sector arithmetic, including inputs larger than 2^53 bytes.
pub(super) fn sectors(input: &str, ss: u64) -> Result<u64> {
    ensure!(ss > 0, "逻辑扇区长度错误");
    let value = input
        .trim()
        .to_ascii_lowercase()
        .replace([' ', ',', '_'], "");
    if value.starts_with("0x") {
        return quantity(&value);
    }
    for (suffix, unit) in [
        ("tib", 1u64 << 40),
        ("gib", 1 << 30),
        ("mib", 1 << 20),
        ("kib", 1 << 10),
        ("tb", 1_000_000_000_000),
        ("gb", 1_000_000_000),
        ("mb", 1_000_000),
        ("kb", 1_000),
        ("b", 1),
    ] {
        if let Some(v) = value.strip_suffix(suffix) {
            let (n, frac) = v.split_once('.').unwrap_or((v, ""));
            ensure!(
                !n.is_empty()
                    && n.bytes().chain(frac.bytes()).all(|v| v.is_ascii_digit())
                    && frac.len() <= 9,
                "请输入容量和单位，最多 9 位小数"
            );
            let scale = 10u128.pow(frac.len() as u32);
            let amount = n.parse::<u64>()? as u128 * scale
                + if frac.is_empty() {
                    0
                } else {
                    frac.parse::<u128>()?
                };
            let units = amount.checked_mul(unit as u128).context("容量超限")?;
            return Ok(u64::try_from(units.div_ceil(scale * ss as u128))?);
        }
    }
    quantity(&value)
}

fn align(target: u64, base: u64, step: u64, limit: u64) -> u64 {
    if target >= limit {
        return limit;
    }
    let point = base.saturating_add(target);
    let at = (point.saturating_add(step / 2) / step) * step;
    let delta = at.saturating_sub(base);
    if delta == 0 {
        (step - base % step).min(limit)
    } else {
        delta.min(limit)
    }
}

fn limits(d: &Media, a: &device::Area, split: bool) -> (u64, u64) {
    let ss = d.sector as u64;
    let cur = a.bytes / ss;
    let right = d
        .table
        .as_ref()
        .and_then(|table| {
            table
                .free_ranges()
                .into_iter()
                .find(|(start, _)| *start == a.end() / ss)
        })
        .map_or(0, |(_, n)| n);
    (
        cur,
        if split {
            cur.saturating_sub((1 << 20) / ss).max(1)
        } else {
            cur.saturating_add(right)
        },
    )
}

pub(super) fn selected(d: &Media, a: &device::Area, split: bool, v: &str) -> Result<u64> {
    let (cur, max) = limits(d, a, split);
    let n = sectors(v, d.sector as u64)?;
    ensure!(n != 0 && n <= max, "目标长度超过本次可用范围");
    ensure!(n != cur, "容量与当前分区相同");
    if let Some(free) = a.free {
        ensure!(
            n.saturating_mul(d.sector as u64) >= a.bytes.saturating_sub(free),
            "目标小于卷内已用容量"
        )
    }
    Ok(n)
}

pub(super) fn draw(
    ui: &mut Ui,
    t: Theme,
    d: &Media,
    a: &device::Area,
    split: bool,
    value: &mut String,
    init: &mut bool,
) {
    let (cur, max) = limits(d, a, split);
    let ss = d.sector as u64;
    if cur < 2 || max < 1 {
        t.note(ui, loc("范围太小，无法调整"));
        return;
    }
    let scale = cur.max(max);
    let step = (1 << 20) / ss;
    let start = a.start / ss;
    if !*init {
        *value = if split {
            align(cur / 2, start, step, max).to_string()
        } else {
            cur.to_string()
        };
        *init = true;
    }
    let width = ui.available_width().max(100.);
    let (area, response) = ui.allocate_exact_size(vec2(width, 96.), Sense::click_and_drag());
    let bar = Rect::from_min_max(
        area.left_top() + vec2(12., 24.),
        area.right_bottom() - vec2(12., 24.),
    );
    if (response.dragged() || response.clicked() || response.is_pointer_button_down_on())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let frac = ((pos.x - bar.left()) / bar.width()).clamp(0., 1.);
        let to = (frac as f64 * scale as f64).round() as u64;
        *value = align(to, start, step, max).to_string();
    }
    response
        .on_hover_cursor(CursorIcon::ResizeHorizontal)
        .on_hover_text(loc("拖动边界，自动按 1 MiB 对齐。也可在下方精确输入。"));
    let n = sectors(value, ss).unwrap_or(cur).min(scale);
    let pos = |q: u64| bar.left() + bar.width() * (q as f64 / scale as f64) as f32;
    let x = pos(n);
    let p = ui.painter();
    let color = COLORS[a.number.saturating_sub(1) as usize % COLORS.len()];
    // 顶部标尺刻度线（0%, 25%, 50%, 75%, 100%）
    for step_i in 0..=4 {
        let frac = step_i as f32 / 4.;
        let tx = bar.left() + bar.width() * frac;
        p.line_segment(
            [pos2(tx, bar.bottom() + 4.), pos2(tx, bar.bottom() + 10.)],
            Stroke::new(1.0_f32, t.border),
        );
        let mark_bytes = ((scale as f64 * frac as f64).round() as u64).saturating_mul(ss);
        let align_h = if step_i == 0 {
            Align2::LEFT_CENTER
        } else if step_i == 4 {
            Align2::RIGHT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        label(
            p,
            pos2(tx, area.bottom() - 7.),
            align_h,
            if step_i == 0 {
                "0".into()
            } else {
                bytes(mark_bytes)
            },
            font(10.5),
            t.muted,
        );
    }
    p.rect_filled(bar, 7., if split { t.mint } else { t.low });
    p.rect_stroke(bar, 7., Stroke::new(0.9_f32, t.border), StrokeKind::Inside);
    if x - bar.left() > 2. {
        let left = Rect::from_min_max(bar.min, pos2(x, bar.bottom()));
        p.rect_filled(left, 7., color);
        // 已用数据安全区底纹（避免误缩入已用数据区）
        if let Some(free_b) = a.free {
            let used_secs = a.bytes.saturating_sub(free_b).div_ceil(ss).min(scale);
            let ux = pos(used_secs);
            if ux > bar.left() + 2. {
                let used_rect = Rect::from_min_max(bar.min, pos2(ux.min(bar.right()), bar.bottom()));
                p.rect_filled(used_rect, 7., Color32::from_black_alpha(44));
                p.vline(
                    ux,
                    bar.top() - 2. ..=bar.bottom() + 2.,
                    Stroke::new(1.4_f32, if n < used_secs { t.danger } else { Color32::from_white_alpha(180) }),
                );
            }
        }
        if left.width() > 108. {
            let s = if left.width() > 215. {
                format!("{}   ·   {}", a.title(), bytes(n * ss))
            } else {
                bytes(n * ss)
            };
            let s = elide(p, &s, &bold(14.), left.width() - 34.);
            label(
                p,
                left.left_center() + vec2(13., 0.),
                Align2::LEFT_CENTER,
                s,
                bold(14.),
                Color32::WHITE,
            );
        }
    }
    let rest = scale - n;
    if bar.right() - x > 105. {
        let caption = if split { "新分区" } else { "未分配" };
        let s = if bar.right() - x > 180. {
            format!("{}   {}", loc(caption), bytes(rest * ss))
        } else {
            bytes(rest * ss)
        };
        label(
            p,
            pos2((x + bar.right()) / 2., bar.center().y),
            Align2::CENTER_CENTER,
            s,
            bold(13.),
            if split { t.green } else { t.muted },
        );
    }
    if cur != n {
        let orig = pos(cur);
        for i in 0..4 {
            let y = bar.top() - 10. + 2.5 * i as f32;
            p.line_segment(
                [pos2(orig, y), pos2(orig, y + 1.5)],
                Stroke::new(1.4_f32, t.muted),
            );
        }
    }
    // 手柄顶部实时标尺气泡
    let delta_text = if n == cur {
        format!("当前 {}", bytes(n * ss))
    } else if n < cur {
        format!("{} (−{})", bytes(n * ss), bytes((cur - n) * ss))
    } else {
        format!("{} (+{})", bytes(n * ss), bytes((n - cur) * ss))
    };
    let bubble_w = (delta_text.chars().count() as f32 * 8.5 + 18.).clamp(82., 190.);
    let bx = x.clamp(bar.left() + bubble_w / 2., bar.right() - bubble_w / 2.);
    let bubble = Rect::from_center_size(pos2(bx, area.top() + 10.), vec2(bubble_w, 19.));
    p.rect_filled(bubble, 5., t.tint);
    p.rect_stroke(bubble, 5., Stroke::new(0.9_f32, t.accent.gamma_multiply(0.55)), StrokeKind::Inside);
    label(p, bubble.center(), Align2::CENTER_CENTER, delta_text, bold(11.5), t.accent);

    let knob = Rect::from_center_size(pos2(x, bar.center().y), vec2(18., bar.height() + 6.));
    p.rect_filled(knob, 6., t.card);
    p.rect_stroke(knob, 6., Stroke::new(1.8_f32, color), StrokeKind::Inside);
    for shift in [-2., 2.] {
        p.line_segment(
            [
                pos2(x + shift, knob.top() + 14.),
                pos2(x + shift, knob.bottom() - 14.),
            ],
            Stroke::new(1.4_f32, color),
        );
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(loc(if split {
            "保留容量"
        } else {
            "目标容量"
        }));
        field(ui, value, 145., "扇区数或容量");
        if let Ok(v) = sectors(value, ss)
            && v <= max
        {
            t.pill(ui, bytes(v * ss), t.accent, t.tint);
            let aligned_1m = (start + v) % step == 0;
            let aligned_4k = ((start + v) * ss) % 4096 == 0;
            t.badge(
                ui,
                if aligned_1m {
                    "1 MiB 对齐"
                } else if aligned_4k {
                    "4K 对齐"
                } else {
                    "非对齐边界"
                },
                if aligned_4k { t.green } else { t.alert },
                if aligned_4k { t.mint } else { t.warm },
            );
            t.tip(ui, format!("新末 LBA {}", start + v - 1));
        }
        if t.btn(ui, "一半") {
            *value = align(cur / 2, start, step, max).to_string()
        }
        if !split && t.btn(ui, "原大小") {
            *value = cur.to_string()
        }
        if !split && max > cur && t.btn(ui, "用满右侧") {
            *value = max.to_string()
        }
    });
    t.tip(
        ui,
        loc("拖动按 1 MiB 对齐。可输入 1.5 GiB、500 MiB 或精确扇区数。带单位的值向上取整到扇区。"),
    );
    if let Err(e) = selected(d, a, split, value)
        && sectors(value, ss).ok() != Some(cur)
    {
        ui.label(txt(e.to_string(), 13., t.alert));
    } else if split {
        t.tip(
            ui,
            loc("右侧新分区从下一个对齐位置开始。实际容量可能略小。"),
        )
    }
    if a.fs == "NTFS" {
        t.tip(
            ui,
            loc("可搬移部分普通文件的尾部数据。特殊记录、待处理日志或空间不足会停止。"),
        )
    } else if matches!(a.fs.as_str(), "ext2" | "ext3" | "ext4") {
        t.tip(
            ui,
            loc("支持 ext2/3/4 离线扩容及有条件收缩（可安全搬移尾部普通文件数据块并回读校验；要求无脏日志，点击「安全可行性评估」可查看最小安全容量与阻塞项）。"),
        )
    } else {
        t.tip(ui, loc("最终可调整范围取决于文件系统布局与卷尾占用。"))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn units_and_alignment() {
        for (text, n) in [
            ("1.5 GiB", 3_145_728),
            ("0xFF", 255),
            ("1_048,576", 1_048_576),
            ("1MB", 1954),
            ("512B", 1),
            ("0.1KiB", 1),
            ("2 TiB", 4_294_967_296),
        ] {
            assert_eq!(sectors(text, 512).unwrap(), n);
        }
        assert_eq!(sectors("4097B", 4096).unwrap(), 2);
        for x in [
            "..3 GiB",
            "-2",
            "1GBGB",
            "1.0000000000TB",
            "18446744073709551615TiB",
        ] {
            assert!(sectors(x, 512).is_err())
        }
        for base in [0u64, 63, 2048, 10003] {
            for n in 0..16384 {
                let q = align(n, base, 2048, 15327);
                assert!((1..=15327).contains(&q));
                assert!(q == 15327 || (q + base).is_multiple_of(2048));
            }
        }
    }
}
