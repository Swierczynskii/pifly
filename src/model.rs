use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub active_listeners: usize,
    pub sampler_running: bool,
    pub interval_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SystemInfo {
    pub hostname: Option<String>,
    pub os_name: Option<String>,
    pub os_version: Option<String>,
    pub kernel_version: Option<String>,
    pub arch: String,
    pub board_model: Option<String>,
    pub cpu_model: Option<String>,
    pub cpu_cores: usize,
    pub total_memory_bytes: u64,
    pub total_swap_bytes: u64,
    pub uptime_seconds: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TelemetrySnapshot {
    pub timestamp_unix_ms: u64,
    pub uptime_seconds: f64,
    pub cpu: CpuMetrics,
    pub memory: MemoryMetrics,
    pub temperatures: Vec<TemperatureReading>,
    pub storage: Vec<StorageDevice>,
    pub filesystems: Vec<FilesystemUsage>,
    pub network: Vec<NetworkInterfaceStats>,
    pub gpu: Option<GpuMetrics>,
    pub processes: Vec<ProcessInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CpuMetrics {
    pub total_usage_percent: f32,
    pub per_core_usage_percent: Vec<f32>,
    #[serde(default)]
    pub breakdown: CpuBreakdown,
    pub load_avg_1m: f64,
    pub load_avg_5m: f64,
    pub load_avg_15m: f64,
    pub frequency_mhz: Option<f64>,
    pub throttled_flags: Option<u32>,
}

/// Detailed `top`-like CPU time breakdown percentages.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CpuBreakdown {
    pub user_percent: f32,
    pub nice_percent: f32,
    pub system_percent: f32,
    pub idle_percent: f32,
    pub iowait_percent: f32,
    pub irq_percent: f32,
    pub softirq_percent: f32,
    pub steal_percent: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MemoryMetrics {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub cached_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TemperatureReading {
    pub label: String,
    pub source: String,
    pub celsius: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StorageDevice {
    pub name: String,
    pub model: Option<String>,
    pub temperature_celsius: Option<f32>,
    pub read_bytes_per_sec: f64,
    pub write_bytes_per_sec: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FilesystemUsage {
    pub mount_point: String,
    pub device: String,
    pub fs_type: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkInterfaceStats {
    pub interface: String,
    pub rx_bytes_per_sec: f64,
    pub tx_bytes_per_sec: f64,
    pub rx_total_bytes: u64,
    pub tx_total_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct GpuMetrics {
    pub model: Option<String>,
    pub temperature_celsius: Option<f32>,
    pub clock_mhz: Option<f64>,
    pub memory_total_bytes: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    pub utilization_percent: Option<f32>,
    pub engines: Vec<GpuEngineUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GpuEngineUsage {
    pub name: String,
    pub utilization_percent: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub state: String,
    pub cpu_percent: f32,
    pub gpu_percent: Option<f32>,
    pub memory_rss_bytes: u64,
    pub threads: u32,
}
