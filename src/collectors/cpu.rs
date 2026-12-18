use crate::collectors::read_bounded_string;
use crate::model::{CpuBreakdown, CpuMetrics};

const CPU_FREQ_PATHS: &[&str] = &[
    "/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq",
    "/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

impl CpuTimes {
    pub fn total(self) -> u64 {
        self.user
            .saturating_add(self.nice)
            .saturating_add(self.system)
            .saturating_add(self.idle)
            .saturating_add(self.iowait)
            .saturating_add(self.irq)
            .saturating_add(self.softirq)
            .saturating_add(self.steal)
    }

    pub fn idle_all(self) -> u64 {
        self.idle.saturating_add(self.iowait)
    }

    pub fn usage_percent(prev: Self, curr: Self) -> f32 {
        let total_delta = curr.total().saturating_sub(prev.total());
        if total_delta == 0 {
            return 0.0;
        }
        let idle_delta = curr.idle_all().saturating_sub(prev.idle_all());
        let active = total_delta.saturating_sub(idle_delta);
        ((active as f64 / total_delta as f64) * 100.0).clamp(0.0, 100.0) as f32
    }

    pub fn breakdown(prev: Self, curr: Self) -> CpuBreakdown {
        let total_delta = curr.total().saturating_sub(prev.total());
        if total_delta == 0 {
            return CpuBreakdown {
                idle_percent: 100.0,
                ..CpuBreakdown::default()
            };
        }
        let pct = |a: u64, b: u64| -> f32 {
            ((b.saturating_sub(a) as f64 / total_delta as f64) * 100.0).clamp(0.0, 100.0) as f32
        };
        CpuBreakdown {
            user_percent: pct(prev.user, curr.user),
            nice_percent: pct(prev.nice, curr.nice),
            system_percent: pct(prev.system, curr.system),
            idle_percent: pct(prev.idle, curr.idle),
            iowait_percent: pct(prev.iowait, curr.iowait),
            irq_percent: pct(prev.irq, curr.irq),
            softirq_percent: pct(prev.softirq, curr.softirq),
            steal_percent: pct(prev.steal, curr.steal),
        }
    }
}

#[derive(Debug, Default)]
pub struct CpuCollector {
    prev_total: Option<CpuTimes>,
    prev_cores: Vec<CpuTimes>,
    freq_path: Option<Option<&'static str>>,
}

impl CpuCollector {
    pub fn collect(&mut self) -> CpuMetrics {
        let (total_times, core_times) = read_bounded_string("/proc/stat", 256 * 1024)
            .map(|s| parse_proc_stat(&s))
            .unwrap_or_default();

        let (total_usage_percent, breakdown) = match (self.prev_total, total_times) {
            (Some(prev), Some(curr)) => (
                CpuTimes::usage_percent(prev, curr),
                CpuTimes::breakdown(prev, curr),
            ),
            _ => (
                0.0,
                CpuBreakdown {
                    idle_percent: 100.0,
                    ..CpuBreakdown::default()
                },
            ),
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

        let (load_avg_1m, load_avg_5m, load_avg_15m) = read_bounded_string("/proc/loadavg", 256)
            .and_then(|s| parse_loadavg(&s))
            .unwrap_or((0.0, 0.0, 0.0));

        let frequency_mhz = self.read_cpu_freq_mhz();

        CpuMetrics {
            total_usage_percent,
            per_core_usage_percent,
            breakdown,
            load_avg_1m,
            load_avg_5m,
            load_avg_15m,
            frequency_mhz,
            throttled_flags: None,
        }
    }

    fn read_cpu_freq_mhz(&mut self) -> Option<f64> {
        let raw = match self.freq_path {
            Some(Some(path)) => read_bounded_string(path, 64)?,
            Some(None) => return None,
            None => {
                let mut found = None;
                for &path in CPU_FREQ_PATHS {
                    if let Some(content) = read_bounded_string(path, 64) {
                        found = Some((path, content));
                        break;
                    }
                }
                match found {
                    Some((path, content)) => {
                        self.freq_path = Some(Some(path));
                        content
                    }
                    None => {
                        self.freq_path = Some(None);
                        return None;
                    }
                }
            }
        };
        let khz: u64 = raw.trim().parse().ok()?;
        Some(khz as f64 / 1000.0)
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

fn parse_cpu_line<'a>(mut parts: impl Iterator<Item = &'a str>) -> Option<CpuTimes> {
    let user = parts.next()?.parse::<u64>().ok()?;
    let nice = parts.next()?.parse::<u64>().ok()?;
    let system = parts.next()?.parse::<u64>().ok()?;
    let idle = parts.next()?.parse::<u64>().ok()?;
    let iowait = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    let irq = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    let softirq = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    let steal = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    Some(CpuTimes {
        user,
        nice,
        system,
        idle,
        iowait,
        irq,
        softirq,
        steal,
    })
}

pub fn parse_loadavg(content: &str) -> Option<(f64, f64, f64)> {
    let mut parts = content.split_whitespace();
    let one = parts
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let five = parts
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let fifteen = parts
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    Some((one, five, fifteen))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_computes_usage_and_breakdown() {
        let snap1 = "\
cpu  100 0 100 800 0 0 0 0 0 0
cpu0 50 0 50 400 0 0 0 0 0 0
cpu1 50 0 50 400 0 0 0 0 0 0
intr 12345
";
        let snap2 = "\
cpu  140 10 130 890 10 5 15 0 0 0
cpu0 100 0 50 450 0 0 0 0 0 0
cpu1 50 0 100 450 0 0 0 0 0 0
";
        let (t1, c1) = parse_proc_stat(snap1);
        let (t2, c2) = parse_proc_stat(snap2);

        let usage = CpuTimes::usage_percent(t1.unwrap(), t2.unwrap());
        assert!((usage - 50.0).abs() < 0.01);

        let bd = CpuTimes::breakdown(t1.unwrap(), t2.unwrap());
        assert!((bd.user_percent - 20.0).abs() < 0.01);
        assert!((bd.nice_percent - 5.0).abs() < 0.01);
        assert!((bd.system_percent - 15.0).abs() < 0.01);
        assert!((bd.idle_percent - 45.0).abs() < 0.01);
        assert!((bd.iowait_percent - 5.0).abs() < 0.01);
        assert!((bd.irq_percent - 2.5).abs() < 0.01);
        assert!((bd.softirq_percent - 7.5).abs() < 0.01);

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
        assert_eq!(parse_loadavg("NaN 0.35 0.28\n"), None);
        assert_eq!(parse_loadavg("0.42 inf 0.28\n"), None);
        assert_eq!(parse_loadavg("-0.1 0.35 0.28\n"), None);
    }
}
