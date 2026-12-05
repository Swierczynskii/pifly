pub mod cpu;
pub mod gpu;
pub mod memory;
pub mod network;
pub mod process;
pub mod storage;
pub mod system;
pub mod thermal;

use std::time::Duration;

use crate::collector::{now_unix_ms, TelemetryCollector};
use crate::collectors::cpu::CpuCollector;
use crate::collectors::gpu::GpuCollector;
use crate::collectors::memory::collect_memory;
use crate::collectors::network::NetworkCollector;
use crate::collectors::process::ProcessCollector;
use crate::collectors::storage::StorageCollector;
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
    process: ProcessCollector,
}

impl LinuxCollector {
    pub fn new(top_processes: usize, enable_smartctl: bool) -> Self {
        Self::with_process_interval(top_processes, Duration::from_secs(3), enable_smartctl)
    }

    pub fn with_process_interval(
        top_processes: usize,
        process_interval: Duration,
        enable_smartctl: bool,
    ) -> Self {
        Self {
            cpu: CpuCollector::default(),
            storage: StorageCollector::default(),
            network: NetworkCollector::default(),
            thermal: ThermalCollector::new(enable_smartctl),
            gpu: GpuCollector::new(),
            process: ProcessCollector::new(top_processes, process_interval),
        }
    }
}

impl Default for LinuxCollector {
    fn default() -> Self {
        Self::new(15, false)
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
        let has_v3d_stats = self.gpu.has_engine_stats();
        let gpu_active = gpu
            .as_ref()
            .and_then(|g| g.utilization_percent)
            .is_some_and(|u| u > 0.0);

        TelemetrySnapshot {
            timestamp_unix_ms: now_unix_ms(),
            uptime_seconds: collect_uptime_seconds(),
            cpu,
            memory: collect_memory(),
            temperatures: self.thermal.collect_temperatures(),
            storage,
            filesystems: self.storage.collect_filesystems(),
            network: self.network.collect(),
            gpu,
            processes: self.process.collect(has_v3d_stats, gpu_active),
        }
    }
}
