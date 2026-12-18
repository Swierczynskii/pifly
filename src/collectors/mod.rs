pub mod cpu;
pub mod gpu;
pub mod memory;
pub mod network;
pub mod process;
pub mod storage;
pub mod system;
pub mod thermal;

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use crate::collector::{now_unix_ms, TelemetryCollector};
use crate::collectors::cpu::CpuCollector;
use crate::collectors::gpu::GpuCollector;
use crate::collectors::memory::collect_memory;
use crate::collectors::network::NetworkCollector;
use crate::collectors::process::ProcessCollector;
use crate::collectors::storage::StorageCollector;
use crate::collectors::system::{StaticSystemInfo, collect_uptime_seconds};
use crate::collectors::thermal::ThermalCollector;
use crate::model::{SystemInfo, TelemetrySnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmdError {
    NotFound,
    Failed,
}

pub(crate) fn read_bounded_string(path: impl AsRef<Path>, max_bytes: u64) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = String::new();
    file.take(max_bytes).read_to_string(&mut buf).ok()?;
    Some(buf)
}

pub(crate) fn read_trimmed_bounded(path: impl AsRef<Path>, max_bytes: u64) -> Option<String> {
    let raw = read_bounded_string(path, max_bytes)?;
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn is_safe_device_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn resolve_system_binary(candidates: &[&'static str]) -> Option<&'static str> {
    for &path in candidates {
        if let Ok(meta) = fs::metadata(path)
            && meta.is_file()
            && is_not_world_writable(&meta)
        {
            return Some(path);
        }
    }
    None
}

#[cfg(unix)]
fn is_not_world_writable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.mode() & 0o002 == 0
}

#[cfg(not(unix))]
fn is_not_world_writable(_meta: &fs::Metadata) -> bool {
    true
}

#[cfg(unix)]
pub(crate) fn run_command_bounded(
    bin: &str,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Result<String, CmdError> {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => CmdError::NotFound,
            _ => CmdError::Failed,
        })?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(CmdError::Failed);
    };

    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        drop(stdout);
        let _ = child.kill();
        let _ = child.wait();
        return Err(CmdError::Failed);
    }

    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    let mut timed_out = false;
    let mut read_failed = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            break;
        }
        let rem_ms = deadline
            .duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as libc::c_int;

        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if prc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            read_failed = true;
            break;
        }
        if prc == 0 {
            timed_out = true;
            break;
        }

        let mut eof = false;
        loop {
            let remaining_cap = max_bytes.saturating_sub(buf.len());
            if remaining_cap > 0 {
                let to_read = chunk.len().min(remaining_cap);
                let n = unsafe {
                    libc::read(fd, chunk.as_mut_ptr().cast::<libc::c_void>(), to_read)
                };
                if n > 0 {
                    buf.extend_from_slice(&chunk[..n as usize]);
                } else if n == 0 {
                    eof = true;
                    break;
                } else {
                    match io::Error::last_os_error().kind() {
                        io::ErrorKind::Interrupted => continue,
                        io::ErrorKind::WouldBlock => break,
                        _ => {
                            read_failed = true;
                            break;
                        }
                    }
                }
            } else {
                let mut probe = [0u8; 1];
                let n = unsafe { libc::read(fd, probe.as_mut_ptr().cast::<libc::c_void>(), 1) };
                if n > 0 {
                    truncated = true;
                    break;
                } else if n == 0 {
                    eof = true;
                    break;
                } else {
                    match io::Error::last_os_error().kind() {
                        io::ErrorKind::Interrupted => continue,
                        io::ErrorKind::WouldBlock => break,
                        _ => {
                            read_failed = true;
                            break;
                        }
                    }
                }
            }
        }

        if eof || truncated || read_failed {
            break;
        }
    }

    drop(stdout);

    if timed_out || truncated || read_failed {
        let _ = child.kill();
        let _ = child.wait();
        return Err(CmdError::Failed);
    }

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CmdError::Failed);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CmdError::Failed);
            }
        }
    };

    if !status.success() {
        return Err(CmdError::Failed);
    }

    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(not(unix))]
pub(crate) fn run_command_bounded(
    _bin: &str,
    _args: &[&str],
    _timeout: Duration,
    _max_bytes: usize,
) -> Result<String, CmdError> {
    Err(CmdError::Failed)
}

#[derive(Debug)]
pub struct LinuxCollector {
    cpu: CpuCollector,
    storage: StorageCollector,
    network: NetworkCollector,
    thermal: ThermalCollector,
    gpu: GpuCollector,
    process: ProcessCollector,
    static_system_info: OnceLock<StaticSystemInfo>,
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
            static_system_info: OnceLock::new(),
        }
    }
}

impl TelemetryCollector for LinuxCollector {
    fn collect_system_info(&self) -> SystemInfo {
        self.static_system_info
            .get_or_init(StaticSystemInfo::collect)
            .to_system_info(collect_uptime_seconds())
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        let mut cpu = self.cpu.collect();
        let mut storage = self.storage.collect_devices();
        self.thermal.enrich_storage_temperatures(&mut storage);
        let (temperatures, thermal_zone0_temp) = self.thermal.collect_temperatures_with_soc();
        let (gpu, throttled_flags) = self.gpu.collect(thermal_zone0_temp);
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
            temperatures,
            storage,
            filesystems: self.storage.collect_filesystems(),
            network: self.network.collect(),
            gpu,
            processes: self.process.collect(has_v3d_stats, gpu_active),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_safe_device_names() {
        assert!(is_safe_device_name("sda"));
        assert!(is_safe_device_name("nvme0n1"));
        assert!(is_safe_device_name("mmcblk0"));
        assert!(is_safe_device_name("dm-0"));
        assert!(is_safe_device_name("disk_1"));
        assert!(!is_safe_device_name(""));
        assert!(!is_safe_device_name("-sda"));
        assert!(!is_safe_device_name("sda/../../etc"));
        assert!(!is_safe_device_name("sda\0"));
        assert!(!is_safe_device_name("sda 1"));
    }
}
