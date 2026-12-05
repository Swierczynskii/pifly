use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use crate::model::ProcessInfo;

#[derive(Debug, Clone, Copy)]
struct PrevProcSample {
    cpu_ticks: u64,
    gpu_ns: Option<u64>,
}

#[derive(Debug)]
pub struct ProcessCollector {
    top_n: usize,
    page_size: u64,
    clk_tck: f64,
    has_dri: bool,
    prev_samples: HashMap<u32, PrevProcSample>,
    prev_time: Option<Instant>,
}

impl ProcessCollector {
    pub fn new(top_n: usize) -> Self {
        Self {
            top_n,
            page_size: system_page_size(),
            clk_tck: system_clk_tck(),
            has_dri: Path::new("/dev/dri").exists(),
            prev_samples: HashMap::new(),
            prev_time: None,
        }
    }

    pub fn collect(&mut self) -> Vec<ProcessInfo> {
        if self.top_n == 0 {
            return Vec::new();
        }

        let now = Instant::now();
        let elapsed_secs = self
            .prev_time
            .map(|t| now.duration_since(t).as_secs_f64())
            .filter(|&s| s > 0.0);
        let elapsed_ns = self
            .prev_time
            .map(|t| now.duration_since(t).as_nanos() as u64)
            .filter(|&ns| ns > 0);

        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };

        let mut next_samples = HashMap::with_capacity(self.prev_samples.len());
        let mut procs = Vec::with_capacity(self.prev_samples.len().max(64));
        let mut stat_buf = String::with_capacity(512);

        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(pid_str) = fname.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };

            let proc_dir = entry.path();
            stat_buf.clear();
            let Ok(mut stat_file) = File::open(proc_dir.join("stat")) else {
                continue;
            };
            if stat_file.read_to_string(&mut stat_buf).is_err() {
                continue;
            }
            let Some(parsed) = parse_proc_pid_stat(&stat_buf) else {
                continue;
            };

            // Skip DRM fd scan for kernel threads (`rss_pages == 0`) — they never hold GPU fds.
            let gpu_ns = if self.has_dri && parsed.rss_pages > 0 {
                read_proc_gpu_ns(&proc_dir)
            } else {
                None
            };

            let (cpu_percent, gpu_percent) = match (elapsed_secs, self.prev_samples.get(&pid)) {
                (Some(dt_secs), Some(prev)) => {
                    let tick_delta = parsed.cpu_ticks.saturating_sub(prev.cpu_ticks);
                    let cpu_pct =
                        ((tick_delta as f64 / self.clk_tck) / dt_secs * 100.0).max(0.0) as f32;

                    let gpu_pct = match (elapsed_ns, prev.gpu_ns, gpu_ns) {
                        (Some(dt_ns), Some(prev_gpu), Some(curr_gpu)) => {
                            let delta_ns = curr_gpu.saturating_sub(prev_gpu);
                            Some(((delta_ns as f64 / dt_ns as f64) * 100.0).clamp(0.0, 100.0) as f32)
                        }
                        (_, _, Some(_)) => Some(0.0),
                        _ => None,
                    };

                    (cpu_pct, gpu_pct)
                }
                _ => (0.0, gpu_ns.map(|_| 0.0)),
            };

            next_samples.insert(
                pid,
                PrevProcSample {
                    cpu_ticks: parsed.cpu_ticks,
                    gpu_ns,
                },
            );

            procs.push(ProcessInfo {
                pid,
                name: parsed.comm,
                state: parsed.state,
                cpu_percent,
                gpu_percent,
                memory_rss_bytes: parsed.rss_pages.saturating_mul(self.page_size),
                threads: parsed.threads,
            });
        }

        self.prev_samples = next_samples;
        self.prev_time = Some(now);

        procs.sort_by(|a, b| {
            let a_score = a.cpu_percent + a.gpu_percent.unwrap_or(0.0);
            let b_score = b.cpu_percent + b.gpu_percent.unwrap_or(0.0);
            b_score
                .total_cmp(&a_score)
                .then_with(|| b.memory_rss_bytes.cmp(&a.memory_rss_bytes))
                .then_with(|| a.pid.cmp(&b.pid))
        });
        procs.truncate(self.top_n);
        procs
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedProcStat {
    pub comm: String,
    pub state: String,
    pub cpu_ticks: u64,
    pub threads: u32,
    pub rss_pages: u64,
}

/// Parse `/proc/[pid]/stat` handling process names with spaces or parentheses.
pub fn parse_proc_pid_stat(content: &str) -> Option<ParsedProcStat> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }

    let comm = content[open + 1..close].to_string();
    let rest = content[close + 1..].trim_start();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Fields after `(comm)`:
    // 0: state, 11: utime, 12: stime, 17: num_threads, 21: rss
    if fields.len() < 22 {
        return None;
    }

    let state = fields[0].to_string();
    let utime = fields[11].parse::<u64>().ok()?;
    let stime = fields[12].parse::<u64>().ok()?;
    let threads = fields[17].parse::<u32>().unwrap_or(1);
    let rss_pages = fields[21].parse::<i64>().ok().map(|v| v.max(0) as u64)?;

    Some(ParsedProcStat {
        comm,
        state,
        cpu_ticks: utime.saturating_add(stime),
        threads,
        rss_pages,
    })
}

/// Inspect `/proc/[pid]/fd/*` symlinks and only read `/proc/[pid]/fdinfo/<fd>`
/// for descriptors pointing to `/dev/dri/*` (avoids opening hundreds of unrelated
/// procfs files on every tick).
fn read_proc_gpu_ns(proc_dir: &Path) -> Option<u64> {
    let entries = fs::read_dir(proc_dir.join("fd")).ok()?;
    let fdinfo_dir = proc_dir.join("fdinfo");
    let mut seen_clients = HashSet::new();
    let mut total_gpu_ns: Option<u64> = None;

    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if !target.starts_with("/dev/dri") {
            continue;
        }
        let Ok(content) = fs::read_to_string(fdinfo_dir.join(entry.file_name())) else {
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
///
/// Matches Linux DRM fdinfo format used by Raspberry Pi `v3d` and other DRM drivers:
/// ```text
/// drm-driver:     v3d
/// drm-client-id:  12
/// drm-engine-bin: 450000 ns
/// drm-engine-render: 900000 ns
/// ```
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
