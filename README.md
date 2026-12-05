# rpi-monitor

> **Status: Early-stage development (`v0.0.3`)** — APIs and payload fields may still change.
> Currently supports **Raspberry Pi OS (Debian-based, 64-bit `aarch64`) only**.

A lightweight, **on-demand** system telemetry service written in Rust for **Raspberry Pi 4 / 5** running **Raspberry Pi OS (Debian-based)**.

## Key Design: Zero Idle Overhead

- **0 listeners connected → 0 background work.** No timers fire and no `/proc` or `/sys` files are read; the process sleeps in `epoll`.
- **1+ streaming clients connected → 1 shared sampler.** The first WebSocket (`/api/ws`) or SSE (`/api/stream`) client starts a single periodic collector loop (default: 1 second) shared by all clients. When the last client disconnects, the sampler stops immediately.
- **On-demand REST.** Calling `GET /api/snapshot` or `GET /api/processes` reuses the latest snapshot if streaming is active, or collects once on demand without starting any background loop.

---

## API Endpoints

| Method & Path | Description |
|---|---|
| `GET /api/health` | Service status, version, `active_listeners`, `sampler_running`, and `interval_ms`. |
| `GET /api/system` | Static system info: hostname, OS/distro, kernel, arch, Pi board model, CPU model/cores, total RAM/swap, uptime. |
| `GET /api/snapshot` | One-off full telemetry snapshot (CPU, per-core CPU, load, freq, throttle flags, RAM/swap, temperatures, storage I/O & temps, filesystems, network I/O, GPU, top processes). |
| `GET /api/processes` | Top processes (`?sort=cpu\|mem\|gpu&limit=N`) with per-process CPU%, RSS memory, threads, and DRM/v3d GPU%. |
| `GET /api/ws` | WebSocket stream pushing JSON `TelemetrySnapshot` frames every `interval_ms` while connected. |
| `GET /api/stream` | Server-Sent Events (`text/event-stream`) stream pushing `event: telemetry` JSON frames. |

### Quick Examples

```bash
# Check health & verify idle state
curl -s http://<pi-ip>:9100/api/health | jq

# Static system info
curl -s http://<pi-ip>:9100/api/system | jq

# One-off snapshot
curl -s http://<pi-ip>:9100/api/snapshot | jq

# Top 5 processes by memory
curl -s "http://<pi-ip>:9100/api/processes?sort=mem&limit=5" | jq

# Live 1s stream via SSE (stops sampling as soon as you press Ctrl+C)
curl -N http://<pi-ip>:9100/api/stream

# Live 1s stream via WebSocket (using websocat)
websocat ws://<pi-ip>:9100/api/ws
```

---

## Terminal UI Client (`scripts/rpi-tui.sh`)

A lightweight Bash TUI client is included in [`scripts/rpi-tui.sh`](scripts/rpi-tui.sh). It connects to `rpi-monitor` over an automatic temporary SSH tunnel (no extra firewall ports required) or a direct HTTP(S) URL, renders live CPU, memory, GPU, temperatures, storage, network, and top processes, and cleanly closes the stream on `Ctrl+C` so the Pi immediately returns to idle.

### Requirements

- **Local machine:** `bash` (4+), `curl`, `jq`, and `ssh` (unless using `--url`).
- **Raspberry Pi:** `rpi-monitor` running and listening on the configured port (default `9100`).

### Usage

Pass the SSH user and host via CLI flags, environment variables, or omit them on the first run to be prompted interactively — prompted values are automatically saved to `${XDG_CONFIG_HOME:-~/.config}/rpi-monitor/tui.env` (mode `600`) so subsequent runs connect without prompting (use `--reset-config` to clear):

```bash
# Interactive first run (prompts once and saves for future runs)
./scripts/rpi-tui.sh

# CLI flags (override saved config and env vars)
./scripts/rpi-tui.sh --user <user> --host <host>

# Environment variables (override saved config)
RPI_USER=<user> RPI_HOST=<host> ./scripts/rpi-tui.sh

# Direct URL without SSH tunnel (e.g. LAN port or reverse proxy)
./scripts/rpi-tui.sh --url http://<host>:9100

# Full options and requirements
./scripts/rpi-tui.sh --help
```

---

## Configuration

All options can be passed as CLI flags or environment variables:

| Flag | Environment Variable | Default | Description |
|---|---|---|---|
| `--bind` | `RPI_MONITOR_BIND` | `0.0.0.0:9100` | Listen address and port |
| `--interval-ms` | `RPI_MONITOR_INTERVAL_MS` | `1000` | Sampling interval while streaming (`100..=60000` ms) |
| `--process-interval-ms` | `RPI_MONITOR_PROCESS_INTERVAL_MS` | `3000` | Interval between `/proc` process table rescans (`100..=60000` ms) |
| `--top-processes` | `RPI_MONITOR_TOP_PROCESSES` | `15` | Max top processes included (`0` disables `/proc` scan) |
| `--enable-smartctl` | `RPI_MONITOR_ENABLE_SMARTCTL` | `false` | Optional `smartctl` fallback for SATA/USB drive temperatures (cached 30s) |
| — | `RUST_LOG` | `info` | Log level (`error`, `warn`, `info`, `debug`) |

### Storage & GPU Telemetry Notes

- **NVMe & SATA temperatures without root:** NVMe drives expose temperatures automatically via `/sys/block/*/device/hwmon`. For SATA drives, load the built-in kernel module `sudo modprobe drivetemp` so temperatures appear in `hwmon` without needing `smartctl` or root.
- **USB/SATA `smartctl` fallback:** Install `smartmontools` and pass `--enable-smartctl` (requires appropriate permissions to query SMART). Queries are cached for 30s per drive.
- **Raspberry Pi 4 / 5 GPU:** Reads `vcgencmd` (`measure_temp`, `measure_clock v3d`, `get_mem gpu`, `get_throttled`) and Linux DRM `v3d` `/sys/class/drm/card*/gpu_stats` + per-process `/proc/[pid]/fdinfo` `drm-engine-*` counters.

---

## Building & Deploying on Raspberry Pi

### Option A: Build directly on the Raspberry Pi

```bash
cargo build --release
./target/release/rpi-monitor
```

### Option B: Cross-compile from an x86_64 Linux PC for Pi 4/5 (`aarch64`)

```bash
rustup target add aarch64-unknown-linux-gnu
sudo apt install gcc-aarch64-linux-gnu

CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release --target aarch64-unknown-linux-gnu
```

Copy `target/aarch64-unknown-linux-gnu/release/rpi-monitor` to the Pi:

```bash
scp target/aarch64-unknown-linux-gnu/release/rpi-monitor pi@<pi-ip>:/tmp/
```

### Install as a `systemd` Service

On the Raspberry Pi:

```bash
sudo install -m 0755 /tmp/rpi-monitor /usr/local/bin/rpi-monitor
sudo install -m 0644 deploy/rpi-monitor.service /etc/systemd/system/rpi-monitor.service
sudo systemctl daemon-reload
sudo systemctl enable --now rpi-monitor
sudo systemctl status rpi-monitor
```

To customize settings, create `/etc/default/rpi-monitor`:

```ini
RPI_MONITOR_BIND=0.0.0.0:9100
RPI_MONITOR_INTERVAL_MS=1000
RPI_MONITOR_TOP_PROCESSES=15
```

Then restart: `sudo systemctl restart rpi-monitor`.
