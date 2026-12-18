use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::collectors::{
    CmdError, is_safe_device_name, read_bounded_string, read_trimmed_bounded,
    resolve_system_binary, run_command_bounded,
};
use crate::model::{StorageDevice, TemperatureReading};

const SMARTCTL_CACHE_TTL: Duration = Duration::from_secs(30);
const SMARTCTL_CANDIDATES: &[&str] = &["/usr/sbin/smartctl", "/sbin/smartctl", "/usr/bin/smartctl"];
const SMARTCTL_TIMEOUT: Duration = Duration::from_secs(2);
const SMARTCTL_MAX_BYTES: usize = 128 * 1024;

#[derive(Debug)]
struct DiscoveredSensor {
    label: String,
    source: String,
    path: PathBuf,
}

#[derive(Debug)]
pub struct ThermalCollector {
    enable_smartctl: bool,
    smartctl_bin: Option<Option<&'static str>>,
    sensors: Option<Vec<DiscoveredSensor>>,
    block_hwmon_cache: HashMap<String, Option<PathBuf>>,
    smartctl_cache: HashMap<String, (Instant, Option<f32>)>,
}

impl ThermalCollector {
    pub fn new(enable_smartctl: bool) -> Self {
        Self {
            enable_smartctl,
            smartctl_bin: None,
            sensors: None,
            block_hwmon_cache: HashMap::new(),
            smartctl_cache: HashMap::new(),
        }
    }

    pub fn collect_temperatures(&mut self) -> Vec<TemperatureReading> {
        self.collect_temperatures_with_soc().0
    }

    /// Collect all temperature sensors and also return `thermal_zone0` (SoC temp)
    /// when present so `GpuCollector` can reuse it without a duplicate sysfs read.
    pub fn collect_temperatures_with_soc(&mut self) -> (Vec<TemperatureReading>, Option<f32>) {
        let sensors = self.sensors.get_or_insert_with(|| {
            let mut list = discover_thermal_zones(Path::new("/sys/class/thermal"));
            list.extend(discover_hwmon(Path::new("/sys/class/hwmon")));
            list.sort_by(|a, b| a.source.cmp(&b.source).then(a.label.cmp(&b.label)));
            list
        });

        let mut readings = Vec::with_capacity(sensors.len());
        let mut thermal_zone0_temp = None;
        for s in sensors.iter() {
            if let Some(raw) = read_bounded_string(&s.path, 64)
                && let Some(celsius) = parse_millidegrees(&raw)
            {
                if s.source == "thermal/thermal_zone0" {
                    thermal_zone0_temp = Some(celsius);
                }
                readings.push(TemperatureReading {
                    label: s.label.clone(),
                    source: s.source.clone(),
                    celsius,
                });
            }
        }
        (readings, thermal_zone0_temp)
    }

    /// Populate `temperature_celsius` on discovered storage devices using sysfs/hwmon
    /// (NVMe / `drivetemp`, no root needed) with optional `smartctl` fallback.
    pub fn enrich_storage_temperatures(&mut self, devices: &mut [StorageDevice]) {
        for dev in devices.iter_mut() {
            let hwmon_path = self
                .block_hwmon_cache
                .entry(dev.name.clone())
                .or_insert_with(|| find_block_hwmon_temp_path(&dev.name))
                .clone();

            if let Some(path) = hwmon_path
                && let Some(raw) = read_bounded_string(path, 64)
                && let Some(temp) = parse_millidegrees(&raw)
            {
                dev.temperature_celsius = Some(temp);
                continue;
            }
            if self.enable_smartctl {
                dev.temperature_celsius = self.read_smartctl_temp_cached(&dev.name);
            }
        }
    }

    fn resolve_smartctl(&mut self) -> Option<&'static str> {
        *self
            .smartctl_bin
            .get_or_insert_with(|| resolve_system_binary(SMARTCTL_CANDIDATES))
    }

    fn read_smartctl_temp_cached(&mut self, device_name: &str) -> Option<f32> {
        let now = Instant::now();
        if let Some(&(checked_at, cached)) = self.smartctl_cache.get(device_name)
            && now.duration_since(checked_at) < SMARTCTL_CACHE_TTL
        {
            return cached;
        }

        let bin = self.resolve_smartctl()?;

        let temp = match query_smartctl_temp(bin, device_name) {
            Ok(temp) => temp,
            Err(CmdError::NotFound) => {
                self.smartctl_bin = Some(None);
                None
            }
            Err(CmdError::Failed) => None,
        };
        self.smartctl_cache
            .insert(device_name.to_string(), (now, temp));
        temp
    }
}

fn discover_thermal_zones(base: &Path) -> Vec<DiscoveredSensor> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(base) else {
        return out;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("thermal_zone") {
            continue;
        }
        let path = entry.path();
        let temp_path = path.join("temp");
        if !temp_path.exists() {
            continue;
        }
        let label =
            read_trimmed_bounded(path.join("type"), 128).unwrap_or_else(|| name_str.to_string());

        out.push(DiscoveredSensor {
            label,
            source: format!("thermal/{name_str}"),
            path: temp_path,
        });
    }

    out
}

fn discover_hwmon(base: &Path) -> Vec<DiscoveredSensor> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(base) else {
        return out;
    };

    for entry in entries.flatten() {
        let hwmon_dir = entry.path();
        let chip_name = read_trimmed_bounded(hwmon_dir.join("name"), 128)
            .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());

        let Ok(files) = fs::read_dir(&hwmon_dir) else {
            continue;
        };
        for file in files.flatten() {
            let fname = file.file_name();
            let Some(fname_str) = fname.to_str() else {
                continue;
            };
            let Some(prefix) = fname_str.strip_suffix("_input") else {
                continue;
            };
            if !prefix.starts_with("temp") {
                continue;
            }

            let sensor_label =
                read_trimmed_bounded(hwmon_dir.join(format!("{prefix}_label")), 128);

            let label = match sensor_label {
                Some(l) => format!("{chip_name}: {l}"),
                None => format!("{chip_name}: {prefix}"),
            };

            out.push(DiscoveredSensor {
                label,
                source: format!("hwmon/{chip_name}/{prefix}"),
                path: file.path(),
            });
        }
    }

    out
}

fn find_block_hwmon_temp_path(device_name: &str) -> Option<PathBuf> {
    if !is_safe_device_name(device_name) {
        return None;
    }
    let candidates = [
        PathBuf::from(format!("/sys/block/{device_name}/device/hwmon")),
        PathBuf::from(format!("/sys/block/{device_name}/device/device/hwmon")),
    ];

    for hwmon_root in candidates {
        let Ok(entries) = fs::read_dir(&hwmon_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let temp_path = entry.path().join("temp1_input");
            if temp_path.exists() {
                return Some(temp_path);
            }
        }
    }
    None
}

pub fn parse_millidegrees(raw: &str) -> Option<f32> {
    let milli: i64 = raw.trim().parse().ok()?;
    let celsius = milli as f32 / 1000.0;
    if (-50.0..=200.0).contains(&celsius) {
        Some(celsius)
    } else {
        None
    }
}

/// Zero-dependency extractor for `smartctl -j` `"temperature": { "current": <num> }`.
pub fn parse_smartctl_json(json: &str) -> Option<f32> {
    let mut rest = json;
    while let Some(idx) = rest.find("\"temperature\"") {
        rest = &rest[idx + "\"temperature\"".len()..];
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let Some(after_brace) = after_colon.trim_start().strip_prefix('{') else {
            continue;
        };
        let obj_end = find_matching_brace(after_brace)?;
        if let Some(temp) = extract_json_number_field(&after_brace[..obj_end], "\"current\"") {
            return Some(temp);
        }
        rest = &after_brace[obj_end..];
    }
    None
}

fn find_matching_brace(s: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut in_string = false;
    let mut escape = false;
    for (i, b) in s.bytes().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn extract_json_number_field(obj: &str, key: &str) -> Option<f32> {
    let mut rest = obj;
    while let Some(idx) = rest.find(key) {
        rest = &rest[idx + key.len()..];
        let Some(after_colon) = rest.trim_start().strip_prefix(':') else {
            continue;
        };
        let val_start = after_colon.trim_start();
        let num_len = val_start
            .bytes()
            .take_while(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E'))
            .count();
        if num_len == 0 {
            return None;
        }
        if let Some(&next) = val_start.as_bytes().get(num_len)
            && !next.is_ascii_whitespace()
            && next != b','
            && next != b'}'
        {
            return None;
        }
        let temp = val_start[..num_len].parse::<f32>().ok()?;
        return (temp.is_finite() && (-50.0..=200.0).contains(&temp)).then_some(temp);
    }
    None
}

fn query_smartctl_temp(bin: &str, device_name: &str) -> Result<Option<f32>, CmdError> {
    if !is_safe_device_name(device_name) {
        return Ok(None);
    }
    let dev_path = format!("/dev/{device_name}");
    let stdout = run_command_bounded(
        bin,
        &["-j", "-A", "-n", "standby", "--", &dev_path],
        SMARTCTL_TIMEOUT,
        SMARTCTL_MAX_BYTES,
    )?;
    Ok(parse_smartctl_json(&stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_millidegrees() {
        assert_eq!(parse_millidegrees("48250\n"), Some(48.25));
        assert_eq!(parse_millidegrees("0"), Some(0.0));
        assert_eq!(parse_millidegrees("99999999"), None);
        assert_eq!(parse_millidegrees("not-a-number"), None);
    }

    #[test]
    fn parses_smartctl_json_output() {
        let fixture = r#"{
            "json_format_version": [1, 0],
            "device": { "name": "/dev/sda", "type": "sat" },
            "temperature": { "current": 37 }
        }"#;
        assert_eq!(parse_smartctl_json(fixture), Some(37.0));

        // Whitespace variations, decimal and negative temperatures.
        assert_eq!(
            parse_smartctl_json(
                r#"{"temperature" : { "power_cycle_min" : 20, "current" : 41.5 }}"#
            ),
            Some(41.5)
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature":{"current":-5.5}}"#),
            Some(-5.5)
        );

        // Out-of-range values rejected.
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": 255}}"#),
            None
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": 999}}"#),
            None
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": -60}}"#),
            None
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": 1e99}}"#),
            None
        );

        // Missing or malformed inputs rejected.
        assert_eq!(parse_smartctl_json(r#"{"device": {}}"#), None);
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": null}}"#),
            None
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": "37"}}"#),
            None
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": 37abc}}"#),
            None
        );
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"current": 37"#),
            None
        );
        // Must not read `"current"` from a sibling object outside `"temperature"`.
        assert_eq!(
            parse_smartctl_json(r#"{"temperature": {"min": 20}, "other": {"current": 42}}"#),
            None
        );
    }
}
