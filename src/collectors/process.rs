use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::ffi::CStr;
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::collectors::read_bounded_string;
use crate::model::ProcessInfo;

/// Target averaging window for per-process CPU% (matches `top`'s 3s default for
/// ~0.3% resolution instead of coarse 1.0% jiffy steps).
const MIN_CPU_WINDOW: Duration = Duration::from_secs(3);

/// Small jitter tolerance so a 1000ms ticker aligns cleanly with a 3000ms process interval.
const INTERVAL_JITTER_MARGIN: Duration = Duration::from_millis(50);

/// Fallback interval between `/proc/<pid>/fd` scans when kernel `v3d` `gpu_stats` is unavailable.
const GPU_FD_FALLBACK_INTERVAL: Duration = Duration::from_secs(5);

/// Cap per-process `/proc/<pid>/fd` inspection to avoid stalling on huge `ulimit -n` processes.
const MAX_INSPECTED_FDS_PER_PROC: usize = 4096;

#[derive(Debug, Clone, Copy)]
struct PrevProcSample {
    starttime: u64,
    cpu_ticks: u64,
    gpu_ns: Option<u64>,
}

#[derive(Debug)]
struct Candidate {
    pid: u32,
    name_buf: [u8; 32],
    name_len: u8,
    state: u8,
    cpu_percent: f32,
    gpu_percent: Option<f32>,
    memory_rss_bytes: u64,
    threads: u32,
}

impl Candidate {
    fn to_process_info(&self) -> ProcessInfo {
        let name = String::from_utf8_lossy(&self.name_buf[..self.name_len as usize]).into_owned();
        let state = (self.state as char).to_string();
        ProcessInfo {
            pid: self.pid,
            name,
            state,
            cpu_percent: self.cpu_percent,
            gpu_percent: self.gpu_percent,
            memory_rss_bytes: self.memory_rss_bytes,
            threads: self.threads,
        }
    }
}

#[derive(Debug)]
pub struct ProcessCollector {
    top_n: usize,
    refresh_interval: Duration,
    max_history_entries: usize,
    page_size: u64,
    clk_tck: f64,
    has_dri: bool,
    history: VecDeque<(Instant, HashMap<u32, PrevProcSample>)>,
    spare_map: Option<HashMap<u32, PrevProcSample>>,
    candidates: Vec<Candidate>,
    cached_processes: Vec<ProcessInfo>,
    last_scan: Option<Instant>,
    last_gpu_fd_scan: Option<Instant>,
    fd_path_buf: String,
}

impl ProcessCollector {
    pub fn new(top_n: usize, refresh_interval: Duration) -> Self {
        let interval_ms = refresh_interval.as_millis().max(1);
        let max_history_entries = MIN_CPU_WINDOW
            .as_millis()
            .div_ceil(interval_ms)
            .clamp(1, 10) as usize;
        Self {
            top_n,
            refresh_interval,
            max_history_entries,
            page_size: system_page_size(),
            clk_tck: system_clk_tck(),
            has_dri: Path::new("/dev/dri").exists(),
            history: VecDeque::with_capacity(max_history_entries + 1),
            spare_map: None,
            candidates: Vec::with_capacity(192),
            cached_processes: Vec::with_capacity(top_n),
            last_scan: None,
            last_gpu_fd_scan: None,
            fd_path_buf: String::with_capacity(64),
        }
    }

    /// Collect top-N processes.
    ///
    /// Reuses the cached process list between `refresh_interval` ticks so `/proc`
    /// is not rescanned every second while core metrics still stream at 1s.
    /// When `has_v3d_stats` is true and `gpu_active` is false, `/proc/<pid>/fd` scanning
    /// is skipped completely because the kernel GPU counters confirm zero GPU work.
    pub fn collect(&mut self, has_v3d_stats: bool, gpu_active: bool) -> Vec<ProcessInfo> {
        if self.top_n == 0 {
            return Vec::new();
        }

        let now = Instant::now();
        let effective_interval = self.refresh_interval.saturating_sub(INTERVAL_JITTER_MARGIN);
        if let Some(last) = self.last_scan
            && now.duration_since(last) < effective_interval
        {
            return self.cached_processes.clone();
        }
        self.last_scan = Some(now);

        let scan_gpu_fds = self.has_dri
            && if has_v3d_stats {
                gpu_active
            } else {
                gpu_active
                    || self
                        .last_gpu_fd_scan
                        .is_none_or(|t| now.duration_since(t) >= GPU_FD_FALLBACK_INTERVAL)
            };
        if scan_gpu_fds {
            self.last_gpu_fd_scan = Some(now);
        }

        // Reuse the previously evicted HashMap while keeping all past window
        // snapshots available during `scan_proc`.
        let mut next_samples = self
            .spare_map
            .take()
            .unwrap_or_else(|| HashMap::with_capacity(192));
        next_samples.clear();

        self.candidates.clear();
        self.scan_proc(now, scan_gpu_fds, &mut next_samples);

        if self.history.len() >= self.max_history_entries {
            self.spare_map = self.history.pop_front().map(|(_, m)| m);
        }
        self.history.push_back((now, next_samples));

        self.candidates.sort_by(|a, b| {
            let a_score = a.cpu_percent + a.gpu_percent.unwrap_or(0.0);
            let b_score = b.cpu_percent + b.gpu_percent.unwrap_or(0.0);
            b_score
                .total_cmp(&a_score)
                .then_with(|| b.memory_rss_bytes.cmp(&a.memory_rss_bytes))
                .then_with(|| a.pid.cmp(&b.pid))
        });

        self.cached_processes = self
            .candidates
            .iter()
            .take(self.top_n)
            .map(Candidate::to_process_info)
            .collect();
        self.cached_processes.clone()
    }

    #[cfg(unix)]
    fn scan_proc(
        &mut self,
        now: Instant,
        scan_gpu_fds: bool,
        next_samples: &mut HashMap<u32, PrevProcSample>,
    ) {
        let Some(mut proc_dir) = ProcDir::open() else {
            return;
        };
        let proc_fd = proc_dir.fd();
        let mut rel_path = [0u8; 32];
        let mut stat_bytes = [0u8; 1024];

        while let Some(name_bytes) = proc_dir.next_name() {
            let Some(pid) = parse_ascii_u32(name_bytes) else {
                continue;
            };

            // Build "<pid>/stat\0" on the stack and open relative to `/proc` dirfd.
            let name_len = name_bytes.len();
            if name_len + 6 > rel_path.len() {
                continue;
            }
            rel_path[..name_len].copy_from_slice(name_bytes);
            rel_path[name_len..name_len + 6].copy_from_slice(b"/stat\0");
            let Ok(rel_cpath) = CStr::from_bytes_with_nul(&rel_path[..name_len + 6]) else {
                continue;
            };

            let n = read_small_file_at(proc_fd, rel_cpath, &mut stat_bytes);
            if n == 0 {
                continue;
            }
            let Some(parsed) = parse_proc_pid_stat(&stat_bytes[..n]) else {
                continue;
            };

            let gpu_ns = if scan_gpu_fds && parsed.rss_pages > 0 {
                read_proc_gpu_ns(pid, &mut self.fd_path_buf)
            } else {
                None
            };

            let (cpu_percent, gpu_percent) =
                self.compute_percentages(now, pid, parsed.starttime, parsed.cpu_ticks, gpu_ns);

            next_samples.insert(
                pid,
                PrevProcSample {
                    starttime: parsed.starttime,
                    cpu_ticks: parsed.cpu_ticks,
                    gpu_ns,
                },
            );

            let mut name_buf = [0u8; 32];
            let comm_len = parsed.comm.len().min(name_buf.len());
            name_buf[..comm_len].copy_from_slice(&parsed.comm[..comm_len]);

            self.candidates.push(Candidate {
                pid,
                name_buf,
                name_len: comm_len as u8,
                state: parsed.state.as_bytes().first().copied().unwrap_or(b'?'),
                cpu_percent,
                gpu_percent,
                memory_rss_bytes: parsed.rss_pages.saturating_mul(self.page_size),
                threads: parsed.threads,
            });
        }
    }

    #[cfg(not(unix))]
    fn scan_proc(
        &mut self,
        _now: Instant,
        _scan_gpu_fds: bool,
        _next_samples: &mut HashMap<u32, PrevProcSample>,
    ) {
    }

    fn compute_percentages(
        &self,
        now: Instant,
        pid: u32,
        starttime: u64,
        cpu_ticks: u64,
        gpu_ns: Option<u64>,
    ) -> (f32, Option<f32>) {
        let mut cpu_percent = 0.0f32;
        let mut gpu_percent = gpu_ns.map(|_| 0.0f32);

        for (prev_time, prev_map) in &self.history {
            if let Some(prev) = prev_map.get(&pid) {
                if prev.starttime != starttime {
                    continue;
                }
                let dt = now.duration_since(*prev_time);
                let dt_secs = dt.as_secs_f64();
                if dt_secs > 0.0 {
                    let tick_delta = cpu_ticks.saturating_sub(prev.cpu_ticks);
                    let pct =
                        ((tick_delta as f64 / self.clk_tck) / dt_secs * 100.0).max(0.0) as f32;
                    cpu_percent = if pct.is_finite() { pct } else { 0.0 };

                    if let (Some(prev_gpu), Some(curr_gpu)) = (prev.gpu_ns, gpu_ns) {
                        let dt_ns = dt.as_nanos() as u64;
                        if dt_ns > 0 {
                            let delta_ns = curr_gpu.saturating_sub(prev_gpu);
                            let gpct = ((delta_ns as f64 / dt_ns as f64) * 100.0)
                                .clamp(0.0, 100.0) as f32;
                            gpu_percent = Some(if gpct.is_finite() { gpct } else { 0.0 });
                        }
                    }
                }
                break;
            }
        }

        (cpu_percent, gpu_percent)
    }
}

#[cfg(unix)]
struct ProcDir {
    dir: *mut libc::DIR,
    fd: libc::c_int,
}

#[cfg(unix)]
impl ProcDir {
    fn open() -> Option<Self> {
        let ptr = unsafe { libc::opendir(c"/proc".as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let fd = unsafe { libc::dirfd(ptr) };
        if fd < 0 {
            unsafe {
                libc::closedir(ptr);
            }
            return None;
        }
        Some(Self { dir: ptr, fd })
    }

    fn fd(&self) -> libc::c_int {
        self.fd
    }

    fn next_name(&mut self) -> Option<&[u8]> {
        let entry = unsafe { libc::readdir(self.dir) };
        if entry.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        Some(name.to_bytes())
    }
}

#[cfg(unix)]
impl Drop for ProcDir {
    fn drop(&mut self) {
        unsafe {
            libc::closedir(self.dir);
        }
    }
}

#[cfg(unix)]
fn read_small_file_at(dirfd: libc::c_int, rel_cpath: &CStr, buf: &mut [u8]) -> usize {
    let fd = unsafe {
        libc::openat(
            dirfd,
            rel_cpath.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return 0;
    }
    let owned_fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut total = 0usize;
    while total < buf.len() {
        let n = unsafe {
            libc::read(
                owned_fd.as_raw_fd(),
                buf[total..].as_mut_ptr().cast::<libc::c_void>(),
                buf.len() - total,
            )
        };
        if n > 0 {
            total += n as usize;
        } else if n == 0 {
            break;
        } else if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        } else {
            break;
        }
    }
    total
}

fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut val = 0u32;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(val)
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedProcStat<'a> {
    pub comm: &'a [u8],
    pub state: &'a str,
    pub cpu_ticks: u64,
    pub threads: u32,
    pub starttime: u64,
    pub rss_pages: u64,
}

/// Zero-allocation parser for `/proc/[pid]/stat`, handling spaces, parentheses,
/// and arbitrary non-UTF-8 bytes in `comm`.
pub fn parse_proc_pid_stat(stat_bytes: &[u8]) -> Option<ParsedProcStat<'_>> {
    let open = stat_bytes.iter().position(|&b| b == b'(')?;
    let close = stat_bytes.iter().rposition(|&b| b == b')')?;
    if close <= open {
        return None;
    }

    let comm = &stat_bytes[open + 1..close];
    let rest = std::str::from_utf8(&stat_bytes[close + 1..])
        .ok()?
        .trim_start();
    let mut fields = rest.split_whitespace();

    // Fields after `(comm)`:
    // 0: state, 11: utime, 12: stime, 17: num_threads, 19: starttime, 21: rss
    let state = fields.next()?;
    let utime = fields.nth(10)?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    let threads = fields.nth(4)?.parse::<u32>().unwrap_or(1);
    let starttime = fields.nth(1)?.parse::<u64>().ok()?;
    let rss_pages = fields.nth(1)?.parse::<i64>().ok().map(|v| v.max(0) as u64)?;

    Some(ParsedProcStat {
        comm,
        state,
        cpu_ticks: utime.saturating_add(stime),
        threads,
        starttime,
        rss_pages,
    })
}

/// Inspect `/proc/[pid]/fd/*` symlinks and only read `/proc/[pid]/fdinfo/<fd>`
/// for descriptors pointing to `/dev/dri/*`.
fn read_proc_gpu_ns(pid: u32, fd_path_buf: &mut String) -> Option<u64> {
    fd_path_buf.clear();
    let _ = write!(fd_path_buf, "/proc/{pid}/fd");
    let entries = fs::read_dir(&*fd_path_buf).ok()?;

    let mut seen_clients = HashSet::new();
    let mut total_gpu_ns: Option<u64> = None;

    for entry in entries.flatten().take(MAX_INSPECTED_FDS_PER_PROC) {
        let fname = entry.file_name();
        let Some(fd_name) = fname.to_str() else {
            continue;
        };
        if fd_name.is_empty() || !fd_name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if !target.starts_with("/dev/dri") {
            continue;
        }
        fd_path_buf.clear();
        let _ = write!(fd_path_buf, "/proc/{pid}/fdinfo/{fd_name}");
        let Some(content) = read_bounded_string(&*fd_path_buf, 16 * 1024) else {
            continue;
        };
        if let Some((client_id, engine_ns)) = parse_drm_fdinfo(&content) {
            if let Some(id) = client_id
                && !seen_clients.insert(id)
            {
                continue;
            }
            total_gpu_ns = Some(total_gpu_ns.unwrap_or(0).saturating_add(engine_ns));
        }
    }

    total_gpu_ns
}

/// Parse a single `/proc/[pid]/fdinfo/<fd>` file for DRM client ID and total engine ns.
pub fn parse_drm_fdinfo(content: &str) -> Option<(Option<String>, u64)> {
    let mut client_id = None;
    let mut total_ns = 0u64;
    let mut found_engine = false;

    for line in content.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        if key == "drm-client-id" && !val.is_empty() {
            client_id = Some(val.to_string());
        } else if key.starts_with("drm-engine-")
            && let Some(ns) = parse_duration_to_ns(val)
        {
            found_engine = true;
            total_ns = total_ns.saturating_add(ns);
        }
    }

    found_engine.then_some((client_id, total_ns))
}

fn parse_duration_to_ns(raw: &str) -> Option<u64> {
    let mut parts = raw.split_whitespace();
    let val: u64 = parts.next()?.parse().ok()?;
    let unit = parts.next().unwrap_or("ns");
    match unit {
        "ns" => Some(val),
        "us" => Some(val.saturating_mul(1_000)),
        "ms" => Some(val.saturating_mul(1_000_000)),
        "s" => Some(val.saturating_mul(1_000_000_000)),
        _ => None,
    }
}

#[cfg(unix)]
fn system_page_size() -> u64 {
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 { ps as u64 } else { 4096 }
}

#[cfg(not(unix))]
fn system_page_size() -> u64 {
    4096
}

#[cfg(unix)]
fn system_clk_tck() -> f64 {
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if tck > 0 { tck as f64 } else { 100.0 }
}

#[cfg(not(unix))]
fn system_clk_tck() -> f64 {
    100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_name() {
        let fixture = b"1234 (my (weird) proc) S 1 1234 1234 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 4 0 1000 50000000 1024 18446744073709551615\n";
        let parsed = parse_proc_pid_stat(fixture).expect("should parse stat");
        assert_eq!(parsed.comm, b"my (weird) proc");
        assert_eq!(parsed.state, "S");
        assert_eq!(parsed.cpu_ticks, 300);
        assert_eq!(parsed.threads, 4);
        assert_eq!(parsed.starttime, 1000);
        assert_eq!(parsed.rss_pages, 1024);
    }

    #[test]
    fn parses_proc_stat_with_non_utf8_comm() {
        let fixture = b"5678 (evil\xff\xfeproc) R 1 5678 5678 0 -1 4194304 0 0 0 0 120 30 0 0 20 0 2 0 98765 4096000 512 18446744073709551615\n";
        let parsed = parse_proc_pid_stat(fixture).expect("non-UTF-8 comm must still parse");
        assert_eq!(parsed.comm, b"evil\xff\xfeproc");
        assert_eq!(parsed.state, "R");
        assert_eq!(parsed.cpu_ticks, 150);
        assert_eq!(parsed.threads, 2);
        assert_eq!(parsed.starttime, 98765);
        assert_eq!(parsed.rss_pages, 512);
    }

    #[test]
    fn pid_reuse_resets_cpu_and_gpu_percentages() {
        let mut collector = ProcessCollector::new(10, Duration::from_secs(1));
        collector.clk_tck = 100.0;

        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);

        let mut prev_map = HashMap::new();
        prev_map.insert(
            42,
            PrevProcSample {
                starttime: 1000,
                cpu_ticks: 100,
                gpu_ns: Some(100_000_000),
            },
        );
        collector.history.push_back((t0, prev_map));

        // Same PID and same starttime: normal delta calculation.
        let (cpu_same, gpu_same) =
            collector.compute_percentages(t1, 42, 1000, 150, Some(600_000_000));
        assert!((cpu_same - 50.0).abs() < 0.01);
        assert!((gpu_same.unwrap() - 50.0).abs() < 0.01);

        // Same PID but new starttime (PID reused): must not subtract old process ticks.
        let (cpu_reused, gpu_reused) =
            collector.compute_percentages(t1, 42, 2000, 500, Some(900_000_000));
        assert_eq!(cpu_reused, 0.0);
        assert_eq!(gpu_reused, Some(0.0));
    }

    #[test]
    fn parses_v3d_drm_fdinfo() {
        let fixture = "\
pos:    0
flags:  02100002
drm-driver:     v3d
drm-client-id:  42
drm-engine-bin: 1500000 ns
drm-engine-render: 2500 us
drm-engine-tfu: 0 ns
";
        let (client_id, total_ns) = parse_drm_fdinfo(fixture).expect("should parse drm fdinfo");
        assert_eq!(client_id.as_deref(), Some("42"));
        assert_eq!(total_ns, 4_000_000);
    }

    #[test]
    fn parses_ascii_pid() {
        assert_eq!(parse_ascii_u32(b"12345"), Some(12345));
        assert_eq!(parse_ascii_u32(b"self"), None);
        assert_eq!(parse_ascii_u32(b""), None);
    }
}
