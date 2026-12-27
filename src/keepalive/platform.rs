//! Only CPU time actually consumed by keepalive threads is subtracted from total use.
//! Wall-time estimates would hide real application work under contention.
use std::thread;
use std::time::Duration;

pub(super) fn capacity() -> u32 {
    let fallback = thread::available_parallelism().map_or(1, usize::from) as u32;
    #[cfg(target_os = "linux")]
    {
        let affinity = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of_val(&set), &mut set) == 0 {
                libc::CPU_COUNT(&set) as u32
            } else {
                0
            }
        };
        let n = if affinity > 0 { affinity } else { fallback };
        let cap = linux::scope().0;
        n.saturating_mul(100)
            .min(cap.unwrap_or_else(|| fallback.saturating_mul(100)))
            .max(1)
    }
    #[cfg(not(target_os = "linux"))]
    {
        fallback.saturating_mul(100)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs,
        path::{Component, Path, PathBuf},
    };
    fn quota(q: &str, p: &str) -> Option<u32> {
        let q = q.trim().parse::<u64>().ok()?;
        let p = p.trim().parse::<u64>().ok()?;
        Some(
            q.saturating_mul(100)
                .checked_div(p)?
                .clamp(1, u32::MAX as u64) as u32,
        )
    }
    fn limit(dir: &Path, v2: bool) -> Option<u32> {
        if v2 {
            let s = fs::read_to_string(dir.join("cpu.max")).ok()?;
            let mut parts = s.split_whitespace();
            quota(parts.next()?, parts.next()?)
        } else {
            quota(
                &fs::read_to_string(dir.join("cpu.cfs_quota_us")).ok()?,
                &fs::read_to_string(dir.join("cpu.cfs_period_us")).ok()?,
            )
        }
    }
    // Walk parent quotas too. A cgroup namespace can mount the local root directly.
    pub(super) fn scope() -> (Option<u32>, Option<PathBuf>) {
        let mut cap = None;
        let mut usage = None;
        let groups = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        for line in groups.lines() {
            let mut parts = line.splitn(3, ':');
            let _ = parts.next();
            let Some(names) = parts.next() else { continue };
            let v2 = names.is_empty();
            if !v2 && !names.split(',').any(|s| s == "cpu") {
                continue;
            }
            let Some(rel) = parts.next() else { continue };
            let rel = Path::new(rel.trim_start_matches('/'));
            if rel.components().any(|p| !matches!(p, Component::Normal(_))) {
                continue;
            }
            let roots: &[&str] = if v2 {
                &["/sys/fs/cgroup"]
            } else {
                &[
                    "/sys/fs/cgroup/cpu,cpuacct",
                    "/sys/fs/cgroup/cpu",
                    "/sys/fs/cgroup/cpuacct,cpu",
                ]
            };
            for root in roots {
                let root = Path::new(root);
                if !root.is_dir() {
                    continue;
                }
                for dir in root
                    .join(rel)
                    .ancestors()
                    .take_while(|p| p.starts_with(root))
                {
                    // A systemd service's own cpu.stat excludes business processes.
                    // Use the quota's accounting domain, or the visible cgroup root
                    // when unconstrained; otherwise fall back to the system meter.
                    let file = dir.join(if v2 { "cpu.stat" } else { "cpuacct.usage" });
                    if let Some(q) = limit(dir, v2) {
                        if q <= cap.unwrap_or(u32::MAX) {
                            cap = Some(q);
                            usage = file.is_file().then_some(file);
                        }
                    } else if cap.is_none() && dir == root && file.is_file() {
                        usage = Some(file);
                    }
                }
            }
        }
        (cap, usage)
    }
    pub(super) fn seconds(path: &Path) -> Option<f64> {
        let s = fs::read_to_string(path).ok()?;
        if let Ok(ns) = s.trim().parse::<u64>() {
            return Some(ns as f64 / 1e9);
        }
        Some(
            s.lines()
                .find_map(|line| line.strip_prefix("usage_usec "))?
                .parse::<u64>()
                .ok()? as f64
                / 1e6,
        )
    }
    #[test]
    fn quota_fraction() {
        assert_eq!(quota("125000", "100000"), Some(125));
        assert_eq!(quota("max", "100000"), None);
        assert_eq!(quota("-1", "100000"), None);
        assert_eq!(quota("1", "0"), None);
    }
}

pub(super) struct Meter {
    sys: sysinfo::System,
    #[cfg(target_os = "linux")]
    group: Option<(std::path::PathBuf, f64)>,
}
impl Meter {
    pub(super) fn new() -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_cpu_usage();
        #[cfg(target_os = "linux")]
        let group = linux::scope()
            .1
            .and_then(|p| Some((p.clone(), linux::seconds(&p)?)));
        Self {
            sys,
            #[cfg(target_os = "linux")]
            group,
        }
    }
    pub(super) fn usage(&mut self, _elapsed: f64) -> f64 {
        #[cfg(target_os = "linux")]
        if let Some((path, prev)) = &mut self.group {
            if let Some(next) = linux::seconds(path) {
                let delta = next - *prev;
                *prev = next;
                if delta >= 0.0 {
                    return delta / _elapsed;
                }
            }
        }
        self.sys.refresh_cpu_usage();
        self.sys.global_cpu_info().cpu_usage() as f64 * self.sys.cpus().len() as f64 / 100.0
    }
}

#[cfg(target_os = "linux")]
pub(super) fn background() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}
#[cfg(target_os = "linux")]
pub(super) fn spent() -> Option<Duration> {
    unsafe {
        let mut ts = std::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) == 0 {
            Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
        } else {
            None
        }
    }
}
#[cfg(target_os = "macos")]
pub(super) fn background() {
    extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
    }
    unsafe {
        pthread_set_qos_class_self_np(0x09, 0);
    }
}
#[cfg(target_os = "macos")]
pub(super) fn spent() -> Option<Duration> {
    extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    Some(Duration::from_nanos(unsafe { clock_gettime_nsec_np(16) }))
}
#[cfg(windows)]
mod windows {
    use super::*;
    type Handle = *mut std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    impl FileTime {
        fn ticks(&self) -> u64 {
            (self.high as u64) << 32 | self.low as u64
        }
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> Handle;
        fn SetThreadPriority(thread: Handle, priority: i32) -> i32;
        fn GetThreadTimes(
            thread: Handle,
            created: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    pub(crate) fn background() {
        unsafe {
            SetThreadPriority(GetCurrentThread(), -2);
        }
    }
    pub(crate) fn spent() -> Option<Duration> {
        let [mut c, mut e, mut k, mut u] = [(); 4].map(|_| FileTime::default());
        let ok = unsafe { GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) };
        (ok != 0).then(|| Duration::from_nanos((k.ticks() + u.ticks()) * 100))
    }
}
#[cfg(windows)]
pub(super) use windows::{background, spent};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn background() {}
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn spent() -> Option<Duration> {
    None
}
