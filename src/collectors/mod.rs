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
    candidates
        .iter()
        .copied()
        .find(|path| is_trusted_system_binary(Path::new(path)))
}

#[cfg(unix)]
const MAX_SYMLINK_DEPTH: usize = 40;

#[cfg(unix)]
fn is_trusted_system_binary(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some((target, symlinks_trusted)) = resolve_symlink_target(path) else {
        return false;
    };
    let Ok(meta) = fs::symlink_metadata(&target) else {
        return false;
    };
    symlinks_trusted && is_trusted_binary_metadata(meta.is_file(), meta.uid(), meta.mode())
}

#[cfg(unix)]
fn is_trusted_binary_metadata(is_file: bool, uid: u32, mode: u32) -> bool {
    is_file && uid == 0 && mode & 0o022 == 0
}

#[cfg(unix)]
fn resolve_symlink_target(path: &Path) -> Option<(std::path::PathBuf, bool)> {
    use std::os::unix::fs::MetadataExt;

    let mut current = path.to_path_buf();
    let mut symlinks_trusted = true;

    for _ in 0..=MAX_SYMLINK_DEPTH {
        let meta = fs::symlink_metadata(&current).ok()?;
        if !meta.file_type().is_symlink() {
            return Some((current, symlinks_trusted));
        }
        if meta.uid() != 0 {
            symlinks_trusted = false;
        }
        let link = fs::read_link(&current).ok()?;
        current = if link.is_absolute() {
            link
        } else {
            let parent = current
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let resolved_parent = fs::canonicalize(parent).ok()?;
            resolved_parent.join(link)
        };
    }

    None
}

#[cfg(not(unix))]
fn is_trusted_system_binary(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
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

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::fs::Permissions;
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

        struct TempDir {
            path: PathBuf,
        }

        impl TempDir {
            fn new() -> Self {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("pifly-resolve-binary-{}-{id}", std::process::id()));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).unwrap();
                let path = fs::canonicalize(&path).unwrap();
                Self { path }
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.path);
            }
        }

        fn create_file(dir: &TempDir, name: &str, mode: u32) -> PathBuf {
            let path = dir.path.join(name);
            fs::write(&path, b"binary").unwrap();
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            path
        }

        #[test]
        fn trusts_only_regular_root_owned_non_writable_binaries() {
            assert!(is_trusted_binary_metadata(true, 0, 0o755));
            assert!(is_trusted_binary_metadata(true, 0, 0o4755));
            assert!(!is_trusted_binary_metadata(false, 0, 0o755));
            assert!(!is_trusted_binary_metadata(true, 1000, 0o755));
            assert!(!is_trusted_binary_metadata(true, 0, 0o775));
            assert!(!is_trusted_binary_metadata(true, 0, 0o757));
            assert!(!is_trusted_binary_metadata(true, 0, 0o777));
            assert!(!is_trusted_binary_metadata(true, 0, 0o664));
            assert!(!is_trusted_binary_metadata(true, 0, 0o666));
        }

        #[test]
        fn resolves_symlink_chains_and_rejects_loops() {
            let dir = TempDir::new();
            let target = create_file(&dir, "vcgencmd-real", 0o755);
            let link1 = dir.path.join("vcgencmd-link1");
            let link2 = dir.path.join("vcgencmd-link2");
            symlink(&target, &link1).unwrap();
            symlink("vcgencmd-link1", &link2).unwrap();

            let target_resolved = resolve_symlink_target(&target).unwrap();
            assert_eq!(target_resolved.0, target);
            assert!(target_resolved.1);

            let link_owner_is_root = fs::symlink_metadata(&link1).unwrap().uid() == 0;
            let link1_resolved = resolve_symlink_target(&link1).unwrap();
            assert_eq!(link1_resolved.0, target);
            assert_eq!(link1_resolved.1, link_owner_is_root);
            let link2_resolved = resolve_symlink_target(&link2).unwrap();
            assert_eq!(link2_resolved.0, target);
            assert_eq!(link2_resolved.1, link_owner_is_root);

            let loop_a = dir.path.join("loop-a");
            let loop_b = dir.path.join("loop-b");
            symlink(&loop_b, &loop_a).unwrap();
            symlink(&loop_a, &loop_b).unwrap();
            assert!(resolve_symlink_target(&loop_a).is_none());
        }

        #[test]
        fn resolves_relative_symlinks_through_directory_symlinks() {
            let dir = TempDir::new();
            let real_dir = dir.path.join("real");
            fs::create_dir_all(&real_dir).unwrap();
            let target = create_file(&dir, "target", 0o755);
            let link = real_dir.join("link");
            symlink("../target", &link).unwrap();
            let dir_link = dir.path.join("a");
            symlink("real", &dir_link).unwrap();

            let path = dir_link.join("link");
            let resolved = resolve_symlink_target(&path).unwrap();
            assert_eq!(
                fs::canonicalize(&resolved.0).unwrap(),
                fs::canonicalize(&target).unwrap()
            );
            assert_eq!(resolved.1, fs::symlink_metadata(&link).unwrap().uid() == 0);
        }

        #[test]
        fn rejects_non_root_owned_binary() {
            let dir = TempDir::new();
            let path = create_file(&dir, "non-root-755", 0o755);
            if fs::symlink_metadata(&path).unwrap().uid() == 0 {
                std::os::unix::fs::chown(&path, Some(1000), None).unwrap();
            }
            assert_ne!(fs::symlink_metadata(&path).unwrap().uid(), 0);
            assert!(!is_trusted_system_binary(&path));
            let link = dir.path.join("non-root-link");
            symlink(&path, &link).unwrap();
            assert!(!is_trusted_system_binary(&link));
        }

        #[test]
        fn rejects_writable_and_untrusted_temp_binaries_even_via_symlink() {
            let dir = TempDir::new();
            let trusted_mode = create_file(&dir, "root-or-user-755", 0o755);
            let owner = fs::metadata(&trusted_mode).unwrap().uid();
            let expected = owner == 0;
            let link = dir.path.join("link-to-755");
            symlink(&trusted_mode, &link).unwrap();

            assert_eq!(is_trusted_system_binary(&trusted_mode), expected);
            assert_eq!(is_trusted_system_binary(&link), expected);

            for (name, mode) in [
                ("world-writable", 0o777),
                ("world-writable-no-group", 0o757),
                ("group-writable", 0o775),
                ("group-writable-group-exec", 0o770),
            ] {
                let path = create_file(&dir, name, mode);
                assert!(!is_trusted_system_binary(&path));
                let symlink_path = dir.path.join(format!("{name}-link"));
                symlink(&path, &symlink_path).unwrap();
                assert!(!is_trusted_system_binary(&symlink_path));
            }

            let dir_path = dir.path.join("not-a-file");
            fs::create_dir_all(&dir_path).unwrap();
            assert!(!is_trusted_system_binary(&dir_path));
        }
    }
}
