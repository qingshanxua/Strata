use super::*;
use strata::redistribute::{Donor, Plan, eligible};

#[derive(Default)]
pub(super) struct Transfer {
    from: Option<Donor>,
    amount: String,
    target: Option<u32>,
    all: bool,
}
struct Choice {
    from: Donor,
    caption: String,
    limit: u64,
    adjacent: bool,
}
fn available(d: &Media, n: u32) -> Vec<Choice> {
    let mut out = vec![];
    let Some(table) = &d.table else { return out };
    let Ok(target) = table.partition(n) else {
        return out;
    };
    let step = (1 << 20) / d.sector as u64;
    for (start, len) in table.free_ranges() {
        let adjacent = start == target.start + target.sectors;
        if len >= step || adjacent {
            let cap = if adjacent { len } else { len / step * step };
            out.push(Choice {
                from: Donor::Free(start),
                caption: format!(
                    "{}未分配区   ·   LBA {start}   ·   {}",
                    if adjacent {
                        "右侧"
                    } else if start < target.start {
                        "左侧"
                    } else {
                        "后方"
                    },
                    bytes(len * d.sector as u64)
                ),
                limit: cap,
                adjacent,
            });
        }
    }
    out.sort_by_key(|c| !c.adjacent);
    let mut donors = vec![];
    for p in &d.areas {
        if p.number == n || !table.partition(p.number).is_ok_and(eligible) {
            continue;
        }
        let max = p
            .free
            .unwrap_or(p.bytes)
            .min(p.bytes.saturating_sub(1 << 20));
        if max < 1 << 20 {
            continue;
        }
        let label = if let Some(free) = p.free {
            format!("空闲 {}", bytes(free))
        } else {
            format!("共 {}", bytes(p.bytes))
        };
        let name = p.title().chars().take(24).collect::<String>();
        let caption = format!("#{}   {name}   ·   {label}", p.number);
        donors.push((
            p.start.abs_diff(target.start * d.sector as u64),
            Choice {
                from: Donor::Volume(p.number),
                caption,
                limit: max / (1 << 20) * step,
                adjacent: false,
            },
        ));
    }
    donors.sort_by_key(|v| v.0);
    out.extend(donors.into_iter().map(|(_, c)| c));
    out
}

impl Transfer {
    pub(super) fn plan(&self, d: &Media, n: u32) -> Result<Plan> {
        ensure!(self.target == Some(n), "请重新选择接收分区");
        let from = self.from.context("请先选择容量来源")?;
        let choices = available(d, n);
        let c = choices
            .into_iter()
            .find(|v| v.from == from)
            .context("已选来源不可用")?;
        let ss = d.sector as u64;
        let step = (1 << 20) / ss;
        let count = if self.all && c.adjacent {
            c.limit
        } else {
            quantity(&self.amount)?
                .checked_mul(step)
                .context("扩容数值过大")?
        };
        ensure!(count > 0 && count <= c.limit, "划入容量超出可选范围");
        Plan::create(d.table.as_ref().context("缺少分区表")?, n, from, count)
    }

    pub(super) fn draw(&mut self, ui: &mut Ui, t: Theme, d: &Media, n: u32) {
        let choices = available(d, n);
        if choices.is_empty() {
            t.note(ui, loc("本盘没有可用未分配区或可缩小的其他数据分区。"));
            return;
        }
        let old = self.from;
        if self.target != Some(n) || !choices.iter().any(|c| Some(c.from) == self.from) {
            self.from = Some(choices[0].from);
        }
        let title = choices.iter().find(|v| Some(v.from) == self.from).unwrap();
        ui.horizontal_wrapped(|ui| {
            ui.label(loc("空间来源"));
            ComboBox::from_id_salt("extend-source")
                .width(286.)
                .selected_text(&title.caption)
                .show_ui(ui, |ui| {
                    for c in &choices {
                        ui.selectable_value(&mut self.from, Some(c.from), &c.caption);
                    }
                });
        });
        let selected = choices.iter().find(|v| Some(v.from) == self.from).unwrap();
        let ss = d.sector as u64;
        let max = selected.limit / ((1 << 20) / ss);
        if self.target != Some(n) || old != self.from {
            self.target = Some(n);
            self.amount = (max / 4).clamp(1, 10240).to_string();
            self.all = selected.adjacent;
        }
        ui.horizontal_wrapped(|ui| {
            if selected.adjacent {
                ui.add_enabled(max > 0, Checkbox::new(&mut self.all, loc("用完右侧空闲区")));
            }
            if !self.all {
                ui.label(loc("划入"));
                field(ui, &mut self.amount, 89., "MiB");
                ui.label("MiB");
                let mut number = quantity(&self.amount).unwrap_or(1).clamp(1, max.max(1));
                if ui
                    .add(Slider::new(&mut number, 1..=max.max(1)).show_value(false))
                    .changed()
                {
                    self.amount = number.to_string()
                }
                t.tip(ui, format!("上限 {max} MiB"));
            }
        });
        let plan = match self.plan(d, n) {
            Ok(v) => v,
            Err(e) => {
                t.note(ui, e.to_string());
                return;
            }
        };
        ui.add_space(5.);
        let before = d
            .areas
            .iter()
            .find(|p| p.number == n)
            .map_or(0, |v| v.bytes);
        let plus = plan.sectors * ss;
        ui.horizontal_wrapped(|ui| {
            t.pill(
                ui,
                format!("{}   →   {}", bytes(before), bytes(before + plus)),
                t.accent,
                t.tint,
            );
            t.pill(ui, format!("+ {}", bytes(plus)), t.green, t.mint);
            t.tip(ui, format!("按顺序调整 {} 个分区", plan.changes.len()));
        });
        ui.add_space(3.);
        for shift in &plan.changes {
            ui.horizontal_wrapped(|ui| {
                let color = COLORS[(shift.number.saturating_sub(1) as usize) % COLORS.len()];
                let (rect, _) = ui.allocate_exact_size(vec2(9., 9.), Sense::hover());
                ui.painter().rect_filled(rect, 3., color);
                let action = match shift.size.cmp(&shift.count) {
                    std::cmp::Ordering::Less => "缩小",
                    std::cmp::Ordering::Equal => "移动",
                    std::cmp::Ordering::Greater => "扩展",
                };
                ui.label(strong(
                    format!("#{}   {}  {}", shift.number, loc(action), shift.fs),
                    14.,
                    t.text,
                ));
                t.tip(
                    ui,
                    if shift.start == shift.next {
                        format!("LBA {}", shift.start)
                    } else {
                        format!("LBA {}  →  {}", shift.start, shift.next)
                    },
                );
                if shift.size != shift.count {
                    t.tip(
                        ui,
                        format!(
                            "{}   →   {}",
                            bytes(shift.count * ss),
                            bytes(shift.size * ss)
                        ),
                    )
                }
            });
        }
        t.tip(ui,loc("划转后各分区仍然独立。实际可缩小的容量取决于卷尾分布。写入新镜像并核对在用文件内容，不保留删除记录的可恢复性。"));
    }
}
