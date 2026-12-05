use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::model::{StorageDevice, TemperatureReading};

const SMARTCTL_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct DiscoveredSensor {
    label: String,
    source: String,
    path: PathBuf,
}

#[derive(Debug)]
pub struct ThermalCollector {
    enable_smartctl: bool,
    sensors: Option<Vec<DiscoveredSensor>>,
    block_hwmon_cache: HashMap<String, Option<PathBuf>>,
    smartctl_cache: HashMap<String, (Instant, Option<f32>)>,
}

impl ThermalCollector {
    pub fn new(enable_smartctl: bool) -> Self {
        Self {
            enable_smartctl,
            sensors: None,
            block_hwmon_cache: HashMap::new(),
            smartctl_cache: HashMap::new(),
        }
    }

    pub fn collect_temperatures(&mut self) -> Vec<TemperatureReading> {
        let sensors = self.sensors.get_or_insert_with(|| {
            let mut list = discover_thermal_zones(Path::new("/sys/class/thermal"));
            list.extend(discover_hwmon(Path::new("/sys/class/hwmon")));
            list.sort_by(|a, b| a.source.cmp(&b.source).then(a.label.cmp(&b.label)));
            list
        });

        let mut readings = Vec::with_capacity(sensors.len());
        for s in sensors.iter() {
            if let Ok(raw) = fs::read_to_string(&s.path)
                && let Some(celsius) = parse_millidegrees(&raw)
            {
                readings.push(TemperatureReading {
                    label: s.label.clone(),
                    source: s.source.clone(),
                    celsius,
                });
            }
        }
        readings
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
                && let Ok(raw) = fs::read_to_string(path)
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

    fn read_smartctl_temp_cached(&mut self, device_name: &str) -> Option<f32> {
        let now = Instant::now();
        if let Some(&(checked_at, cached)) = self.smartctl_cache.get(device_name)
            && now.duration_since(checked_at) < SMARTCTL_CACHE_TTL
        {
            return cached;
        }

        let temp = query_smartctl_temp(device_name);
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
        let label = fs::read_to_string(path.join("type"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| name_str.to_string());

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
        let chip_name = fs::read_to_string(hwmon_dir.join("name"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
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

            let sensor_label = fs::read_to_string(hwmon_dir.join(format!("{prefix}_label")))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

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

#[derive(Deserialize)]
struct SmartctlJson {
    temperature: Option<SmartctlTemp>,
}

#[derive(Deserialize)]
struct SmartctlTemp {
    current: Option<f32>,
}

pub fn parse_smartctl_json(json: &str) -> Option<f32> {
    let parsed: SmartctlJson = serde_json::from_str(json).ok()?;
    parsed.temperature?.current
}

fn query_smartctl_temp(device_name: &str) -> Option<f32> {
    if !device_name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }

    let output = Command::new("smartctl")
        .args(["-j", "-A", &format!("/dev/{device_name}")])
        .output()
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_smartctl_json(&stdout)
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
        assert_eq!(parse_smartctl_json(r#"{"device": {}}"#), None);
    }
}
