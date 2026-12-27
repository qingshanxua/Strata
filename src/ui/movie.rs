use super::*;
use strata::av::{Clip, Movie, MovieEvent, Sound};
impl Viewer {
    pub(super) fn stop_movie(&mut self) {
        self.movie = None;
        self.sound = None;
        self.movie_started = false;
    }
    pub(super) fn controls(
        &mut self,
        ui: &mut Ui,
        ctx: &eg::Context,
        t: Theme,
    ) -> Result<Option<(Clip, f64)>> {
        let Some(clip) = self.v.clip.clone() else {
            return Ok(None);
        };
        if let Some(movie) = self.movie.as_mut() {
            ctx.request_repaint_after(Duration::from_millis(12));
            match movie.tick()? {
                MovieEvent::Waiting => {}
                MovieEvent::End => {
                    self.stop_movie();
                    self.seek = 0.;
                    return Ok(None);
                }
                MovieEvent::Picture { pts, frame, .. } => {
                    if clip.duration > 0 {
                        self.seek = (pts as f64 / clip.duration as f64).clamp(0., 0.995);
                    }
                    if !self.movie_started {
                        self.movie_started = true;
                        if self.audible {
                            self.sound = Some(Sound::start(&clip, self.seek)?);
                        }
                    }
                    self.v.display = frame;
                    self.texture = None;
                }
            }
            if t.btn(ui, "暂停") {
                self.stop_movie();
            }
            if t.btn(ui, "停止") {
                self.stop_movie();
                self.seek = 0.;
                return Ok(Some((clip, 0.)));
            }
            if self.movie_started {
                t.tip(
                    ui,
                    format!(
                        "{:.1} / {:.1} s",
                        self.seek * clip.duration as f64 / 1e7,
                        clip.duration as f64 / 1e7
                    ),
                );
                if !self.audible {
                    t.tip(ui, "静音预览")
                }
            } else if self.movie.is_some() {
                t.tip(ui, "正在准备画面…")
            }
            return Ok(None);
        }
        if let Some(sound) = &self.sound {
            let now = sound.position().unwrap_or(0);
            ui.label(format!("{:.1} s", now as f64 / 1e7));
            ctx.request_repaint_after(Duration::from_millis(150));
            if t.btn(ui, "停止声音") || clip.duration > 0 && now >= clip.duration {
                self.sound = None
            }
            return Ok(None);
        }
        if !clip.video {
            if t.button(ui, Icon::Play, "播放音频", true).clicked() {
                self.sound = Some(Sound::start(&clip, 0.)?);
            }
            return Ok(None);
        }
        if t.button(
            ui,
            Icon::Play,
            if self.seek > 0. {
                "从这里播放"
            } else {
                "播放视频"
            },
            true,
        )
        .clicked()
        {
            self.movie = Some(Movie::open(&clip, self.seek, self.prefer_gpu)?);
            self.movie_started = false;
            ctx.request_repaint();
            return Ok(None);
        }
        ui.checkbox(&mut self.audible, loc("声音"))
            .on_hover_text(loc("默认静音。选中后从第一个可见画面开始播放音轨。"));
        ui.checkbox(&mut self.prefer_gpu,loc("硬件优先")).on_hover_text(loc("向 Windows 请求 D3D11 支持。首帧解码失败时会重试常规路径，接入图形设备不等于实际硬件解码。"));
        if t.btn(ui, "试听音轨") {
            self.sound = Some(Sound::start(&clip, self.seek)?)
        }
        if clip.duration > 0 {
            let mut percent = self.seek * 100.;
            let slider = ui.add(
                Slider::new(&mut percent, 0.0..=99.5)
                    .suffix("%")
                    .max_decimals(1),
            );
            self.seek = percent * 0.01;
            if t.btn(ui, "定位画面") || slider.drag_stopped() {
                return Ok(Some((clip, self.seek)));
            }
        }
        Ok(None)
    }
}
