use super::{now, platform, Mode, Settings};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// Reuse the existing system sample while idle. No dedicated sampling or burner
// threads exist unless an explicitly enabled revision has been accepted.
static LAST_CPU: AtomicU32 = AtomicU32::new(0);
pub(crate) fn observe(percent: f64, cores: usize) {
    LAST_CPU.store((percent * cores as f64).round() as u32, Relaxed);
}
pub(super) fn sampled() -> u32 {
    LAST_CPU.load(Relaxed)
}

#[derive(Default, Clone, Copy)]
pub(super) struct Reading {
    pub running: bool,
    pub natural: u32,
    pub extra: u32,
    pub error: Option<&'static str>,
}
pub(super) struct Load {
    stop: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
    reading: Arc<Mutex<Reading>>,
}
impl Drop for Load {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
impl Load {
    pub(super) fn reading(&self) -> Reading {
        let mut r = *self.reading.lock().unwrap_or_else(|e| e.into_inner());
        if r.running && self.worker.as_ref().is_some_and(|w| w.is_finished()) {
            r.running = false;
            r.error = Some("keepalive_worker_stopped");
            r.extra = 0;
        }
        r
    }
    pub(super) fn start(cfg: Settings, expiry: Option<u64>) -> io::Result<Self> {
        let (stop, rx) = mpsc::channel();
        let reading = Arc::new(Mutex::new(Reading {
            running: true,
            natural: sampled(),
            ..Reading::default()
        }));
        let current = reading.clone();
        let worker = thread::Builder::new()
            .name("cpu-control".into())
            .spawn(move || {
                let result = run(cfg, expiry, rx, &current);
                let mut v = current.lock().unwrap();
                v.running = false;
                v.extra = 0;
                v.error = result.err();
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            reading,
        })
    }
}
#[derive(Default)]
struct Shared {
    quit: AtomicBool,
    duty: AtomicU32,
    micros: AtomicU64,
    failed: AtomicBool,
}
#[derive(Default)]
struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.quit.store(true, Relaxed);
        for t in self.threads.drain(..) {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}
impl Pool {
    fn set(&mut self, centi: u32) -> Result<(), &'static str> {
        if self.shared.failed.load(Relaxed) || self.threads.iter().any(JoinHandle::is_finished) {
            return Err("keepalive_cpu_clock_error");
        }
        while self.threads.len() < centi.div_ceil(100) as usize {
            let index = self.threads.len() as u32;
            let shared = self.shared.clone();
            let handle = thread::Builder::new()
                .name(format!("cpu-idle-{index}"))
                .stack_size(256 * 1024)
                .spawn(move || {
                    platform::background();
                    if burn(index, &shared).is_none() {
                        shared.failed.store(true, Relaxed);
                    }
                })
                .map_err(|_| "keepalive_thread_error")?;
            self.threads.push(handle);
        }
        self.shared.duty.store(centi, Relaxed);
        Ok(())
    }
}
// 1 centi-vCPU = at most 1 ms of work per 100 ms frame. Missed frames are
// never replayed. A low-priority thread yields to normal tasks even at 100%.
fn burn(index: u32, s: &Shared) -> Option<()> {
    let mut prev = platform::spent()?;
    while !s.quit.load(Relaxed) {
        let start = Instant::now();
        let slice = s.duty.load(Relaxed).saturating_sub(index * 100).min(100);
        let end = start + Duration::from_millis(slice as u64);
        while Instant::now() < end && !s.quit.load(Relaxed) {
            let until = (Instant::now() + Duration::from_millis(5)).min(end);
            while Instant::now() < until && !s.quit.load(Relaxed) {
                for _ in 0..128 {
                    std::hint::spin_loop();
                }
            }
            let spent = platform::spent()?;
            s.micros
                .fetch_add(spent.saturating_sub(prev).as_micros() as u64, Relaxed);
            prev = spent;
        }
        let next = start + Duration::from_millis(100);
        while !s.quit.load(Relaxed) {
            let remaining = next.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::park_timeout(remaining);
        }
    }
    Some(())
}

fn demand(cfg: Settings, natural: u32) -> u32 {
    match cfg.mode {
        Mode::Fixed => cfg.target_centi,
        Mode::Smart => cfg.target_centi.saturating_sub(natural),
    }
}
fn run(
    cfg: Settings,
    expiry: Option<u64>,
    rx: mpsc::Receiver<()>,
    reading: &Mutex<Reading>,
) -> Result<(), &'static str> {
    let deadline = expiry.map(|e| {
        Instant::now() + Duration::from_secs(e.saturating_sub(now()).min(cfg.duration_secs as u64))
    });
    let mut pool = Pool::default();
    let mut meter = platform::Meter::new();
    let mut prev = Instant::now();
    let mut smooth: Option<f64> = None;
    if cfg.mode == Mode::Fixed {
        pool.set(cfg.target_centi)?;
    }
    let mut check = Instant::now();
    loop {
        let interval = Duration::from_secs(1);
        let wait = deadline.map_or(interval, |t| {
            interval.min(t.saturating_duration_since(Instant::now()))
        });
        if !matches!(rx.recv_timeout(wait), Err(mpsc::RecvTimeoutError::Timeout)) {
            break;
        }
        if expiry.is_some_and(|e| now() >= e) || deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        if check.elapsed() >= Duration::from_secs(5) {
            if cfg.target_centi > platform::capacity() {
                return Err("keepalive_capacity_changed");
            }
            check = Instant::now();
        }
        let tick = Instant::now();
        let dt = tick.duration_since(prev).as_secs_f64();
        prev = tick;
        let extra = pool.shared.micros.swap(0, Relaxed) as f64 / 10_000.0 / dt;
        let cpu = meter.usage(dt) * 100.;
        if !cpu.is_finite() {
            return Err("keepalive_cpu_sample_error");
        }
        let raw = (cpu - extra).max(0.0);
        // Avoid feedback oscillations; a sudden fall in activity replenishes quickly.
        let avg = smooth.map_or(raw, |old| {
            let weight = if raw < old { 0.8 } else { 0.55 };
            raw * weight + old * (1.0 - weight)
        });
        smooth = Some(avg);
        pool.set(demand(cfg, avg.round() as u32))?;
        *reading.lock().unwrap() = Reading {
            running: true,
            natural: raw.round() as u32,
            extra: extra.round() as u32,
            error: None,
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn smart_only_covers_gap_and_fixed_is_independent() {
        let mut cfg = Settings {
            enabled: true,
            target_centi: 35,
            ..Settings::default()
        };
        assert_eq!(demand(cfg, 0), 35);
        assert_eq!(demand(cfg, 30), 5);
        assert_eq!(demand(cfg, 35), 0);
        assert_eq!(demand(cfg, 890), 0);
        cfg.mode = Mode::Fixed;
        assert_eq!(demand(cfg, 890), 35);
        cfg.target_centi = 875;
        assert_eq!(demand(cfg, 0), 875);
    }
    #[test]
    fn clocked_load_ends_locally_without_server() {
        let cfg = Settings {
            enabled: true,
            mode: Mode::Fixed,
            target_centi: 1,
            duration_secs: 1800,
            resume: false,
        };
        let l = Load::start(cfg, Some(now() + 1)).unwrap();
        for _ in 0..80 {
            if !l.reading().running {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let r = l.reading();
        assert!(!r.running);
        assert_eq!(r.extra, 0);
        assert_eq!(r.error, None);
    }
    #[test]
    #[ignore = "short CPU accounting smoke test for an idle host"]
    fn fixed_time_accounting_smoke() {
        let cfg = Settings {
            enabled: true,
            mode: Mode::Fixed,
            target_centi: 10,
            ..Settings::default()
        };
        let l = Load::start(cfg, None).unwrap();
        thread::sleep(Duration::from_millis(2350));
        let r = l.reading();
        println!("measured: {} centi-vCPU", r.extra);
        assert!(r.running && r.error.is_none());
        assert!((3..=15).contains(&r.extra));
        let t = Instant::now();
        drop(l);
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
