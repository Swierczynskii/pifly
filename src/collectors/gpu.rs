use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::collectors::{
    CmdError, read_bounded_string, resolve_system_binary, run_command_bounded,
};
use crate::model::{GpuEngineUsage, GpuMetrics};

/// Minimum interval between `vcgencmd` subprocess invocations (`fork+exec` is
/// the single most expensive part of 1-second polling on Raspberry Pi).
const VCGENCMD_POLL_INTERVAL: Duration = Duration::from_secs(10);
const VCGENCMD_CANDIDATES: &[&str] = &["/usr/bin/vcgencmd", "/opt/vc/bin/vcgencmd"];
const VCGENCMD_TIMEOUT: Duration = Duration::from_secs(1);
const VCGENCMD_MAX_BYTES: usize = 4 * 1024;

#[derive(Debug, Default)]
pub struct GpuCollector {
    prev_v3d_runtimes_ns: BTreeMap<String, u64>,
    prev_v3d_time: Option<Instant>,
    v3d_stats_path: Option<PathBuf>,
    probed_drm: bool,
    drm_model: Option<String>,
    /// Static GPU memory split (`vcgencmd get_mem gpu`), probed once.
    probed_gpu_mem: bool,
    cached_gpu_mem: Option<u64>,
    /// Cached `vcgencmd` clock, throttle & fallback temperature readings (refreshed every 10s).
    last_vcgencmd_poll: Option<Instant>,
    cached_clock_mhz: Option<f64>,
    cached_throttled: Option<u32>,
    cached_vcgencmd_temp: Option<f32>,
    vcgencmd_bin: Option<Option<&'static str>>,
}

impl GpuCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// True if kernel DRM `v3d` `gpu_stats` is exposed on this host.
    pub fn has_engine_stats(&self) -> bool {
        self.v3d_stats_path.is_some()
    }

    /// Collect GPU metrics and optional Raspberry Pi `vcgencmd get_throttled` bitmask.
    ///
    /// Accepts `sysfs_soc_temp` from `ThermalCollector` (`thermal_zone0`) to avoid
    /// reading `/sys/class/thermal/thermal_zone0/temp` twice per tick.
    pub fn collect(&mut self, sysfs_soc_temp: Option<f32>) -> (Option<GpuMetrics>, Option<u32>) {
        if !self.probed_drm {
            self.probed_drm = true;
            let (stats_path, model) = discover_v3d_drm(Path::new("/sys/class/drm"));
            self.v3d_stats_path = stats_path;
            self.drm_model = model;
        }

        // Probe static GPU memory split once at startup.
        if !self.probed_gpu_mem {
            self.probed_gpu_mem = true;
            if let Some(raw) = self.run_vcgencmd_checked(&["get_mem", "gpu"]) {
                self.cached_gpu_mem = parse_vcgencmd_mem_bytes(&raw);
            }
        }

        // Refresh slow `vcgencmd` subprocess calls at most every 10 seconds.
        let has_vcgencmd = self.resolve_vcgencmd().is_some();
        let should_poll_vcgencmd = has_vcgencmd
            && self
                .last_vcgencmd_poll
                .is_none_or(|t| t.elapsed() >= VCGENCMD_POLL_INTERVAL);

        if should_poll_vcgencmd {
            self.last_vcgencmd_poll = Some(Instant::now());
            self.cached_clock_mhz = self
                .run_vcgencmd_checked(&["measure_clock", "v3d"])
                .or_else(|| self.run_vcgencmd_checked(&["measure_clock", "core"]))
                .and_then(|s| parse_vcgencmd_clock_mhz(&s));
            self.cached_throttled = self
                .run_vcgencmd_checked(&["get_throttled"])
                .and_then(|s| parse_vcgencmd_throttled(&s));
            // Only fall back to `vcgencmd measure_temp` when `thermal_zone0` is absent.
            if sysfs_soc_temp.is_none() {
                self.cached_vcgencmd_temp = self
                    .run_vcgencmd_checked(&["measure_temp"])
                    .and_then(|s| parse_vcgencmd_temp(&s));
            }
        }

        let gpu_temp = sysfs_soc_temp.or(self.cached_vcgencmd_temp);

        let engines = self.collect_v3d_engines();
        let utilization_percent = engines
            .iter()
            .map(|e| e.utilization_percent)
            .reduce(f32::max);

        let is_pi_gpu = self.drm_model.is_some()
            || self.cached_clock_mhz.is_some()
            || self.cached_gpu_mem.is_some()
            || !engines.is_empty();

        let gpu = if is_pi_gpu {
            Some(GpuMetrics {
                model: self
                    .drm_model
                    .clone()
                    .or_else(|| Some("Raspberry Pi VideoCore".to_string())),
                temperature_celsius: gpu_temp,
                clock_mhz: self.cached_clock_mhz,
                memory_total_bytes: self.cached_gpu_mem,
                memory_used_bytes: None,
                utilization_percent,
                engines,
            })
        } else {
            None
        };

        (gpu, self.cached_throttled)
    }

    fn resolve_vcgencmd(&mut self) -> Option<&'static str> {
        *self
            .vcgencmd_bin
            .get_or_insert_with(|| resolve_system_binary(VCGENCMD_CANDIDATES))
    }

    fn run_vcgencmd_checked(&mut self, args: &[&str]) -> Option<String> {
        let bin = self.resolve_vcgencmd()?;
        match run_command_bounded(bin, args, VCGENCMD_TIMEOUT, VCGENCMD_MAX_BYTES) {
            Ok(stdout) => {
                let text = stdout.trim();
                if text.is_empty() {
                    None
                } else {
                    Some(text.to_string())
                }
            }
            Err(CmdError::NotFound) => {
                self.vcgencmd_bin = Some(None);
                None
            }
            Err(CmdError::Failed) => None,
        }
    }

    fn collect_v3d_engines(&mut self) -> Vec<GpuEngineUsage> {
        let Some(path) = &self.v3d_stats_path else {
            return Vec::new();
        };
        let Some(raw) = read_bounded_string(path, 64 * 1024) else {
            return Vec::new();
        };
        let now = Instant::now();
        let current = parse_v3d_gpu_stats(&raw);
        let elapsed_ns = self
            .prev_v3d_time
            .map(|t| now.duration_since(t).as_nanos() as u64)
            .filter(|&ns| ns > 0);

        let mut engines = Vec::with_capacity(current.len());
        for (name, &curr_ns) in &current {
            let pct = match (elapsed_ns, self.prev_v3d_runtimes_ns.get(name)) {
                (Some(dt_ns), Some(&prev_ns)) => {
                    let delta = curr_ns.saturating_sub(prev_ns);
                    ((delta as f64 / dt_ns as f64) * 100.0).clamp(0.0, 100.0) as f32
                }
                _ => 0.0,
            };
            engines.push(GpuEngineUsage {
                name: name.clone(),
                utilization_percent: pct,
            });
        }

        self.prev_v3d_runtimes_ns = current;
        self.prev_v3d_time = Some(now);
        engines
    }
}

fn discover_v3d_drm(drm_base: &Path) -> (Option<PathBuf>, Option<String>) {
    let Ok(entries) = fs::read_dir(drm_base) else {
        return (None, None);
    };

    let mut cards: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if !name_str.starts_with("card") || name_str.contains('-') {
                return None;
            }
            Some((name_str.to_string(), entry.path()))
        })
        .collect();
    cards.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, card_path) in cards {
        let uevent = read_bounded_string(card_path.join("device/uevent"), 4096).unwrap_or_default();
        let driver = uevent
            .lines()
            .find_map(|l| l.strip_prefix("DRIVER="))
            .map(str::trim);

        // On Raspberry Pi 4/5 kernels, v3d exposes `gpu_stats` under `card*/device/gpu_stats`.
        let device_stats = card_path.join("device/gpu_stats");
        let direct_stats = card_path.join("gpu_stats");
        let stats_path = if device_stats.exists() {
            Some(device_stats)
        } else if direct_stats.exists() {
            Some(direct_stats)
        } else {
            None
        };

        if let Some(stats_path) = stats_path {
            let model = match driver {
                Some("v3d") => Some("VideoCore (v3d)".to_string()),
                Some(d) => Some(d.to_string()),
                None => Some("DRM GPU".to_string()),
            };
            return (Some(stats_path), model);
        }

        if let Some("v3d") = driver {
            return (None, Some("VideoCore (v3d)".to_string()));
        }
    }

    (None, None)
}

/// Parses `temp=48.2'C` -> `48.2`.
pub fn parse_vcgencmd_temp(raw: &str) -> Option<f32> {
    let rest = raw.trim().strip_prefix("temp=")?;
    let num = rest
        .strip_suffix("'C")
        .or_else(|| rest.strip_suffix('C'))
        .unwrap_or(rest);
    let temp = num.parse::<f32>().ok()?;
    (temp.is_finite() && (-50.0..=200.0).contains(&temp)).then_some(temp)
}

/// Parses `frequency(46)=500000000` -> `500.0` (MHz).
pub fn parse_vcgencmd_clock_mhz(raw: &str) -> Option<f64> {
    let (_, hz_str) = raw.trim().split_once('=')?;
    let hz: u64 = hz_str.trim().parse().ok()?;
    Some(hz as f64 / 1_000_000.0)
}

/// Parses `gpu=76M` -> `79_691_776` bytes.
pub fn parse_vcgencmd_mem_bytes(raw: &str) -> Option<u64> {
    let (_, val) = raw.trim().split_once('=')?;
    let val = val.trim();
    if let Some(mb) = val.strip_suffix('M') {
        let m: u64 = mb.parse().ok()?;
        return (m > 0).then_some(m.saturating_mul(1024 * 1024));
    }
    if let Some(kb) = val.strip_suffix('K') {
        let k: u64 = kb.parse().ok()?;
        return (k > 0).then_some(k.saturating_mul(1024));
    }
    val.parse::<u64>().ok().filter(|&b| b > 0)
}

/// Parses `throttled=0x50000` -> `0x50000`.
pub fn parse_vcgencmd_throttled(raw: &str) -> Option<u32> {
    let (_, val) = raw.trim().split_once('=')?;
    let val = val.trim();
    let hex = val
        .strip_prefix("0x")
        .or_else(|| val.strip_prefix("0X"))
        .unwrap_or(val);
    u32::from_str_radix(hex, 16).ok()
}

/// Parses Raspberry Pi Linux `v3d` `/sys/class/drm/card*/gpu_stats`:
/// ```text
/// queue           timestamp       jobs            runtime
/// bin             1234567890      100             45000000
/// render          1234567890      100             90000000
/// ```
/// Returns a map of queue/engine name -> cumulative runtime in nanoseconds.
pub fn parse_v3d_gpu_stats(content: &str) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(queue) = parts.next() else {
            continue;
        };
        if queue.eq_ignore_ascii_case("queue") {
            continue;
        }
        if let Some(runtime_str) = parts.nth(2)
            && let Ok(runtime_ns) = runtime_str.parse::<u64>()
        {
            out.insert(queue.to_string(), runtime_ns);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vcgencmd_outputs() {
        assert_eq!(parse_vcgencmd_temp("temp=48.2'C"), Some(48.2));
        assert_eq!(parse_vcgencmd_temp("temp=48.2C"), Some(48.2));
        assert_eq!(parse_vcgencmd_temp("temp=NaN'C"), None);
        assert_eq!(parse_vcgencmd_temp("temp=inf'C"), None);
        assert_eq!(parse_vcgencmd_temp("temp=250.0'C"), None);
        assert_eq!(parse_vcgencmd_temp("temp=48.2'CC"), None);
        assert_eq!(
            parse_vcgencmd_clock_mhz("frequency(46)=500000000"),
            Some(500.0)
        );
        assert_eq!(parse_vcgencmd_clock_mhz("frequency(46)=-100"), None);
        assert_eq!(parse_vcgencmd_clock_mhz("frequency(46)=NaN"), None);
        assert_eq!(parse_vcgencmd_mem_bytes("gpu=76M"), Some(76 * 1024 * 1024));
        assert_eq!(parse_vcgencmd_mem_bytes("gpu=0M"), None);
        assert_eq!(parse_vcgencmd_throttled("throttled=0x50005"), Some(0x50005));
        assert_eq!(parse_vcgencmd_throttled("throttled=0X50005"), Some(0x50005));
    }

    #[test]
    fn parses_v3d_gpu_stats_fixture() {
        let fixture = "\
queue           timestamp       jobs            runtime
bin             9876543210      42              120000000
render          9876543210      42              340000000
tfu             9876543210      10              5000000
csd             9876543210      0               0
";
        let stats = parse_v3d_gpu_stats(fixture);
        assert_eq!(stats.len(), 4);
        assert_eq!(stats["bin"], 120_000_000);
        assert_eq!(stats["render"], 340_000_000);
        assert_eq!(stats["tfu"], 5_000_000);
        assert_eq!(stats["csd"], 0);
    }
}
