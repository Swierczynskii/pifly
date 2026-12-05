use std::collections::HashMap;
use std::fs;
use std::time::Instant;

use crate::model::NetworkInterfaceStats;

#[derive(Debug, Clone, Copy, Default)]
pub struct NetCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Default)]
pub struct NetworkCollector {
    prev_counters: HashMap<String, NetCounters>,
    prev_time: Option<Instant>,
}

impl NetworkCollector {
    pub fn collect(&mut self) -> Vec<NetworkInterfaceStats> {
        let now = Instant::now();
        let elapsed_secs = self
            .prev_time
            .map(|t| now.duration_since(t).as_secs_f64())
            .filter(|&s| s > 0.0);

        let current = fs::read_to_string("/proc/net/dev")
            .map(|s| parse_proc_net_dev(&s))
            .unwrap_or_default();

        let mut names: Vec<&String> = current.keys().collect();
        names.sort();

        let mut result = Vec::with_capacity(names.len());
        for name in names {
            let curr = current[name];
            let (rx_bps, tx_bps) = match (elapsed_secs, self.prev_counters.get(name)) {
                (Some(dt), Some(prev)) => (
                    curr.rx_bytes.saturating_sub(prev.rx_bytes) as f64 / dt,
                    curr.tx_bytes.saturating_sub(prev.tx_bytes) as f64 / dt,
                ),
                _ => (0.0, 0.0),
            };
            result.push(NetworkInterfaceStats {
                interface: name.clone(),
                rx_bytes_per_sec: rx_bps,
                tx_bytes_per_sec: tx_bps,
                rx_total_bytes: curr.rx_bytes,
                tx_total_bytes: curr.tx_bytes,
            });
        }

        self.prev_counters = current;
        self.prev_time = Some(now);
        result
    }
}

pub fn parse_proc_net_dev(content: &str) -> HashMap<String, NetCounters> {
    let mut out = HashMap::new();
    for line in content.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let vals: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        if vals.len() < 9 {
            continue;
        }
        out.insert(
            iface.to_string(),
            NetCounters {
                rx_bytes: vals[0],
                tx_bytes: vals[8],
            },
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_net_dev() {
        let fixture = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:   12345     100    0    0    0     0          0         0    12345     100    0    0    0     0       0          0
  eth0: 1000000    1000    0    0    0     0          0         0   500000     500    0    0    0     0       0          0
 wlan0:  250000     300    0    0    0     0          0         0   125000     200    0    0    0     0       0          0
";
        let stats = parse_proc_net_dev(fixture);
        assert_eq!(stats.len(), 2);
        assert!(!stats.contains_key("lo"));
        assert_eq!(stats["eth0"].rx_bytes, 1_000_000);
        assert_eq!(stats["eth0"].tx_bytes, 500_000);
        assert_eq!(stats["wlan0"].rx_bytes, 250_000);
        assert_eq!(stats["wlan0"].tx_bytes, 125_000);
    }
}
