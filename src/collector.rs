use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::{SystemInfo, TelemetrySnapshot};

/// Abstraction for collecting static system metadata and live telemetry snapshots.
///
/// Implementations may hold internal state (e.g. previous `/proc/stat` counters)
/// to compute per-interval deltas.
pub trait TelemetryCollector: Send {
    fn collect_system_info(&self) -> SystemInfo;
    fn collect_snapshot(&mut self) -> TelemetrySnapshot;
}

/// Placeholder collector used until hardware/OS collectors are wired in.
#[derive(Debug, Default)]
pub struct StubCollector;

impl TelemetryCollector for StubCollector {
    fn collect_system_info(&self) -> SystemInfo {
        SystemInfo {
            arch: std::env::consts::ARCH.to_string(),
            ..SystemInfo::default()
        }
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_unix_ms: now_unix_ms(),
            ..TelemetrySnapshot::default()
        }
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
