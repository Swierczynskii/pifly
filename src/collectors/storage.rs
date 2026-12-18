use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::ffi::CString;
use std::time::{Duration, Instant};

use crate::collectors::{is_safe_device_name, read_bounded_string, read_trimmed_bounded};
use crate::model::{FilesystemUsage, StorageDevice};

const SECTOR_SIZE_BYTES: u64 = 512;
const FILESYSTEM_CACHE_TTL: Duration = Duration::from_secs(5);

const IGNORED_FS_TYPES: &[&str] = &[
    "9p",
    "autofs",
    "bpf",
    "cgroup",
    "cgroup2",
    "cifs",
    "configfs",
    "debugfs",
    "devpts",
    "devtmpfs",
    "efivarfs",
    "fusectl",
    "hugetlbfs",
    "mqueue",
    "nfs",
    "nfs4",
    "nsfs",
    "overlay",
    "proc",
    "pstore",
    "ramfs",
    "rpc_pipefs",
    "securityfs",
    "smb3",
    "squashfs",
    "sshfs",
    "sysfs",
    "tmpfs",
    "tracefs",
];

#[derive(Debug, Clone, Copy, Default)]
pub struct DiskCounters {
    pub read_sectors: u64,
    pub write_sectors: u64,
}

#[derive(Debug, Default)]
pub struct StorageCollector {
    prev_counters: BTreeMap<String, DiskCounters>,
    prev_time: Option<Instant>,
    model_cache: HashMap<String, Option<String>>,
    fs_cache: Option<(Instant, Vec<FilesystemUsage>)>,
}

impl StorageCollector {
    pub fn collect_devices(&mut self) -> Vec<StorageDevice> {
        let now = Instant::now();
        let elapsed_secs = self
            .prev_time
            .map(|t| now.duration_since(t).as_secs_f64())
            .filter(|&s| s > 0.0);

        let current = read_bounded_string("/proc/diskstats", 256 * 1024)
            .map(|s| parse_diskstats(&s))
            .unwrap_or_default();

        let mut devices = Vec::with_capacity(current.len());

        for (name, &curr) in &current {
            let (read_bps, write_bps) = match (elapsed_secs, self.prev_counters.get(name)) {
                (Some(dt), Some(prev)) => {
                    let read_bytes = curr
                        .read_sectors
                        .saturating_sub(prev.read_sectors)
                        .saturating_mul(SECTOR_SIZE_BYTES);
                    let write_bytes = curr
                        .write_sectors
                        .saturating_sub(prev.write_sectors)
                        .saturating_mul(SECTOR_SIZE_BYTES);
                    let read_rate = read_bytes as f64 / dt;
                    let write_rate = write_bytes as f64 / dt;
                    (
                        if read_rate.is_finite() { read_rate } else { 0.0 },
                        if write_rate.is_finite() { write_rate } else { 0.0 },
                    )
                }
                _ => (0.0, 0.0),
            };

            let model = self
                .model_cache
                .entry(name.clone())
                .or_insert_with(|| read_block_model(name))
                .clone();

            devices.push(StorageDevice {
                name: name.clone(),
                model,
                temperature_celsius: None,
                read_bytes_per_sec: read_bps,
                write_bytes_per_sec: write_bps,
            });
        }

        self.prev_counters = current;
        self.prev_time = Some(now);
        devices
    }

    pub fn collect_filesystems(&mut self) -> Vec<FilesystemUsage> {
        if let Some((cached_at, cached)) = &self.fs_cache
            && cached_at.elapsed() < FILESYSTEM_CACHE_TTL
        {
            return cached.clone();
        }
        let fresh = collect_filesystems();
        self.fs_cache = Some((Instant::now(), fresh.clone()));
        fresh
    }
}

pub fn collect_filesystems() -> Vec<FilesystemUsage> {
    let Some(mounts_raw) = read_bounded_string("/proc/mounts", 256 * 1024) else {
        return Vec::new();
    };
    let entries = parse_mounts(&mounts_raw);
    let mut result = Vec::new();
    let mut seen_mounts = HashSet::new();

    for (device, mount_point, fs_type) in entries {
        if !seen_mounts.insert(mount_point.clone()) {
            continue;
        }
        if let Some((total, used, available)) = statvfs_usage(&mount_point)
            && total > 0
        {
            result.push(FilesystemUsage {
                mount_point,
                device,
                fs_type,
                total_bytes: total,
                used_bytes: used,
                available_bytes: available,
            });
        }
    }

    result
}

pub fn parse_mounts(content: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let (Some(device), Some(mount_point), Some(fs_type)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if IGNORED_FS_TYPES.contains(&fs_type) || fs_type.starts_with("fuse") {
            continue;
        }
        if !device.starts_with('/') {
            continue;
        }
        out.push((
            device.to_string(),
            unescape_mount_path(mount_point),
            fs_type.to_string(),
        ));
    }
    out
}

fn unescape_mount_path(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val = ((bytes[i + 1] - b'0') << 6)
                | ((bytes[i + 2] - b'0') << 3)
                | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(all(target_os = "linux", target_pointer_width = "32"))]
fn statvfs_usage(mount_point: &str) -> Option<(u64, u64, u64)> {
    let c_path = CString::new(mount_point).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs64>::uninit();
    let rc = unsafe { libc::statvfs64(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    let free = (stat.f_bfree as u64).saturating_mul(frsize);
    let available = (stat.f_bavail as u64).saturating_mul(frsize);
    let used = total.saturating_sub(free);
    Some((total, used, available))
}

#[cfg(all(unix, not(all(target_os = "linux", target_pointer_width = "32"))))]
#[allow(clippy::unnecessary_cast)]
fn statvfs_usage(mount_point: &str) -> Option<(u64, u64, u64)> {
    let c_path = CString::new(mount_point).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    let free = (stat.f_bfree as u64).saturating_mul(frsize);
    let available = (stat.f_bavail as u64).saturating_mul(frsize);
    let used = total.saturating_sub(free);
    Some((total, used, available))
}

#[cfg(not(unix))]
fn statvfs_usage(_mount_point: &str) -> Option<(u64, u64, u64)> {
    None
}

pub fn parse_diskstats(content: &str) -> BTreeMap<String, DiskCounters> {
    let mut out = BTreeMap::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.nth(2) else {
            continue;
        };
        if !is_whole_disk(name) {
            continue;
        }
        let Some(read_sectors) = parts.nth(2).and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        let Some(write_sectors) = parts.nth(3).and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        out.insert(
            name.to_string(),
            DiskCounters {
                read_sectors,
                write_sectors,
            },
        );
    }
    out
}

/// Returns true for whole physical/virtual block devices (excludes partitions, loop, ram, zram).
pub fn is_whole_disk(name: &str) -> bool {
    if !is_safe_device_name(name) {
        return false;
    }
    if let Some(rest) = name.strip_prefix("nvme") {
        // Whole NVMe namespaces look like `nvme0n1`; controllers (`nvme0`) and
        // partitions (`nvme0n1p1`) are excluded.
        return rest.contains('n') && !rest.contains('p');
    }
    if name.starts_with("mmcblk") {
        // Whole SD/eMMC cards look like `mmcblk0`; partitions look like `mmcblk0p1`.
        return !name.contains('p') && !name.contains("boot") && !name.contains("rpmb");
    }
    if name.starts_with("sd") || name.starts_with("vd") || name.starts_with("hd") {
        // Whole disks look like `sda`, `vda`; partitions have trailing digits (`sda1`).
        return name.len() > 2 && !name.ends_with(|c: char| c.is_ascii_digit());
    }
    false
}

fn read_block_model(device: &str) -> Option<String> {
    if !is_safe_device_name(device) {
        return None;
    }
    read_trimmed_bounded(format!("/sys/block/{device}/device/model"), 256)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_whole_disks_only() {
        assert!(is_whole_disk("nvme0n1"));
        assert!(!is_whole_disk("nvme0"));
        assert!(!is_whole_disk("nvme0n1p1"));
        assert!(is_whole_disk("mmcblk0"));
        assert!(!is_whole_disk("mmcblk0p2"));
        assert!(!is_whole_disk("mmcblk0boot0"));
        assert!(is_whole_disk("sda"));
        assert!(!is_whole_disk("sda1"));
        assert!(!is_whole_disk("loop0"));
        assert!(!is_whole_disk("zram0"));
        assert!(!is_whole_disk("sda/../../etc"));
        assert!(!is_whole_disk("-sda"));
        assert!(!is_whole_disk(""));
    }

    #[test]
    fn unescapes_octal_mount_paths() {
        assert_eq!(unescape_mount_path("/mnt/plain"), "/mnt/plain");
        assert_eq!(unescape_mount_path("/mnt/my\\040drive"), "/mnt/my drive");
        assert_eq!(
            unescape_mount_path("/mnt/tab\\011nl\\012bs\\134end"),
            "/mnt/tab\tnl\nbs\\end"
        );
        // Escaped backslash followed by literal `040` must not collapse into a space.
        assert_eq!(unescape_mount_path("/mnt/\\134040"), "/mnt/\\040");
    }

    #[test]
    fn parses_diskstats_fixture() {
        let fixture = "\
 179       0 mmcblk0 100 0 2000 50 40 0 800 20 0 10 70
 179       1 mmcblk0p1 10 0 200 5 4 0 80 2 0 1 7
 259       0 nvme0n1 500 0 16000 100 250 0 8000 50 0 20 150
   7       0 loop0 0 0 0 0 0 0 0 0 0 0 0
";
        let stats = parse_diskstats(fixture);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats["mmcblk0"].read_sectors, 2000);
        assert_eq!(stats["mmcblk0"].write_sectors, 800);
        assert_eq!(stats["nvme0n1"].read_sectors, 16000);
        assert_eq!(stats["nvme0n1"].write_sectors, 8000);
    }

    #[test]
    fn parses_mounts_filtering_virtual_and_network_fs() {
        let fixture = "\
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
/dev/mmcblk0p2 / ext4 rw,noatime 0 0
/dev/mmcblk0p1 /boot/firmware vfat rw,relatime 0 0
tmpfs /run tmpfs rw,nosuid,nodev 0 0
/dev/nvme0n1p1 /mnt/my\\040drive ext4 rw 0 0
nas.local:/export/media /mnt/nfs nfs4 rw 0 0
//fileserver/share /mnt/smb cifs rw 0 0
//fileserver/share2 /mnt/smb3 smb3 rw 0 0
user@host:/remote /mnt/sshfs fuse.sshfs rw 0 0
/dev/sda1 /mnt/ntfs fuseblk rw 0 0
/dev/virtio /mnt/host 9p rw 0 0
systemd-1 /mnt/auto autofs rw 0 0
";
        let mounts = parse_mounts(fixture);
        assert_eq!(mounts.len(), 3);
        assert_eq!(mounts[0].1, "/");
        assert_eq!(mounts[1].1, "/boot/firmware");
        assert_eq!(mounts[2].1, "/mnt/my drive");
    }
}
