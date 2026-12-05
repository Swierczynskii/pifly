use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "rpi-monitor",
    version,
    about = "Lightweight on-demand Raspberry Pi telemetry service"
)]
pub struct Config {
    /// Address and port to bind the HTTP/WebSocket server to.
    #[arg(long, env = "RPI_MONITOR_BIND", default_value = "0.0.0.0:9100")]
    pub bind: SocketAddr,

    /// Sampling interval in milliseconds while at least one streaming client is connected.
    #[arg(
        long,
        env = "RPI_MONITOR_INTERVAL_MS",
        default_value_t = 1000,
        value_parser = clap::value_parser!(u64).range(100..=60_000)
    )]
    pub interval_ms: u64,

    /// Maximum number of top processes to include in snapshots.
    #[arg(
        long,
        env = "RPI_MONITOR_TOP_PROCESSES",
        default_value_t = 15,
        value_parser = clap::value_parser!(u16).range(0..=500)
    )]
    pub top_processes: u16,

    /// Minimum interval in milliseconds between `/proc` process table rescans.
    /// Defaults to 3000ms (matching `top`'s default) to keep CPU usage under 1%
    /// while core metrics still stream every `interval_ms`.
    #[arg(
        long,
        env = "RPI_MONITOR_PROCESS_INTERVAL_MS",
        default_value_t = 3000,
        value_parser = clap::value_parser!(u64).range(100..=60_000)
    )]
    pub process_interval_ms: u64,

    /// Enable optional smartctl fallback for SATA/USB storage temperatures.
    #[arg(long, env = "RPI_MONITOR_ENABLE_SMARTCTL", default_value_t = false)]
    pub enable_smartctl: bool,
}

impl Config {
    pub fn sample_interval(&self) -> Duration {
        Duration::from_millis(self.interval_ms)
    }

    pub fn process_interval(&self) -> Duration {
        Duration::from_millis(self.process_interval_ms)
    }
}
