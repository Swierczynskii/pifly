use std::fs;

use crate::collectors::memory::parse_meminfo;
use crate::model::SystemInfo;

pub fn collect_system_info() -> SystemInfo {
    let hostname = read_trimmed("/proc/sys/kernel/hostname")
        .or_else(|| read_trimmed("/etc/hostname"));

    let (os_name, os_version) = fs::read_to_string("/etc/os-release")
        .map(|s| parse_os_release(&s))
        .unwrap_or((None, None));

    let kernel_version = read_trimmed("/proc/sys/kernel/osrelease");

    let board_model = read_trimmed("/proc/device-tree/model")
        .or_else(|| read_trimmed("/sys/devices/virtual/dmi/id/product_name"));

    let (cpu_model, cpu_cores) = fs::read_to_string("/proc/cpuinfo")
        .map(|s| parse_cpuinfo(&s))
        .unwrap_or((None, 0));

    let mem = fs::read_to_string("/proc/meminfo")
        .map(|s| parse_meminfo(&s))
        .unwrap_or_default();

    let uptime_seconds = collect_uptime_seconds();

    SystemInfo {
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
        uptime_seconds,
    }
}

pub fn collect_uptime_seconds() -> f64 {
    fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| parse_uptime(&s))
        .unwrap_or(0.0)
}

pub fn parse_uptime(content: &str) -> Option<f64> {
    content.split_whitespace().next()?.parse::<f64>().ok()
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
        let val = raw_val.trim().trim_matches('"').trim_matches('\'').to_string();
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

fn read_trimmed(path: &str) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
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
    }
}
