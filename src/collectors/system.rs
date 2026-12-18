use crate::collectors::memory::collect_memory;
use crate::collectors::{read_bounded_string, read_trimmed_bounded};
use crate::model::SystemInfo;

#[derive(Debug, Clone)]
pub struct StaticSystemInfo {
    hostname: Option<String>,
    os_name: Option<String>,
    os_version: Option<String>,
    kernel_version: Option<String>,
    arch: String,
    board_model: Option<String>,
    cpu_model: Option<String>,
    cpu_cores: usize,
    total_memory_bytes: u64,
    total_swap_bytes: u64,
}

impl StaticSystemInfo {
    pub fn collect() -> Self {
        let hostname = read_trimmed_bounded("/proc/sys/kernel/hostname", 256)
            .or_else(|| read_trimmed_bounded("/etc/hostname", 256));

        let (os_name, os_version) = read_bounded_string("/etc/os-release", 16 * 1024)
            .map(|s| parse_os_release(&s))
            .unwrap_or((None, None));

        let kernel_version = read_trimmed_bounded("/proc/sys/kernel/osrelease", 256);

        let board_model = read_trimmed_bounded("/proc/device-tree/model", 256)
            .or_else(|| read_trimmed_bounded("/sys/devices/virtual/dmi/id/product_name", 256));

        let (cpu_model, cpu_cores) = read_bounded_string("/proc/cpuinfo", 512 * 1024)
            .map(|s| parse_cpuinfo(&s))
            .unwrap_or((None, 0));

        let mem = collect_memory();

        Self {
            hostname,
            os_name,
            os_version,
            kernel_version,
            arch: std::env::consts::ARCH.to_string(),
            board_model,
            cpu_model,
            cpu_cores,
            total_memory_bytes: mem.total_bytes,
            total_swap_bytes: mem.swap_total_bytes,
        }
    }

    pub fn to_system_info(&self, uptime_seconds: f64) -> SystemInfo {
        SystemInfo {
            hostname: self.hostname.clone(),
            os_name: self.os_name.clone(),
            os_version: self.os_version.clone(),
            kernel_version: self.kernel_version.clone(),
            arch: self.arch.clone(),
            board_model: self.board_model.clone(),
            cpu_model: self.cpu_model.clone(),
            cpu_cores: self.cpu_cores,
            total_memory_bytes: self.total_memory_bytes,
            total_swap_bytes: self.total_swap_bytes,
            uptime_seconds,
        }
    }
}

pub fn collect_system_info() -> SystemInfo {
    StaticSystemInfo::collect().to_system_info(collect_uptime_seconds())
}

pub fn collect_uptime_seconds() -> f64 {
    read_bounded_string("/proc/uptime", 128)
        .and_then(|s| parse_uptime(&s))
        .unwrap_or(0.0)
}

pub fn parse_uptime(content: &str) -> Option<f64> {
    content
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

pub fn parse_os_release(content: &str) -> (Option<String>, Option<String>) {
    let mut pretty_name = None;
    let mut name = None;
    let mut version_id = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let val = raw_val
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if val.is_empty() {
            continue;
        }
        match key {
            "PRETTY_NAME" => pretty_name = Some(val),
            "NAME" => name = Some(val),
            "VERSION_ID" => version_id = Some(val),
            _ => {}
        }
    }

    (pretty_name.or(name), version_id)
}

pub fn parse_cpuinfo(content: &str) -> (Option<String>, usize) {
    let mut cores = 0usize;
    let mut model_name = None;
    let mut hardware = None;
    let mut model = None;

    for line in content.lines() {
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        match key {
            "processor" => cores += 1,
            "model name" if model_name.is_none() && !val.is_empty() => {
                model_name = Some(val.to_string());
            }
            "Hardware" if hardware.is_none() && !val.is_empty() => {
                hardware = Some(val.to_string());
            }
            "Model" if model.is_none() && !val.is_empty() => {
                model = Some(val.to_string());
            }
            _ => {}
        }
    }

    (model_name.or(hardware).or(model), cores)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_raspberry_pi_os_release() {
        let fixture = r#"
PRETTY_NAME="Debian GNU/Linux 12 (bookworm)"
NAME="Debian GNU/Linux"
VERSION_ID="12"
VERSION="12 (bookworm)"
"#;
        let (name, ver) = parse_os_release(fixture);
        assert_eq!(name.as_deref(), Some("Debian GNU/Linux 12 (bookworm)"));
        assert_eq!(ver.as_deref(), Some("12"));
    }

    #[test]
    fn parses_arm_cpuinfo() {
        let fixture = r#"
processor       : 0
BogoMIPS        : 108.00
processor       : 1
BogoMIPS        : 108.00
processor       : 2
BogoMIPS        : 108.00
processor       : 3
BogoMIPS        : 108.00
Hardware        : BCM2835
Model           : Raspberry Pi 5 Model B Rev 1.0
"#;
        let (model, cores) = parse_cpuinfo(fixture);
        assert_eq!(model.as_deref(), Some("BCM2835"));
        assert_eq!(cores, 4);
    }

    #[test]
    fn parses_uptime() {
        assert_eq!(parse_uptime("12345.67 45678.90\n"), Some(12345.67));
        assert_eq!(parse_uptime("NaN 1.0\n"), None);
        assert_eq!(parse_uptime("inf 1.0\n"), None);
        assert_eq!(parse_uptime("-5.0 1.0\n"), None);
    }
}
