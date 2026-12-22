# pifly🪰

> **Status: Early-stage development (`v0.0.3`)** — APIs and payload fields may still change.
> Currently supports **Raspberry Pi OS (Debian-based, 64-bit `aarch64`) only**.

A lightweight, **on-demand** system telemetry service written in Rust for **Raspberry Pi 4 / 5** running **Raspberry Pi OS (Debian-based)**. Absolutely vibecoded.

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

Run on the Raspberry Pi (or through an SSH tunnel / reverse proxy, since `pifly` binds to `127.0.0.1:9100` by default):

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

# Live 1s stream via WebSocket (using websocat)
websocat ws://127.0.0.1:9100/api/ws
```

---

## Terminal UI Client (`scripts/rpi-tui.sh`)

A lightweight Bash TUI client is included in [`scripts/rpi-tui.sh`](scripts/rpi-tui.sh). It connects to `pifly` over an automatic temporary SSH tunnel (using a private `0700` Unix domain socket by default, so no local TCP port or extra firewall ports are exposed) or a direct HTTP(S) URL, renders live CPU, memory, GPU, temperatures, storage, network, and top processes, and cleanly closes the stream on `Ctrl+C` so the Pi immediately returns to idle.

### Requirements

- **Local machine:** `bash` (4+), `curl`, `jq` (1.6+), and `ssh` (unless using `--url`).
- **Raspberry Pi:** `pifly` running and listening on the configured port (default `9100`).

### Usage

Pass the SSH user and host via CLI flags, environment variables, or omit them on the first run to be prompted interactively — prompted values are automatically saved as a plain `KEY=VALUE` file (not executed as shell) to `${XDG_CONFIG_HOME:-~/.config}/pifly/tui.env` (mode `600`) so subsequent runs connect without prompting (use `--reset-config` to clear):

```bash
# Interactive first run (prompts once and saves for future runs)
./scripts/rpi-tui.sh

# CLI flags (override saved config and env vars)
./scripts/rpi-tui.sh --user <user> --host <host>

# Environment variables (override saved config)
RPI_USER=<user> RPI_HOST=<host> ./scripts/rpi-tui.sh

# Direct URL without SSH tunnel (e.g. trusted LAN or authenticated reverse proxy)
./scripts/rpi-tui.sh --url https://<host>/monitor

# Full options and requirements
./scripts/rpi-tui.sh --help
```

---

## Configuration

All options can be passed as CLI flags or environment variables:

| Flag | Environment Variable | Default | Description |
|---|---|---|---|
| `--bind` | `PIFLY_BIND` | `127.0.0.1:9100` | Listen address and port (localhost-only by default) |
| `--interval-ms` | `PIFLY_INTERVAL_MS` | `1000` | Sampling interval while streaming (`100..=60000` ms) |
| `--process-interval-ms` | `PIFLY_PROCESS_INTERVAL_MS` | `3000` | Interval between `/proc` process table rescans (`100..=60000` ms) |
| `--top-processes` | `PIFLY_TOP_PROCESSES` | `15` | Max top processes included (`0` disables `/proc` scan) |
| `--max-listeners` | `PIFLY_MAX_LISTENERS` | `32` | Max concurrent streaming (`/api/ws`, `/api/stream`) clients (`1..=1024`) |
| `--cors-origin` | `PIFLY_CORS_ORIGIN` | *(none)* | Allowed cross-origin URL(s) (repeatable or comma-separated; disabled unless explicitly allowlisted; `*` disables origin isolation and logs a warning) |
| `--allowed-host` | `PIFLY_ALLOWED_HOST` | *(none)* | Additional allowed `Host` header hostname or `host:port` for reverse-proxy setups (repeatable or comma-separated) |
| `--enable-smartctl` | `PIFLY_ENABLE_SMARTCTL` | `false` | Optional `smartctl` fallback for SATA/USB drive temperatures (cached 30s) |
| — | `RUST_LOG` | `info` | Log level (`error`, `warn`, `info`, `debug`) |

### Storage & GPU Telemetry Notes

- **NVMe & SATA temperatures without root:** NVMe drives expose temperatures automatically via `/sys/block/*/device/hwmon`. For SATA drives, load the built-in kernel module `sudo modprobe drivetemp` so temperatures appear in `hwmon` without needing `smartctl` or root.
- **USB/SATA `smartctl` fallback:** Install `smartmontools` and pass `--enable-smartctl` (requires appropriate permissions to query SMART; see [Security](#security) for systemd drop-in details). Queries are cached for 30s per drive.
- **Raspberry Pi 4 / 5 GPU:** Reads `vcgencmd` (`measure_temp`, `measure_clock v3d`, `get_mem gpu`, `get_throttled`) and Linux DRM `v3d` `/sys/class/drm/card*/gpu_stats` + per-process `/proc/[pid]/fdinfo` `drm-engine-*` counters.

---

## Security

- **Localhost-only by default:** `pifly` serves unauthenticated HTTP and binds to `127.0.0.1:9100` by default. For remote monitoring, prefer `scripts/rpi-tui.sh` over SSH or put `pifly` behind an authenticated HTTPS reverse proxy or VPN rather than exposing it directly on the network.
- **Host & Origin validation:** Every request validates the `Host` header against loopback names (`localhost`, `127.0.0.1`, `[::1]`), the configured `--bind` IP, and optional `--allowed-host` entries, blocking DNS rebinding. Streaming and data endpoints (`/api/ws`, `/api/stream`, `/api/snapshot`, `/api/processes`) also reject cross-site `Origin` headers unless they match the request `Host` or `--cors-origin`.
- **CORS:** Cross-origin CORS headers are disabled by default unless `--cors-origin` / `PIFLY_CORS_ORIGIN` is explicitly configured (repeatable or comma-separated). Using `*` logs a startup warning because it disables browser origin isolation.
- **Tight `systemd` sandboxing:** `deploy/pifly.service` runs under `DynamicUser=yes` with no capabilities, restricted syscalls, and `DevicePolicy=closed` (allowing only `/dev/vchiq rw` via the `video` group for `vcgencmd`).
- **Using `--enable-smartctl` under `systemd`:** Prefer loading the kernel `drivetemp` module (`sudo modprobe drivetemp`) so drive temperatures are exposed via `hwmon` without extra privileges. If you still need `--enable-smartctl`, add a `systemd` drop-in (`sudo systemctl edit pifly`) granting the required raw-I/O access for the target block device(s):

```ini
[Service]
Environment=PIFLY_ENABLE_SMARTCTL=true
SupplementaryGroups=video disk
CapabilityBoundingSet=CAP_SYS_RAWIO
AmbientCapabilities=CAP_SYS_RAWIO
DeviceAllow=/dev/sda r
```

---

## Building & Deploying on Raspberry Pi

### Prerequisites

- **Rust 1.85+** with Cargo (required for Rust edition 2024).

### Option A: Build directly on the Raspberry Pi

```bash
cargo build --release
```

Run the binary directly to test it:

```bash
./target/release/pifly
```

Then copy the binary and service file to your home directory:

```bash
cp target/release/pifly ~/pifly
cp deploy/pifly.service ~/pifly.service
```

### Option B: Cross-compile from an x86_64 Linux PC for Pi 4/5 (`aarch64`)

```bash
rustup target add aarch64-unknown-linux-gnu
sudo apt install gcc-aarch64-linux-gnu

CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
  cargo build --release --target aarch64-unknown-linux-gnu
```

Copy the binary **and** the service file to your user home directory on the Pi (avoid world-writable `/tmp`). The service file is not part of the binary, so it must be copied explicitly:

```bash
scp target/aarch64-unknown-linux-gnu/release/pifly pi@<pi-ip>:~/pifly
scp deploy/pifly.service pi@<pi-ip>:~/pifly.service
```

### Install as a `systemd` Service

On the Raspberry Pi, from your home directory (`~`):

```bash
sudo install -m 0755 ~/pifly /usr/local/bin/pifly
sudo install -m 0644 ~/pifly.service /etc/systemd/system/pifly.service
sudo systemctl daemon-reload
sudo systemctl enable --now pifly
sudo systemctl status pifly
```

To customize settings, create `/etc/default/pifly`:

```ini
# Keep 127.0.0.1:9100 for SSH tunnel / reverse proxy access;
# change to 0.0.0.0:9100 only on a trusted LAN.
PIFLY_BIND=127.0.0.1:9100
PIFLY_INTERVAL_MS=1000
PIFLY_TOP_PROCESSES=15
```

Then restart: `sudo systemctl restart pifly`.
