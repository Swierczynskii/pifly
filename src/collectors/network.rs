use std::collections::BTreeMap;
use std::time::Instant;

use crate::collectors::read_bounded_string;
use crate::model::NetworkInterfaceStats;

#[derive(Debug, Clone, Copy, Default)]
pub struct NetCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Default)]
pub struct NetworkCollector {
    prev_counters: BTreeMap<String, NetCounters>,
    prev_time: Option<Instant>,
}

impl NetworkCollector {
    pub fn collect(&mut self) -> Vec<NetworkInterfaceStats> {
        let now = Instant::now();
        let elapsed_secs = self
            .prev_time
            .map(|t| now.duration_since(t).as_secs_f64())
            .filter(|&s| s > 0.0);

        let current = read_bounded_string("/proc/net/dev", 128 * 1024)
            .map(|s| parse_proc_net_dev(&s))
            .unwrap_or_default();

        let mut result = Vec::with_capacity(current.len());
        for (name, &curr) in &current {
            let (rx_bps, tx_bps) = match (elapsed_secs, self.prev_counters.get(name)) {
                (Some(dt), Some(prev)) => {
                    let rx = curr.rx_bytes.saturating_sub(prev.rx_bytes) as f64 / dt;
                    let tx = curr.tx_bytes.saturating_sub(prev.tx_bytes) as f64 / dt;
                    (
                        if rx.is_finite() { rx } else { 0.0 },
                        if tx.is_finite() { tx } else { 0.0 },
                    )
                }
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

pub fn parse_proc_net_dev(content: &str) -> BTreeMap<String, NetCounters> {
    let mut out = BTreeMap::new();
    for line in content.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        if iface.is_empty() || iface == "lo" {
            continue;
        }
        let mut parts = rest.split_whitespace();
        let Some(rx_bytes) = parts.next().and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        let Some(tx_bytes) = parts.nth(7).and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        out.insert(iface.to_string(), NetCounters { rx_bytes, tx_bytes });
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
