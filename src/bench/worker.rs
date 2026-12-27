use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

const SAMPLE_MS: u128 = 250;

// Sixteen latency bins per power of two. Report the upper edge in us.
fn bin(us: u64) -> usize {
    if us < 16 {
        return us as usize;
    }
    let power = (63 - us.leading_zeros()) as usize;
    ((power - 3) * 16 + ((us >> (power - 4)) as usize - 16)).min(511)
}
fn upper(b: usize) -> u64 {
    if b < 16 {
        return b as u64;
    }
    (((b % 16 + 17) as u64) << (b / 16 - 1)) - 1
}
struct Track {
    ops: u64,
    time_ns: u128,
    max_us: u64,
    hist: [u64; 512],
    timeline: Vec<u64>,
}
impl Track {
    fn new() -> Self {
        Self {
            ops: 0,
            time_ns: 0,
            max_us: 0,
            hist: [0; 512],
            timeline: vec![0; 256],
        }
    }
    fn add(&mut self, time: Duration, age: Duration) {
        self.ops += 1;
        let us = time.as_nanos().div_ceil(1000) as u64;
        self.time_ns += time.as_nanos();
        self.max_us = self.max_us.max(us);
        self.hist[bin(us)] += 1;
        let sample = (age.as_millis() / SAMPLE_MS).min(255) as usize;
        self.timeline[sample] += 1;
    }
    fn merge(&mut self, other: Self) {
        self.ops += other.ops;
        self.time_ns += other.time_ns;
        self.max_us = self.max_us.max(other.max_us);
        for (v, n) in self.hist.iter_mut().zip(other.hist) {
            *v += n
        }
        for (v, n) in self.timeline.iter_mut().zip(other.timeline) {
            *v += n
        }
    }
    fn stats(mut self, elapsed: f64, size: u64) -> Statistics {
        let mut left = self.ops * 95;
        let p95 = self
            .hist
            .iter()
            .position(|n| {
                left = left.saturating_sub(n * 100);
                left == 0
            })
            .unwrap_or(511);
        let interval = SAMPLE_MS as f64 / 1000.;
        let mut n = ((elapsed / interval).ceil() as usize).clamp(1, self.timeline.len());
        if n > 1 && elapsed - interval * ((n - 1) as f64) < 0.04 {
            n -= 1;
            let rest = self.timeline[n];
            self.timeline[n - 1] += rest
        }
        let mut low = f64::MAX;
        let mut high = 0_f64;
        let mut samples = Vec::with_capacity(n);
        for (i, &count) in self.timeline.iter().take(n).enumerate() {
            let span = if i + 1 < n {
                interval
            } else {
                (elapsed - interval * i as f64).max(1e-6)
            };
            let value = (count * size) as f64 / MIB as f64 / span;
            low = low.min(value);
            high = high.max(value);
            samples.push(value as f32)
        }
        Statistics {
            operations: self.ops,
            bytes: self.ops * size,
            mib_s: (self.ops * size) as f64 / MIB as f64 / elapsed,
            iops: self.ops as f64 / elapsed,
            mean_us: self.time_ns as f64 / 1000. / self.ops.max(1) as f64,
            p95_us: upper(p95).min(self.max_us),
            worst_us: self.max_us,
            min_mib_s: low,
            max_mib_s: high,
            samples_mib_s: samples,
        }
    }
}
struct Lane<'a> {
    req: Request<'a>,
    submitted: Option<(Instant, bool)>,
    cursor: usize,
}
struct Task<'a> {
    file: &'a File,
    tile: &'a [u8],
    plan: &'a Plan,
    load: Load,
    meter: &'a Meter,
    stop: &'a AtomicBool,
    start: Instant,
}

fn next_random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as usize
}
impl Task<'_> {
    fn work(&self, tid: usize, first: usize, map: &mut [u16]) -> Result<([Track; 2], bool)> {
        let depth = self.load.queue as usize;
        let size = self.load.kib as usize * 1024;
        let pages = size / PAGE;
        let blocks = map.len() / pages;
        let per_worker = self.plan.limit_mib as usize * MIB / size / self.load.threads as usize;
        let mut writes = 0usize;
        let mut seq = tid;
        let mut seed = 0x38bbc240174e650bu64 ^ (tid as u64 + 1);
        let mut tracks = [Track::new(), Track::new()];
        let mut lanes = Vec::with_capacity(depth);
        for _ in 0..depth {
            lanes.push(Lane {
                req: Request::new(self.file, size)?,
                submitted: None,
                cursor: 0,
            })
        }
        let mut stopped = false;
        let end = self.start + Duration::from_secs(self.plan.seconds.into());
        let mut sample = 0;
        let mut last = Instant::now();
        while !stopped {
            for (id, lane) in lanes.iter_mut().enumerate() {
                self.meter.check()?;
                ensure!(!self.stop.load(Ordering::Relaxed), "同组测速线程已停止");
                if let Some((start, write)) = lane.submitted.take() {
                    lane.req.complete(self.meter)?;
                    let now = Instant::now();
                    tracks[write as usize].add(now - start, now - self.start);
                    if tid == 0 && now.duration_since(last).as_millis() >= 125 {
                        let count = tracks[0].ops + tracks[1].ops;
                        self.meter.progress(
                            (now - self.start).as_millis() as u64,
                            self.plan.seconds as u64 * 1000,
                        );
                        self.meter.sample(
                            ((count - sample) * size as u64) as f32
                                / MIB as f32
                                / (now - last).as_secs_f32(),
                        );
                        last = now;
                        sample = count;
                    }
                }
                if stopped
                    || Instant::now() >= end
                    || (self.load.mode != Mode::Read && writes >= per_worker)
                {
                    stopped = true;
                    continue;
                }
                // Each thread owns a disjoint slice. In each slice queue slot j
                // owns only block numbers congruent to j modulo the depth.
                let count = (blocks - 1 - id) / depth + 1;
                let position = if self.load.random {
                    next_random(&mut seed) % count
                } else {
                    lane.cursor
                };
                lane.cursor = (position + 1) % count;
                let block = id + position * depth;
                let write = match self.load.mode {
                    Mode::Read => false,
                    Mode::Write => true,
                    Mode::Mixed => seq % 2 == 1,
                };
                seq += 1;
                if write {
                    writes += 1;
                    let origin = if self.plan.noise {
                        next_random(&mut seed) % (TILE / size) * size
                    } else {
                        0
                    };
                    lane.req
                        .bytes()
                        .copy_from_slice(&self.tile[origin..origin + size]);
                    for (i, mark) in map[block * pages..(block + 1) * pages]
                        .iter_mut()
                        .enumerate()
                    {
                        *mark = (origin / PAGE + i) as u16
                    }
                }
                let started = Instant::now();
                lane.req.submit(((block + first) * size) as u64, write)?;
                lane.submitted = Some((started, write));
            }
        }
        // Complete any requests submitted earlier in the last sweep.
        for lane in &mut lanes {
            if let Some((start, write)) = lane.submitted.take() {
                lane.req.complete(self.meter)?;
                let now = Instant::now();
                tracks[write as usize].add(now - start, now - self.start);
            }
        }
        Ok((tracks, self.load.mode != Mode::Read && writes >= per_worker))
    }
}

pub(super) fn measure(
    file: &File,
    tile: &[u8],
    marks: &mut [u16],
    plan: &Plan,
    load: Load,
    m: &Meter,
) -> Result<ResultRow> {
    let threads = load.threads as usize;
    let size = load.kib as usize * 1024;
    let pages = size / PAGE;
    let blocks = marks.len() / pages;
    let mut sum = [Track::new(), Track::new()];
    let mut limited = false;
    let stop = AtomicBool::new(false);
    let now = Instant::now();
    let task = Task {
        file,
        tile,
        plan,
        load,
        meter: m,
        stop: &stop,
        start: now,
    };
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = vec![];
        let mut remaining = marks;
        for i in 0..threads {
            let start = blocks * i / threads;
            let count = blocks * (i + 1) / threads - start;
            let (slice, rest) = remaining.split_at_mut(count * pages);
            remaining = rest;
            let t = &task;
            let h = std::thread::Builder::new().spawn_scoped(scope, move || {
                let out = t.work(i, start, slice);
                if out.is_err() {
                    t.stop.store(true, Ordering::Relaxed)
                }
                out
            });
            if h.is_err() {
                stop.store(true, Ordering::Relaxed)
            }
            handles.push(h?);
        }
        let mut failure = None;
        for handle in handles {
            match handle
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("工作线程提前退出")))
            {
                Ok((tracks, hit)) => {
                    limited |= hit;
                    for (s, t) in sum.iter_mut().zip(tracks) {
                        s.merge(t)
                    }
                }
                Err(e) => {
                    if failure.is_none() || !e.to_string().contains("同组") {
                        failure = Some(e)
                    }
                    stop.store(true, Ordering::Relaxed);
                }
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        Ok(())
    })?;
    let elapsed = now.elapsed().as_secs_f64().max(1e-6);
    let [r, w] = sum;
    ensure!(r.ops + w.ops > 0, "测试期间没有完成的 I/O");
    let row = ResultRow {
        load,
        elapsed,
        limit_reached: limited,
        read: r.stats(elapsed, size as u64),
        write: w.stats(elapsed, size as u64),
    };
    Ok(row)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn histogram() {
        for x in 0..100000u64 {
            assert!(upper(bin(x)) >= x);
            if x != 0 {
                assert!(upper(bin(x)) <= x + x / 16)
            }
        }
    }
}
