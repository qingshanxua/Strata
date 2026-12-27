//! User-initiated video preview. A bounded queue applies back pressure to
//! the decoder. The UI clock schedules presentation and never blocks on I/O.
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
};

struct Shot {
    pts: u64,
    frame: Display,
    device: bool,
    surface: bool,
}
type Reply = Result<Shot, String>;

pub enum MovieEvent {
    Waiting,
    Picture {
        pts: u64,
        frame: Display,
        device: bool,
        surface: bool,
    },
    End,
}
pub struct Movie {
    frames: Receiver<Reply>,
    pending: Option<Shot>,
    start: Option<(Instant, u64)>,
    stop: Arc<AtomicBool>,
}
impl Movie {
    pub fn open(clip: &Clip, fraction: f64, gpu: bool) -> Result<Self> {
        ensure!(clip.video && fraction.is_finite(), "请选择可解码的视频");
        let seek = (fraction.clamp(0., 0.995) * clip.duration as f64) as u64;
        let (tx, frames) = mpsc::sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let input = clip.clone();
        std::thread::Builder::new()
            .name("strata-video".into())
            .spawn(move || {
                let mut sent = false;
                if gpu {
                    let result = feed(&input, seek, true, &tx, &cancel, &mut sent);
                    if cancel.load(Ordering::Relaxed) || result.is_ok() {
                        return;
                    }
                    if sent {
                        let _ = tx.send(Err("图形处理路径中断，请取消硬件优先后重试".into()));
                        return;
                    }
                }
                if let Err(e) = feed(&input, seek, false, &tx, &cancel, &mut sent) {
                    let _ = tx.send(Err(e.to_string()));
                }
            })?;
        Ok(Self {
            frames,
            pending: None,
            start: None,
            stop,
        })
    }
    pub fn tick(&mut self) -> Result<MovieEvent> {
        if self.pending.is_none() {
            match self.frames.try_recv() {
                Ok(Ok(v)) => self.pending = Some(v),
                Ok(Err(e)) => bail!(e),
                Err(TryRecvError::Disconnected) => return Ok(MovieEvent::End),
                Err(TryRecvError::Empty) => return Ok(MovieEvent::Waiting),
            }
        }
        let now = Instant::now();
        let pts = self.pending.as_ref().unwrap().pts;
        let (origin, offset) = *self.start.get_or_insert((now, pts));
        let elapsed = now.duration_since(origin).as_nanos() / 100;
        if u128::from(pts.saturating_sub(offset)) > elapsed {
            return Ok(MovieEvent::Waiting);
        }
        let Shot {
            pts,
            frame,
            device,
            surface,
        } = self.pending.take().unwrap();
        Ok(MovieEvent::Picture {
            pts,
            frame,
            device,
            surface,
        })
    }
}
impl Drop for Movie {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed)
    }
}
fn feed(
    clip: &Clip,
    seek: u64,
    gpu: bool,
    tx: &SyncSender<Reply>,
    cancel: &AtomicBool,
    sent: &mut bool,
) -> Result<()> {
    let decoder = Decoder::configured(&clip.data, gpu)?;
    decoder.select(true)?;
    let (origin, pts, first) = decoder.video_start(seek)?;
    let mut initial = Some((pts, first));
    let mut last = None;
    for _ in 0..2_000_000 {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let (pts, sample) = if let Some(start) = initial.take() {
            start
        } else if let Some((time, sample)) = decoder.next(VIDEO)? {
            (time.saturating_sub(origin).max(0) as u64, sample)
        } else {
            break;
        };
        if let Some(previous) = last {
            if pts < previous || pts - previous < 300_000 {
                continue;
            }
            ensure!(
                pts - previous <= 300_000_000,
                "时间戳间隔异常，已停止连续预览"
            );
        }
        let surface = gpu && acceleration::surface(&sample);
        let tag = if surface {
            "DXGI 表面"
        } else if gpu {
            "D3D11 已接入"
        } else {
            "常规解码"
        };
        let label = format!(
            "{}  ·  {} / {}",
            tag,
            show_time(pts),
            if clip.duration > 0 {
                show_time(clip.duration)
            } else {
                "时长未知".into()
            }
        );
        let frame = picture(&sample, &decoder.video_type()?, &label)?;
        drop(sample);
        if tx
            .send(Ok(Shot {
                pts,
                frame,
                device: gpu,
                surface,
            }))
            .is_err()
        {
            return Ok(());
        }
        *sent = true;
        last = Some(pts);
    }
    ensure!(*sent, "当前时间点没有连续可读的画面");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits_and_clock() -> Result<()> {
        let clip = Clip {
            data: Arc::new(vec![0; 4]),
            mime: "video/mp4",
            duration: 1_000_000,
            video: false,
        };
        assert!(Movie::open(&clip, 0., false).is_err());
        let (tx, frames) = mpsc::sync_channel(2);
        let shot = |pts| {
            Ok(Shot {
                pts,
                frame: Display::Binary,
                device: false,
                surface: false,
            })
        };
        tx.send(shot(400_000)).ok().unwrap();
        tx.send(shot(100_400_000)).ok().unwrap();
        drop(tx);
        let mut movie = Movie {
            frames,
            pending: None,
            start: None,
            stop: Default::default(),
        };
        assert!(matches!(
            movie.tick()?,
            MovieEvent::Picture { pts: 400_000, .. }
        ));
        assert!(matches!(movie.tick()?, MovieEvent::Waiting));
        movie.start = Some((Instant::now() - std::time::Duration::from_secs(11), 400_000));
        assert!(matches!(
            movie.tick()?,
            MovieEvent::Picture {
                pts: 100_400_000,
                ..
            }
        ));
        assert!(matches!(movie.tick()?, MovieEvent::End));
        Ok(())
    }
}
