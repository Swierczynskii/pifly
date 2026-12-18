use crate::collectors::read_bounded_string;
use crate::model::MemoryMetrics;

pub fn collect_memory() -> MemoryMetrics {
    read_bounded_string("/proc/meminfo", 64 * 1024)
        .map(|s| parse_meminfo(&s))
        .unwrap_or_default()
}

pub fn parse_meminfo(content: &str) -> MemoryMetrics {
    let mut mem_total_kb = 0u64;
    let mut mem_free_kb = 0u64;
    let mut mem_available_kb = None;
    let mut buffers_kb = 0u64;
    let mut cached_kb = 0u64;
    let mut sreclaimable_kb = 0u64;
    let mut swap_total_kb = 0u64;
    let mut swap_free_kb = 0u64;

    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val) = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        match key {
            "MemTotal" => mem_total_kb = val,
            "MemFree" => mem_free_kb = val,
            "MemAvailable" => mem_available_kb = Some(val),
            "Buffers" => buffers_kb = val,
            "Cached" => cached_kb = val,
            "SReclaimable" => sreclaimable_kb = val,
            "SwapTotal" => swap_total_kb = val,
            "SwapFree" => swap_free_kb = val,
            _ => {}
        }
    }

    let cached_all_kb = buffers_kb
        .saturating_add(cached_kb)
        .saturating_add(sreclaimable_kb);
    let available_kb = mem_available_kb.unwrap_or_else(|| mem_free_kb.saturating_add(cached_all_kb));
    let used_kb = mem_total_kb.saturating_sub(available_kb);
    let swap_used_kb = swap_total_kb.saturating_sub(swap_free_kb);

    MemoryMetrics {
        total_bytes: mem_total_kb.saturating_mul(1024),
        used_bytes: used_kb.saturating_mul(1024),
        available_bytes: available_kb.saturating_mul(1024),
        cached_bytes: cached_all_kb.saturating_mul(1024),
        swap_total_bytes: swap_total_kb.saturating_mul(1024),
        swap_used_bytes: swap_used_kb.saturating_mul(1024),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo() {
        let fixture = "\
MemTotal:        8000000 kB
MemFree:         2000000 kB
MemAvailable:    5000000 kB
Buffers:          500000 kB
Cached:          2000000 kB
SReclaimable:     500000 kB
SwapTotal:       2000000 kB
SwapFree:        1500000 kB
";
        let m = parse_meminfo(fixture);
        assert_eq!(m.total_bytes, 8_000_000 * 1024);
        assert_eq!(m.available_bytes, 5_000_000 * 1024);
        assert_eq!(m.used_bytes, 3_000_000 * 1024);
        assert_eq!(m.cached_bytes, 3_000_000 * 1024);
        assert_eq!(m.swap_total_bytes, 2_000_000 * 1024);
        assert_eq!(m.swap_used_bytes, 500_000 * 1024);
    }
}
