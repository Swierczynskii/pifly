use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::model::ProcessInfo;

/// Number of past ticks retained for sliding-window CPU% calculation.
/// With a 1s sample interval this matches `top`'s 3s averaging window, giving
/// ~0.3% resolution instead of coarse 1.0% jiffy steps while still updating every 1s.
const CPU_WINDOW_TICKS: usize = 3;

/// Interval between fallback `/proc/<pid>/fd` scans when no GPU engine stats are active.
const GPU_FD_FALLBACK_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct PrevProcSample {
    cpu_ticks: u64,
    gpu_ns: Option<u64>,
}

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
    fn into_process_info(self) -> ProcessInfo {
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
    page_size: u64,
    clk_tck: f64,
    has_dri: bool,
    history: VecDeque<(Instant, HashMap<u32, PrevProcSample>)>,
    last_gpu_fd_scan: Option<Instant>,
    path_buf: String,
    fd_path_buf: String,
}

impl ProcessCollector {
    pub fn new(top_n: usize) -> Self {
        Self {
            top_n,
            page_size: system_page_size(),
            clk_tck: system_clk_tck(),
            has_dri: Path::new("/dev/dri").exists(),
            history: VecDeque::with_capacity(CPU_WINDOW_TICKS + 1),
            last_gpu_fd_scan: None,
            path_buf: String::with_capacity(64),
            fd_path_buf: String::with_capacity(64),
        }
    }

    pub fn collect(&mut self, gpu_active: bool) -> Vec<ProcessInfo> {
        if self.top_n == 0 {
            return Vec::new();
        }

        let now = Instant::now();
        let scan_gpu_fds = self.has_dri
            && (gpu_active
                || self
                    .last_gpu_fd_scan
                    .is_none_or(|t| now.duration_since(t) >= GPU_FD_FALLBACK_INTERVAL));
        if scan_gpu_fds {
            self.last_gpu_fd_scan = Some(now);
        }

        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };

        let expected = self.history.back().map_or(160, |(_, m)| m.len());
        let mut next_samples = HashMap::with_capacity(expected);
        let mut candidates = Vec::with_capacity(expected);
        let mut stat_bytes = [0u8; 512];

        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(pid_str) = fname.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };

            self.path_buf.clear();
            let _ = write!(&mut self.path_buf, "/proc/{pid}/stat");

            let Ok(mut stat_file) = File::open(&self.path_buf) else {
                continue;
            };
            let Ok(n) = stat_file.read(&mut stat_bytes) else {
                continue;
            };
            let Ok(stat_str) = std::str::from_utf8(&stat_bytes[..n]) else {
                continue;
            };
            let Some(parsed) = parse_proc_pid_stat(stat_str) else {
                continue;
            };

            // Only scan DRM fds for userspace processes when GPU is active or on fallback interval.
            let gpu_ns = if scan_gpu_fds && parsed.rss_pages > 0 {
                read_proc_gpu_ns(pid, &mut self.fd_path_buf)
            } else {
                None
            };

            // Find the oldest sample in our sliding window that contains this PID
            // (up to CPU_WINDOW_TICKS ticks ago) for smooth, `top`-like CPU% precision.
            let mut cpu_percent = 0.0f32;
            let mut gpu_percent = gpu_ns.map(|_| 0.0f32);

            for (prev_time, prev_map) in &self.history {
                if let Some(prev) = prev_map.get(&pid) {
                    let dt = now.duration_since(*prev_time);
                    let dt_secs = dt.as_secs_f64();
                    if dt_secs > 0.0 {
                        let tick_delta = parsed.cpu_ticks.saturating_sub(prev.cpu_ticks);
                        cpu_percent =
                            ((tick_delta as f64 / self.clk_tck) / dt_secs * 100.0).max(0.0) as f32;

                        if let (Some(prev_gpu), Some(curr_gpu)) = (prev.gpu_ns, gpu_ns) {
                            let dt_ns = dt.as_nanos() as u64;
                            if dt_ns > 0 {
                                let delta_ns = curr_gpu.saturating_sub(prev_gpu);
                                gpu_percent = Some(
                                    ((delta_ns as f64 / dt_ns as f64) * 100.0).clamp(0.0, 100.0)
                                        as f32,
                                );
                            }
                        }
                    }
                    break;
                }
            }

            next_samples.insert(
                pid,
                PrevProcSample {
                    cpu_ticks: parsed.cpu_ticks,
                    gpu_ns,
                },
            );

            let mut name_buf = [0u8; 32];
            let name_bytes = parsed.comm.as_bytes();
            let name_len = name_bytes.len().min(name_buf.len());
            name_buf[..name_len].copy_from_slice(&name_bytes[..name_len]);

            candidates.push(Candidate {
                pid,
                name_buf,
                name_len: name_len as u8,
                state: parsed.state.as_bytes().first().copied().unwrap_or(b'?'),
                cpu_percent,
                gpu_percent,
                memory_rss_bytes: parsed.rss_pages.saturating_mul(self.page_size),
                threads: parsed.threads,
            });
        }

        if self.history.len() >= CPU_WINDOW_TICKS {
            self.history.pop_front();
        }
        self.history.push_back((now, next_samples));

        candidates.sort_by(|a, b| {
            let a_score = a.cpu_percent + a.gpu_percent.unwrap_or(0.0);
            let b_score = b.cpu_percent + b.gpu_percent.unwrap_or(0.0);
            b_score
                .total_cmp(&a_score)
                .then_with(|| b.memory_rss_bytes.cmp(&a.memory_rss_bytes))
                .then_with(|| a.pid.cmp(&b.pid))
        });
        candidates.truncate(self.top_n);
        candidates
            .into_iter()
            .map(Candidate::into_process_info)
            .collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedProcStat<'a> {
    pub comm: &'a str,
    pub state: &'a str,
    pub cpu_ticks: u64,
    pub threads: u32,
    pub rss_pages: u64,
}

/// Zero-allocation parser for `/proc/[pid]/stat`, handling spaces and parentheses in `comm`.
pub fn parse_proc_pid_stat(content: &str) -> Option<ParsedProcStat<'_>> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }

    let comm = &content[open + 1..close];
    let rest = content[close + 1..].trim_start();
    let mut fields = rest.split_whitespace();

    // Fields after `(comm)`:
    // 0: state, 11: utime, 12: stime, 17: num_threads, 21: rss
    let state = fields.next()?;
    let utime = fields.nth(10)?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    let threads = fields.nth(4)?.parse::<u32>().unwrap_or(1);
    let rss_pages = fields.nth(3)?.parse::<i64>().ok().map(|v| v.max(0) as u64)?;

    Some(ParsedProcStat {
        comm,
        state,
        cpu_ticks: utime.saturating_add(stime),
        threads,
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

    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if !target.starts_with("/dev/dri") {
            continue;
        }
        let Some(fd_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        fd_path_buf.clear();
        let _ = write!(fd_path_buf, "/proc/{pid}/fdinfo/{fd_name}");
        let Ok(content) = fs::read_to_string(&*fd_path_buf) else {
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
        let fixture = "1234 (my (weird) proc) S 1 1234 1234 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 4 0 1000 50000000 1024 18446744073709551615\n";
        let parsed = parse_proc_pid_stat(fixture).expect("should parse stat");
        assert_eq!(parsed.comm, "my (weird) proc");
        assert_eq!(parsed.state, "S");
        assert_eq!(parsed.cpu_ticks, 300);
        assert_eq!(parsed.threads, 4);
        assert_eq!(parsed.rss_pages, 1024);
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
}
