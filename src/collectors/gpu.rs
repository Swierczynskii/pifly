use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::model::{GpuEngineUsage, GpuMetrics};

#[derive(Debug, Default)]
pub struct GpuCollector {
    prev_v3d_runtimes_ns: HashMap<String, u64>,
    prev_v3d_time: Option<Instant>,
    v3d_stats_path: Option<PathBuf>,
    probed_drm: bool,
    drm_model: Option<String>,
}

impl GpuCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Collect GPU metrics and optional Raspberry Pi `vcgencmd get_throttled` bitmask.
    pub fn collect(&mut self) -> (Option<GpuMetrics>, Option<u32>) {
        if !self.probed_drm {
            self.probed_drm = true;
            let (stats_path, model) = discover_v3d_drm(Path::new("/sys/class/drm"));
            self.v3d_stats_path = stats_path;
            self.drm_model = model;
        }

        let vcgencmd_temp = run_vcgencmd(&["measure_temp"]).and_then(|s| parse_vcgencmd_temp(&s));
        let vcgencmd_clock = run_vcgencmd(&["measure_clock", "v3d"])
            .or_else(|| run_vcgencmd(&["measure_clock", "core"]))
            .and_then(|s| parse_vcgencmd_clock_mhz(&s));
        let vcgencmd_mem =
            run_vcgencmd(&["get_mem", "gpu"]).and_then(|s| parse_vcgencmd_mem_bytes(&s));
        let throttled =
            run_vcgencmd(&["get_throttled"]).and_then(|s| parse_vcgencmd_throttled(&s));

        let engines = self.collect_v3d_engines();
        let utilization_percent = engines
            .iter()
            .map(|e| e.utilization_percent)
            .reduce(f32::max);

        let has_any = vcgencmd_temp.is_some()
            || vcgencmd_clock.is_some()
            || vcgencmd_mem.is_some()
            || !engines.is_empty()
            || self.drm_model.is_some();

        let gpu = if has_any {
            Some(GpuMetrics {
                model: self
                    .drm_model
                    .clone()
                    .or_else(|| vcgencmd_temp.map(|_| "Raspberry Pi VideoCore".to_string())),
                temperature_celsius: vcgencmd_temp,
                clock_mhz: vcgencmd_clock,
                memory_total_bytes: vcgencmd_mem,
                memory_used_bytes: None,
                utilization_percent,
                engines,
            })
        } else {
            None
        };

        (gpu, throttled)
    }

    fn collect_v3d_engines(&mut self) -> Vec<GpuEngineUsage> {
        let Some(path) = &self.v3d_stats_path else {
            return Vec::new();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return Vec::new();
        };
        let now = Instant::now();
        let current = parse_v3d_gpu_stats(&raw);
        let elapsed_ns = self
            .prev_v3d_time
            .map(|t| now.duration_since(t).as_nanos() as u64)
            .filter(|&ns| ns > 0);

        let mut names: Vec<&String> = current.keys().collect();
        names.sort();

        let mut engines = Vec::with_capacity(names.len());
        for name in names {
            let curr_ns = current[name];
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

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("card") || name_str.contains('-') {
            continue;
        }
        let card_path = entry.path();
        let uevent = fs::read_to_string(card_path.join("device/uevent")).unwrap_or_default();
        let driver = uevent
            .lines()
            .find_map(|l| l.strip_prefix("DRIVER="))
            .map(str::trim);

        let stats_path = card_path.join("gpu_stats");
        if stats_path.exists() {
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

fn run_vcgencmd(args: &[&str]) -> Option<String> {
    let output = Command::new("vcgencmd").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// Parses `temp=48.2'C` -> `48.2`.
pub fn parse_vcgencmd_temp(raw: &str) -> Option<f32> {
    let rest = raw.trim().strip_prefix("temp=")?;
    let num = rest.trim_end_matches("'C").trim_end_matches('C');
    num.parse::<f32>().ok()
}

/// Parses `frequency(46)=500000000` -> `500.0` (MHz).
pub fn parse_vcgencmd_clock_mhz(raw: &str) -> Option<f64> {
    let (_, hz_str) = raw.trim().split_once('=')?;
    let hz: f64 = hz_str.trim().parse().ok()?;
    Some(hz / 1_000_000.0)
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
    let hex = val.trim().strip_prefix("0x").unwrap_or(val.trim());
    u32::from_str_radix(hex, 16).ok()
}

/// Parses Raspberry Pi Linux `v3d` `/sys/class/drm/card*/gpu_stats`:
/// ```text
/// queue           timestamp       jobs            runtime
/// bin             1234567890      100             45000000
/// render          1234567890      100             90000000
/// ```
/// Returns a map of queue/engine name -> cumulative runtime in nanoseconds.
pub fn parse_v3d_gpu_stats(content: &str) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 || parts[0].eq_ignore_ascii_case("queue") {
            continue;
        }
        if let Ok(runtime_ns) = parts[3].parse::<u64>() {
            out.insert(parts[0].to_string(), runtime_ns);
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
        assert_eq!(parse_vcgencmd_clock_mhz("frequency(46)=500000000"), Some(500.0));
        assert_eq!(parse_vcgencmd_mem_bytes("gpu=76M"), Some(76 * 1024 * 1024));
        assert_eq!(parse_vcgencmd_mem_bytes("gpu=0M"), None);
        assert_eq!(parse_vcgencmd_throttled("throttled=0x50005"), Some(0x50005));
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
