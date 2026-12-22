# pifly🪰

> **`v1.0.0`** — Built for **Raspberry Pi 4 / 5** running **Raspberry Pi OS (Debian-based, 64-bit `aarch64`)**.

A lightweight, **on-demand** system telemetry service written in Rust for Raspberry Pi, paired with a zero-dependency Bash terminal dashboard. Absolutely vibecoded.

## How It Works: Zero Idle Overhead

- **0 clients connected → 0 background work.** No timers fire and no `/proc` or `/sys` files are read; `pifly` sleeps in `epoll`.
- **1+ streaming clients connected → 1 shared sampler.** The first WebSocket (`/api/ws`) or SSE (`/api/stream`) client starts a single collector loop (default: 1s) shared across all clients. As soon as the last client disconnects, sampling stops immediately.
- **On-demand REST.** `GET /api/snapshot` and `GET /api/processes` reuse the latest frame when streaming is active, or collect once on demand without starting a background loop.

---

## Quick Start

### 1. Build `pifly`

You need **Rust 1.85+** (`cargo`, for Rust edition 2024).

#### Option A: Build directly on the Raspberry Pi

```bash
git clone https://github.com/Swierczynskii/pifly.git
cd pifly
cargo build --release
```

Test it right away if you like (`./target/release/pifly`), then copy the binary and service file to your home directory for installation:

```bash
cp target/release/pifly ~/pifly
cp deploy/pifly.service ~/pifly.service
```

#### Option B: Cross-compile from an x86_64 Linux machine

Install the `aarch64` Rust target and cross-linker (Debian/Ubuntu example):

```bash
rustup target add aarch64-unknown-linux-gnu
sudo apt install gcc-aarch64-linux-gnu
```

Clone, build, and copy both the binary **and** `deploy/pifly.service` to your Pi's home directory:

```bash
git clone https://github.com/Swierczynskii/pifly.git
cd pifly
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release --target aarch64-unknown-linux-gnu

scp target/aarch64-unknown-linux-gnu/release/pifly <user>@<pi-host>:~/pifly
scp deploy/pifly.service <user>@<pi-host>:~/pifly.service
```

### 2. Install as a `systemd` Service (on the Pi)

From your home directory (`~`) on the Raspberry Pi:

```bash
sudo install -m 0755 ~/pifly /usr/local/bin/pifly
sudo install -m 0644 ~/pifly.service /etc/systemd/system/pifly.service
sudo systemctl daemon-reload
sudo systemctl enable --now pifly
```

Verify it is running and idle:

```bash
sudo systemctl status pifly
curl -s http://127.0.0.1:9100/api/health
```

### 3. Monitor from Your Machine (`scripts/rpi-tui.sh`)

Run the included TUI client on your laptop or desktop:

```bash
./scripts/rpi-tui.sh
```

On the first run it prompts for your Pi's SSH username and host, opens a temporary private SSH tunnel, and streams live metrics until you press `Ctrl+C` (at which point the Pi returns to idle).

---

## Terminal UI Client (`scripts/rpi-tui.sh`)

[`scripts/rpi-tui.sh`](scripts/rpi-tui.sh) connects over an automatic temporary SSH tunnel (using a private `0700` Unix domain socket by default, so no extra local or remote TCP ports are exposed) or directly to an HTTP(S) URL. It displays CPU, per-core usage, memory/swap, GPU, temperatures, storage I/O and filesystems, network throughput, and top processes.

### Requirements

- **Local machine:** `bash` (4+), `curl`, `jq` (1.6+), and `ssh` (unless using `--url`).
- **Raspberry Pi:** `pifly` running and listening on the configured port (default `9100`).

### Usage

Connection settings are resolved in order: **CLI flags > environment variables > saved config > interactive prompt**. Prompted values are saved as plain `KEY=VALUE` lines (not sourced as shell) to `${XDG_CONFIG_HOME:-~/.config}/pifly/tui.env` (`chmod 600`). Use `--reset-config` to clear saved settings.

```bash
# Interactive first run (prompts once and saves for future runs)
./scripts/rpi-tui.sh

# Explicit SSH flags (override saved config and env vars)
./scripts/rpi-tui.sh --user <user> --host <host>

# Environment variables (override saved config)
RPI_USER=<user> RPI_HOST=<host> ./scripts/rpi-tui.sh

# Single snapshot without live streaming
./scripts/rpi-tui.sh --once

# Direct URL without SSH tunnel (e.g. trusted LAN or authenticated reverse proxy)
./scripts/rpi-tui.sh --url https://<host>/monitor

# All options
./scripts/rpi-tui.sh --help
```

---

## HTTP & Streaming API

| Method & Path | Description |
|---|---|
| `GET /api/health` | Service status, version, `active_listeners`, `sampler_running`, and `interval_ms`. |
| `GET /api/system` | Static system info: hostname, OS/distro, kernel, arch, Pi board model, CPU model/cores, total RAM/swap, uptime. |
| `GET /api/snapshot` | One-off full telemetry snapshot (CPU, per-core CPU, load, freq, throttle flags, RAM/swap, temperatures, storage I/O & temps, filesystems, network I/O, GPU, top processes). |
| `GET /api/processes` | Top processes (`?sort=cpu\|mem\|gpu&limit=N`) with per-process CPU%, RSS memory, threads, and DRM/v3d GPU%. |
| `GET /api/ws` | WebSocket stream pushing JSON `TelemetrySnapshot` frames every `interval_ms` while connected. |
| `GET /api/stream` | Server-Sent Events (`text/event-stream`) stream pushing `event: telemetry` JSON frames. |

### Examples

Run on the Pi (or through an SSH tunnel / reverse proxy, since `pifly` binds to `127.0.0.1:9100` by default; `jq` is optional for pretty-printing):

```bash
# Check health & verify idle state
curl -s http://127.0.0.1:9100/api/health | jq

# Static system info
curl -s http://127.0.0.1:9100/api/system | jq

# One-off snapshot
curl -s http://127.0.0.1:9100/api/snapshot | jq

# Top 5 processes by memory
curl -s "http://127.0.0.1:9100/api/processes?sort=mem&limit=5" | jq

# Live 1s stream via SSE (stops sampling as soon as you press Ctrl+C)
curl -N http://127.0.0.1:9100/api/stream

# Live 1s stream via WebSocket (requires websocat)
websocat ws://127.0.0.1:9100/api/ws
```

---

## Configuration

Every setting can be passed as a CLI flag or an environment variable:

| Flag | Environment Variable | Default | Description |
|---|---|---|---|
| `--bind` | `PIFLY_BIND` | `127.0.0.1:9100` | Listen address and port (localhost-only by default) |
| `--interval-ms` | `PIFLY_INTERVAL_MS` | `1000` | Sampling interval while streaming (`100..=60000` ms) |
| `--process-interval-ms` | `PIFLY_PROCESS_INTERVAL_MS` | `3000` | Interval between `/proc` process table rescans (`100..=60000` ms) |
| `--top-processes` | `PIFLY_TOP_PROCESSES` | `15` | Max top processes included (`0` disables `/proc` scan) |
| `--max-listeners` | `PIFLY_MAX_LISTENERS` | `32` | Max concurrent streaming (`/api/ws`, `/api/stream`) clients (`1..=1024`) |
| `--cors-origin` | `PIFLY_CORS_ORIGIN` | *(none)* | Allowed cross-origin URL(s) (repeatable or comma-separated; `*` disables origin isolation and logs a warning) |
| `--allowed-host` | `PIFLY_ALLOWED_HOST` | *(none)* | Additional allowed `Host` header hostname or `host:port` for reverse-proxy setups (repeatable or comma-separated) |
| `--enable-smartctl` | `PIFLY_ENABLE_SMARTCTL` | `false` | Optional `smartctl` fallback for SATA/USB drive temperatures (cached 30s) |
| — | `RUST_LOG` | `info` | Log level (`error`, `warn`, `info`, `debug`) |

### Customizing the `systemd` Service

Create `/etc/default/pifly` on the Pi:

```ini
# Keep 127.0.0.1:9100 for SSH tunnel or reverse proxy access;
# change to 0.0.0.0:9100 only on a trusted LAN.
PIFLY_BIND=127.0.0.1:9100
PIFLY_INTERVAL_MS=1000
PIFLY_TOP_PROCESSES=15
```

Then restart:

```bash
sudo systemctl restart pifly
```

### Storage & GPU Telemetry Notes

- **NVMe & SATA temperatures without root:** NVMe drives expose temperatures automatically via `/sys/block/*/device/hwmon`. For SATA drives, load the built-in kernel module `sudo modprobe drivetemp` so temperatures appear in `hwmon` without needing `smartctl` or extra privileges.
- **USB/SATA `smartctl` fallback:** Install `smartmontools` and pass `--enable-smartctl` (requires raw-I/O permissions; see [Security](#security) for the `systemd` drop-in). Queries are cached for 30s per drive.
- **Raspberry Pi 4 / 5 GPU:** Reads `vcgencmd` (`measure_temp`, `measure_clock v3d`, `get_mem gpu`, `get_throttled`) and Linux DRM `v3d` `/sys/class/drm/card*/gpu_stats` plus per-process `/proc/[pid]/fdinfo` `drm-engine-*` counters.

---

## Security

- **Localhost-only by default:** `pifly` serves unauthenticated HTTP on `127.0.0.1:9100`. For remote access, use `scripts/rpi-tui.sh` over SSH or put `pifly` behind an authenticated HTTPS reverse proxy or VPN.
- **Host & Origin validation:** Every request checks the `Host` header against loopback names (`localhost`, `127.0.0.1`, `[::1]`), the configured `--bind` IP, and any `--allowed-host` entries to block DNS rebinding. Data and streaming endpoints (`/api/ws`, `/api/stream`, `/api/snapshot`, `/api/processes`) also reject cross-site `Origin` headers unless they match the request `Host` or `--cors-origin`.
- **CORS:** Disabled by default unless `--cors-origin` / `PIFLY_CORS_ORIGIN` is explicitly set. Using `*` logs a startup warning because it disables browser origin isolation.
- **Hardened `systemd` sandbox:** [`deploy/pifly.service`](deploy/pifly.service) runs under `DynamicUser=yes` with no capabilities, restricted syscalls, read-only filesystem, `MemoryMax=64M`, and `DevicePolicy=closed` (allowing only `/dev/vchiq rw` via the `video` group for `vcgencmd`).
- **Using `--enable-smartctl` under `systemd`:** Prefer `sudo modprobe drivetemp` when possible. If you need `smartctl`, add a drop-in (`sudo systemctl edit pifly`) granting raw-I/O access only to the target block device(s):

```ini
[Service]
Environment=PIFLY_ENABLE_SMARTCTL=true
SupplementaryGroups=video disk
CapabilityBoundingSet=CAP_SYS_RAWIO
AmbientCapabilities=CAP_SYS_RAWIO
DeviceAllow=/dev/sda r
```

---

## Logs & Uninstall

View live service logs on the Pi:

```bash
journalctl -u pifly -f
```

Remove `pifly` from the Pi:

```bash
sudo systemctl disable --now pifly
sudo rm -f /etc/systemd/system/pifly.service /usr/local/bin/pifly /etc/default/pifly
sudo systemctl daemon-reload
```

---

## License

MIT — see [`LICENSE`](LICENSE).
