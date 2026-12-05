use std::fs;

use crate::model::CpuMetrics;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub total: u64,
    pub idle: u64,
}

impl CpuTimes {
    pub fn usage_percent(prev: Self, curr: Self) -> f32 {
        let total_delta = curr.total.saturating_sub(prev.total);
        if total_delta == 0 {
            return 0.0;
        }
        let idle_delta = curr.idle.saturating_sub(prev.idle);
        let active = total_delta.saturating_sub(idle_delta);
        ((active as f64 / total_delta as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

#[derive(Debug, Default)]
pub struct CpuCollector {
    prev_total: Option<CpuTimes>,
    prev_cores: Vec<CpuTimes>,
}

impl CpuCollector {
    pub fn collect(&mut self) -> CpuMetrics {
        let (total_times, core_times) = fs::read_to_string("/proc/stat")
            .map(|s| parse_proc_stat(&s))
            .unwrap_or_default();

        let total_usage_percent = match (self.prev_total, total_times) {
            (Some(prev), Some(curr)) => CpuTimes::usage_percent(prev, curr),
            _ => 0.0,
        };
        self.prev_total = total_times;

        let per_core_usage_percent = if self.prev_cores.len() == core_times.len() {
            self.prev_cores
                .iter()
                .zip(core_times.iter())
                .map(|(&prev, &curr)| CpuTimes::usage_percent(prev, curr))
                .collect()
        } else {
            vec![0.0; core_times.len()]
        };
        self.prev_cores = core_times;

        let (load_avg_1m, load_avg_5m, load_avg_15m) = fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| parse_loadavg(&s))
            .unwrap_or((0.0, 0.0, 0.0));

        let frequency_mhz = read_cpu_freq_mhz();

        CpuMetrics {
            total_usage_percent,
            per_core_usage_percent,
            load_avg_1m,
            load_avg_5m,
            load_avg_15m,
            frequency_mhz,
            throttled_flags: None,
        }
    }
}

pub fn parse_proc_stat(content: &str) -> (Option<CpuTimes>, Vec<CpuTimes>) {
    let mut total = None;
    let mut cores = Vec::new();

    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        if label == "cpu" {
            total = parse_cpu_line(parts);
        } else if let Some(rest) = label.strip_prefix("cpu")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Some(times) = parse_cpu_line(parts)
        {
            cores.push(times);
        }
    }

    (total, cores)
}

fn parse_cpu_line<'a>(parts: impl Iterator<Item = &'a str>) -> Option<CpuTimes> {
    let vals: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
    let total = vals.iter().copied().fold(0u64, u64::saturating_add);
    Some(CpuTimes { total, idle })
}

pub fn parse_loadavg(content: &str) -> Option<(f64, f64, f64)> {
    let mut parts = content.split_whitespace();
    let one = parts.next()?.parse::<f64>().ok()?;
    let five = parts.next()?.parse::<f64>().ok()?;
    let fifteen = parts.next()?.parse::<f64>().ok()?;
    Some((one, five, fifteen))
}

fn read_cpu_freq_mhz() -> Option<f64> {
    let raw = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
        .or_else(|_| fs::read_to_string("/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq"))
        .ok()?;
    let khz: f64 = raw.trim().parse().ok()?;
    Some(khz / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_computes_usage() {
        let snap1 = "\
cpu  100 0 100 800 0 0 0 0 0 0
cpu0 50 0 50 400 0 0 0 0 0 0
cpu1 50 0 50 400 0 0 0 0 0 0
intr 12345
";
        let snap2 = "\
cpu  150 0 150 900 0 0 0 0 0 0
cpu0 100 0 50 450 0 0 0 0 0 0
cpu1 50 0 100 450 0 0 0 0 0 0
";
        let (t1, c1) = parse_proc_stat(snap1);
        let (t2, c2) = parse_proc_stat(snap2);

        let usage = CpuTimes::usage_percent(t1.unwrap(), t2.unwrap());
        assert!((usage - 50.0).abs() < 0.01);
        assert_eq!(c1.len(), 2);
        assert_eq!(c2.len(), 2);
        assert!((CpuTimes::usage_percent(c1[0], c2[0]) - 50.0).abs() < 0.01);
        assert!((CpuTimes::usage_percent(c1[1], c2[1]) - 50.0).abs() < 0.01);
    }

    #[test]
    fn parses_loadavg_line() {
        assert_eq!(
            parse_loadavg("0.42 0.35 0.28 1/234 5678\n"),
            Some((0.42, 0.35, 0.28))
        );
    }
}
