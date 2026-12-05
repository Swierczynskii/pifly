pub mod cpu;
pub mod gpu;
pub mod memory;
pub mod network;
pub mod storage;
pub mod system;
pub mod thermal;

use crate::collector::{now_unix_ms, TelemetryCollector};
use crate::collectors::cpu::CpuCollector;
use crate::collectors::gpu::GpuCollector;
use crate::collectors::memory::collect_memory;
use crate::collectors::network::NetworkCollector;
use crate::collectors::storage::{collect_filesystems, StorageCollector};
use crate::collectors::system::{collect_system_info, collect_uptime_seconds};
use crate::collectors::thermal::ThermalCollector;
use crate::model::{SystemInfo, TelemetrySnapshot};

#[derive(Debug)]
pub struct LinuxCollector {
    cpu: CpuCollector,
    storage: StorageCollector,
    network: NetworkCollector,
    thermal: ThermalCollector,
    gpu: GpuCollector,
}

impl LinuxCollector {
    pub fn new(enable_smartctl: bool) -> Self {
        Self {
            cpu: CpuCollector::default(),
            storage: StorageCollector::default(),
            network: NetworkCollector::default(),
            thermal: ThermalCollector::new(enable_smartctl),
            gpu: GpuCollector::new(),
        }
    }
}

impl Default for LinuxCollector {
    fn default() -> Self {
        Self::new(false)
    }
}

impl TelemetryCollector for LinuxCollector {
    fn collect_system_info(&self) -> SystemInfo {
        collect_system_info()
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        let mut cpu = self.cpu.collect();
        let mut storage = self.storage.collect_devices();
        self.thermal.enrich_storage_temperatures(&mut storage);
        let (gpu, throttled_flags) = self.gpu.collect();
        cpu.throttled_flags = throttled_flags;

        TelemetrySnapshot {
            timestamp_unix_ms: now_unix_ms(),
            uptime_seconds: collect_uptime_seconds(),
            cpu,
            memory: collect_memory(),
            temperatures: self.thermal.collect_temperatures(),
            storage,
            filesystems: collect_filesystems(),
            network: self.network.collect(),
            gpu,
            processes: Vec::new(),
        }
    }
}
