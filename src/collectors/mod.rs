pub mod cpu;
pub mod memory;
pub mod network;
pub mod storage;
pub mod system;

use crate::collector::{now_unix_ms, TelemetryCollector};
use crate::collectors::cpu::CpuCollector;
use crate::collectors::memory::collect_memory;
use crate::collectors::network::NetworkCollector;
use crate::collectors::storage::{collect_filesystems, StorageCollector};
use crate::collectors::system::{collect_system_info, collect_uptime_seconds};
use crate::model::{SystemInfo, TelemetrySnapshot};

#[derive(Debug, Default)]
pub struct LinuxCollector {
    cpu: CpuCollector,
    storage: StorageCollector,
    network: NetworkCollector,
}

impl LinuxCollector {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TelemetryCollector for LinuxCollector {
    fn collect_system_info(&self) -> SystemInfo {
        collect_system_info()
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_unix_ms: now_unix_ms(),
            uptime_seconds: collect_uptime_seconds(),
            cpu: self.cpu.collect(),
            memory: collect_memory(),
            temperatures: Vec::new(),
            storage: self.storage.collect_devices(),
            filesystems: collect_filesystems(),
            network: self.network.collect(),
            gpu: None,
            processes: Vec::new(),
        }
    }
}
