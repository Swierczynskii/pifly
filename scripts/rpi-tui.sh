#!/usr/bin/env bash
set -euo pipefail

# -----------------------------------------------------------------------------
# rpi-tui.sh — Lightweight terminal UI client for rpi-monitor.
# Connects via an automatic temporary SSH tunnel (or direct URL) and renders
# live telemetry from /api/stream. Closes cleanly on Ctrl+C so rpi-monitor
# immediately returns to idle.
# -----------------------------------------------------------------------------

CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/rpi-monitor"
CONFIG_FILE="${CONFIG_DIR}/tui.env"

ENV_RPI_USER="${RPI_USER:-}"
ENV_RPI_HOST="${RPI_HOST:-}"
ENV_RPI_PORT="${RPI_PORT:-}"
ENV_RPI_LOCAL_PORT="${RPI_LOCAL_PORT:-}"
ENV_RPI_URL="${RPI_URL:-}"

RPI_USER=""
RPI_HOST=""
RPI_PORT="9100"
RPI_LOCAL_PORT=""
RPI_URL=""
ONCE=0
RESET_CONFIG=0

usage() {
  cat <<'EOF'
rpi-tui.sh - Terminal UI client for rpi-monitor

Usage:
  rpi-tui.sh [OPTIONS]

Connection options (priority: CLI flags > env vars > saved config):
  -u, --user <USER>         SSH username on the Raspberry Pi (env: RPI_USER)
  -H, --host <HOST>         SSH hostname or IP of the Raspberry Pi (env: RPI_HOST)
  -p, --port <PORT>         Remote rpi-monitor port [default: 9100] (env: RPI_PORT)
      --local-port <PORT>   Local port for the temporary SSH tunnel [default: auto]
                            (env: RPI_LOCAL_PORT)
      --url <URL>           Connect directly to an HTTP(S) base URL without SSH
                            (e.g. http://<host>:9100 or https://<host>/monitor)
                            (env: RPI_URL)
      --once                Fetch a single snapshot, render once, and exit
      --reset-config        Remove saved SSH user/host config and re-prompt
  -h, --help                Show this help message and exit

Interactive fallback & saved config:
  If neither --url nor both --user and --host (via CLI, env, or saved config)
  are set, the script prompts interactively for SSH user and host and saves
  them to ${XDG_CONFIG_HOME:-~/.config}/rpi-monitor/tui.env (mode 600) for
  future runs.

Requirements:
  Local machine:
    - bash (4+)
    - curl
    - jq
    - ssh (with key-based or password auth to the Raspberry Pi, unless --url is used)
  Raspberry Pi:
    - rpi-monitor service running and listening on the configured port (default 9100)

Examples:
  rpi-tui.sh
  rpi-tui.sh --user <user> --host <host>
  RPI_USER=<user> RPI_HOST=<host> rpi-tui.sh
  rpi-tui.sh --url http://<host>:9100
EOF
}

CLI_USER=""
CLI_HOST=""
CLI_PORT=""
CLI_LOCAL_PORT=""
CLI_URL=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    -u|--user)
      [[ $# -ge 2 ]] || { echo "Error: $1 requires an argument" >&2; exit 1; }
      CLI_USER="$2"; shift 2 ;;
    -H|--host)
      [[ $# -ge 2 ]] || { echo "Error: $1 requires an argument" >&2; exit 1; }
      CLI_HOST="$2"; shift 2 ;;
    -p|--port)
      [[ $# -ge 2 ]] || { echo "Error: $1 requires an argument" >&2; exit 1; }
      CLI_PORT="$2"; shift 2 ;;
    --local-port)
      [[ $# -ge 2 ]] || { echo "Error: $1 requires an argument" >&2; exit 1; }
      CLI_LOCAL_PORT="$2"; shift 2 ;;
    --url)
      [[ $# -ge 2 ]] || { echo "Error: $1 requires an argument" >&2; exit 1; }
      CLI_URL="$2"; shift 2 ;;
    --once)
      ONCE=1; shift ;;
    --reset-config)
      RESET_CONFIG=1; shift ;;
    -h|--help)
      usage; exit 0 ;;
    *)
      echo "Unknown option: $1" >&2
      echo "Run with --help for usage." >&2
      exit 1 ;;
  esac
done

if (( RESET_CONFIG )); then
  rm -f "$CONFIG_FILE"
fi

# 1) Load saved config if present.
if [[ -f "$CONFIG_FILE" ]]; then
  # shellcheck disable=SC1090
  source "$CONFIG_FILE"
fi

# 2) Apply environment variable overrides.
[[ -n "$ENV_RPI_USER" ]] && RPI_USER="$ENV_RPI_USER"
[[ -n "$ENV_RPI_HOST" ]] && RPI_HOST="$ENV_RPI_HOST"
[[ -n "$ENV_RPI_PORT" ]] && RPI_PORT="$ENV_RPI_PORT"
[[ -n "$ENV_RPI_LOCAL_PORT" ]] && RPI_LOCAL_PORT="$ENV_RPI_LOCAL_PORT"
[[ -n "$ENV_RPI_URL" ]] && RPI_URL="$ENV_RPI_URL"

# 3) Apply CLI flag overrides.
[[ -n "$CLI_USER" ]] && RPI_USER="$CLI_USER"
[[ -n "$CLI_HOST" ]] && RPI_HOST="$CLI_HOST"
[[ -n "$CLI_PORT" ]] && RPI_PORT="$CLI_PORT"
[[ -n "$CLI_LOCAL_PORT" ]] && RPI_LOCAL_PORT="$CLI_LOCAL_PORT"
[[ -n "$CLI_URL" ]] && RPI_URL="$CLI_URL"

have() { command -v "$1" >/dev/null 2>&1; }

check_deps() {
  local missing=()
  have curl || missing+=("curl")
  have jq || missing+=("jq")
  if [[ -z "$RPI_URL" ]]; then
    have ssh || missing+=("ssh")
  fi
  if (( ${#missing[@]} > 0 )); then
    echo "Error: missing required tool(s): ${missing[*]}" >&2
    echo "Run with --help to see requirements." >&2
    exit 1
  fi
}

check_deps

save_config() {
  mkdir -p "$CONFIG_DIR"
  umask 077
  {
    printf 'RPI_USER=%q\n' "$RPI_USER"
    printf 'RPI_HOST=%q\n' "$RPI_HOST"
    printf 'RPI_PORT=%q\n' "$RPI_PORT"
  } > "$CONFIG_FILE"
  chmod 600 "$CONFIG_FILE"
  echo "Saved connection settings to ${CONFIG_FILE}" >&2
}

# Prompt for user/host if not using direct URL and values are missing.
PROMPTED=0
if [[ -z "$RPI_URL" ]]; then
  if [[ -z "$RPI_USER" && -t 0 ]]; then
    read -r -p "Raspberry Pi SSH user: " RPI_USER
    PROMPTED=1
  fi
  if [[ -z "$RPI_HOST" && -t 0 ]]; then
    read -r -p "Raspberry Pi host / IP: " RPI_HOST
    PROMPTED=1
  fi
  if [[ -z "$RPI_USER" || -z "$RPI_HOST" ]]; then
    echo "Error: SSH user and host are required (or pass --url)." >&2
    echo "Run with --help for usage." >&2
    exit 1
  fi
  if (( PROMPTED )); then
    save_config
  fi
fi

TUNNEL_PID=""
ALT_SCREEN=0

cleanup() {
  if (( ALT_SCREEN )); then
    printf '\033[?25h\033[?1049l'
    ALT_SCREEN=0
  fi
  if [[ -n "$TUNNEL_PID" ]]; then
    kill "$TUNNEL_PID" 2>/dev/null || true
    wait "$TUNNEL_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

pick_local_port() {
  if [[ -n "$RPI_LOCAL_PORT" ]]; then
    printf '%s' "$RPI_LOCAL_PORT"
    return
  fi
  # Pick a random high port in 19100..29100
  printf '%s' "$(( 19100 + RANDOM % 10000 ))"
}

if [[ -n "$RPI_URL" ]]; then
  BASE_URL="${RPI_URL%/}"
else
  LOCAL_PORT="$(pick_local_port)"
  BASE_URL="http://127.0.0.1:${LOCAL_PORT}"

  ssh -N \
    -o ExitOnForwardFailure=yes \
    -o ServerAliveInterval=15 \
    -o ServerAliveCountMax=3 \
    -L "127.0.0.1:${LOCAL_PORT}:127.0.0.1:${RPI_PORT}" \
    "${RPI_USER}@${RPI_HOST}" &
  TUNNEL_PID=$!

  # Wait briefly for the tunnel & remote service to answer /api/health.
  READY=0
  for _ in $(seq 1 40); do
    if ! kill -0 "$TUNNEL_PID" 2>/dev/null; then
      echo "Error: SSH tunnel to ${RPI_USER}@${RPI_HOST} exited unexpectedly." >&2
      exit 1
    fi
    if curl -fsS --max-time 1 "${BASE_URL}/api/health" >/dev/null 2>&1; then
      READY=1
      break
    fi
    sleep 0.15
  done

  if (( ! READY )); then
    echo "Error: could not reach rpi-monitor via ${RPI_USER}@${RPI_HOST}:${RPI_PORT}." >&2
    echo "Make sure rpi-monitor is running on the Raspberry Pi." >&2
    exit 1
  fi
fi

SYSTEM_JSON="$(curl -fsS --max-time 5 "${BASE_URL}/api/system")"

# Single jq program that renders a full ANSI TUI frame from (system, snapshot).
read -r -d '' JQ_RENDER <<'JQ' || true
def c_reset: "\u001b[0m";
def c_bold:  "\u001b[1m";
def c_dim:   "\u001b[2m";
def c_cyan:  "\u001b[1;36m";
def c_blue:  "\u001b[1;34m";
def c_green: "\u001b[1;32m";
def c_yellow:"\u001b[1;33m";
def c_red:   "\u001b[1;31m";

def pct_color($p):
  if $p >= 85 then c_red
  elif $p >= 60 then c_yellow
  else c_green end;

def temp_color($t):
  if $t >= 75 then c_red
  elif $t >= 60 then c_yellow
  else c_green end;

def rpad($w):
  tostring | if length >= $w then .[:$w] else . + (" " * ($w - length)) end;

def lpad($w):
  tostring | if length >= $w then .[:$w] else (" " * ($w - length)) + . end;

def round1: ((. * 10 | round) / 10);

def fmt1:
  ((. * 10 | round) / 10 | tostring) | if contains(".") then . else . + ".0" end;

def bar($pct; $width):
  (($pct | if . < 0 then 0 elif . > 100 then 100 else . end) * $width / 100 | round) as $filled |
  pct_color($pct) + ("█" * $filled) + c_dim + ("░" * ($width - $filled)) + c_reset;

def fmt_bytes:
  if . >= 1073741824 then ((. / 1073741824) | round1 | tostring) + " GiB"
  elif . >= 1048576 then ((. / 1048576) | round1 | tostring) + " MiB"
  elif . >= 1024 then ((. / 1024) | round1 | tostring) + " KiB"
  else (round | tostring) + " B" end;

def fmt_rate:
  if . >= 1048576 then ((. / 1048576) | round1 | tostring) + " MB/s"
  elif . >= 1024 then ((. / 1024) | round1 | tostring) + " KB/s"
  else (round | tostring) + " B/s" end;

def fmt_uptime:
  floor as $s |
  ($s / 86400 | floor) as $d |
  (($s % 86400) / 3600 | floor) as $h |
  (($s % 3600) / 60 | floor) as $m |
  ($s % 60) as $sec |
  (if $d > 0 then "\($d)d " else "" end) + "\($h)h \($m)m \($sec)s";

. as $snap |
$sys as $s |

# Header
(
  c_cyan + "=== " + ($s.board_model // $s.hostname // "Raspberry Pi") + " ===" + c_reset + "\n" +
  c_dim + "Host: " + c_reset + ($s.hostname // "?") +
  c_dim + "  OS: " + c_reset + ($s.os_name // "?") +
  c_dim + "  Kernel: " + c_reset + ($s.kernel_version // "?") + " (" + ($s.arch // "?") + ")\n" +
  c_dim + "Uptime: " + c_reset + ($snap.uptime_seconds | fmt_uptime) +
  c_dim + "  Load: " + c_reset +
    "\($snap.cpu.load_avg_1m | round1) / \($snap.cpu.load_avg_5m | round1) / \($snap.cpu.load_avg_15m | round1)" +
  (if $snap.cpu.frequency_mhz != null then
    c_dim + "  CPU Freq: " + c_reset + "\($snap.cpu.frequency_mhz | round) MHz"
   else "" end) +
  (if $snap.cpu.throttled_flags != null then
    c_dim + "  Throttled: " +
    (if $snap.cpu.throttled_flags == 0 then c_green + "OK (0x0)"
     else c_red + "0x\($snap.cpu.throttled_flags)" end) + c_reset
   else "" end) + "\n"
),

# CPU
(
  ($snap.cpu.breakdown // {}) as $bd |
  "\n" + c_blue + "CPU" + c_reset +
  (if ($bd | length) > 0 then
    "  " + c_dim + "%Cpu(s): " + c_reset +
    "\(($bd.user_percent // 0) | fmt1) us, " +
    "\(($bd.system_percent // 0) | fmt1) sy, " +
    "\(($bd.nice_percent // 0) | fmt1) ni, " +
    "\(($bd.idle_percent // 0) | fmt1) id, " +
    "\(($bd.iowait_percent // 0) | fmt1) wa, " +
    "\(($bd.irq_percent // 0) | fmt1) hi, " +
    "\(($bd.softirq_percent // 0) | fmt1) si, " +
    "\(($bd.steal_percent // 0) | fmt1) st"
   else "" end) + "\n" +
  "  Total  [" + bar($snap.cpu.total_usage_percent; 24) + "] " +
    (($snap.cpu.total_usage_percent | fmt1) + "%" | lpad(6)) + "\n" +
  (
    $snap.cpu.per_core_usage_percent
    | to_entries
    | map(
        "  Core " + (.key | tostring) + " [" + bar(.value; 24) + "] " +
        ((.value | fmt1) + "%" | lpad(6))
      )
    | join("\n")
  )
),

# Memory
(
  ($snap.memory.total_bytes | if . > 0 then . else 1 end) as $mtot |
  ($snap.memory.used_bytes * 100 / $mtot) as $mpct |
  ($snap.memory.swap_total_bytes) as $stot |
  (if $stot > 0 then ($snap.memory.swap_used_bytes * 100 / $stot) else 0 end) as $spct |
  "\n" + c_blue + "Memory" + c_reset + "\n" +
  "  RAM    [" + bar($mpct; 24) + "] " +
    (($mpct | round1 | tostring) + "%" | lpad(6)) + "  " +
    ($snap.memory.used_bytes | fmt_bytes) + " / " + ($snap.memory.total_bytes | fmt_bytes) +
    c_dim + " (cached " + ($snap.memory.cached_bytes | fmt_bytes) + ")" + c_reset + "\n" +
  "  Swap   [" + bar($spct; 24) + "] " +
    (($spct | round1 | tostring) + "%" | lpad(6)) + "  " +
    ($snap.memory.swap_used_bytes | fmt_bytes) + " / " + ($snap.memory.swap_total_bytes | fmt_bytes)
),

# GPU & Temperatures
(
  "\n" + c_blue + "GPU & Temperatures" + c_reset + "\n" +
  (if $snap.gpu != null then
    "  GPU    " + ($snap.gpu.model // "GPU") +
    (if $snap.gpu.temperature_celsius != null then
      "  " + temp_color($snap.gpu.temperature_celsius) + "\($snap.gpu.temperature_celsius | round1)°C" + c_reset
     else "" end) +
    (if $snap.gpu.clock_mhz != null then
      "  \($snap.gpu.clock_mhz | round) MHz"
     else "" end) +
    (if $snap.gpu.memory_total_bytes != null then
      "  VRAM " + ($snap.gpu.memory_total_bytes | fmt_bytes)
     else "" end) +
    (if $snap.gpu.utilization_percent != null then
      "  Util \($snap.gpu.utilization_percent | round1)%"
     else "" end) + "\n"
   else "" end) +
  (
    $snap.temperatures
    | unique_by(.label)
    | map(
        "  Temp   " + (.label | rpad(24)) + " " +
        temp_color(.celsius) + "\(.celsius | round1)°C" + c_reset +
        c_dim + " (" + .source + ")" + c_reset
      )
    | join("\n")
  )
),

# Storage & Filesystems
(
  "\n" + c_blue + "Storage & Filesystems" + c_reset + "\n" +
  (
    $snap.storage
    | map(
        "  Disk   " + (.name | rpad(10)) +
        ((.model // "-") | rpad(16)) +
        " R:" + (.read_bytes_per_sec | fmt_rate | lpad(10)) +
        "  W:" + (.write_bytes_per_sec | fmt_rate | lpad(10)) +
        (if .temperature_celsius != null then
          "  " + temp_color(.temperature_celsius) + "\(.temperature_celsius | round1)°C" + c_reset
         else "" end)
      )
    | join("\n")
  ) +
  (if ($snap.storage | length) > 0 and ($snap.filesystems | length) > 0 then "\n" else "" end) +
  (
    $snap.filesystems
    | map(
        (.total_bytes | if . > 0 then . else 1 end) as $ftot |
        (.used_bytes * 100 / $ftot) as $fpct |
        "  FS     " + (.mount_point | rpad(18)) +
        "[" + bar($fpct; 14) + "] " +
        (($fpct | round1 | tostring) + "%" | lpad(6)) + "  " +
        (.used_bytes | fmt_bytes) + " / " + (.total_bytes | fmt_bytes)
      )
    | join("\n")
  )
),

# Network
(
  "\n" + c_blue + "Network" + c_reset + "\n" +
  (
    $snap.network
    | map(
        "  " + (.interface | rpad(10)) +
        " RX:" + (.rx_bytes_per_sec | fmt_rate | lpad(10)) +
        "  TX:" + (.tx_bytes_per_sec | fmt_rate | lpad(10)) +
        c_dim + "  (total RX " + (.rx_total_bytes | fmt_bytes) +
        " / TX " + (.tx_total_bytes | fmt_bytes) + ")" + c_reset
      )
    | join("\n")
  )
),

# Processes
(
  "\n" + c_blue + "Top Processes" + c_reset + "\n" +
  c_dim +
  "  " + ("PID" | lpad(7)) + "  " + ("NAME" | rpad(20)) + " " +
  ("ST" | rpad(3)) + ("CPU%" | lpad(7)) + ("GPU%" | lpad(7)) +
  ("RSS" | lpad(11)) + ("THR" | lpad(5)) + c_reset + "\n" +
  (
    $snap.processes[:12]
    | map(
        "  " + (.pid | lpad(7)) + "  " + (.name | rpad(20)) + " " +
        (.state | rpad(3)) +
        ((.cpu_percent | fmt1) | lpad(7)) +
        ((if .gpu_percent != null then (.gpu_percent | fmt1) else "-" end) | lpad(7)) +
        (.memory_rss_bytes | fmt_bytes | lpad(11)) +
        (.threads | lpad(5))
      )
    | join("\n")
  )
),

"\n" + c_dim + "Press Ctrl+C to quit (rpi-monitor returns to idle automatically)." + c_reset
JQ

render_snapshot() {
  local json="$1"
  local frame
  frame="$(printf '%s' "$json" | jq -r --argjson sys "$SYSTEM_JSON" "$JQ_RENDER")"
  if (( ONCE )); then
    printf '%s\n' "$frame"
  else
    printf '\033[H%s\033[J' "$frame"
  fi
}

if (( ONCE )); then
  SNAP_JSON="$(curl -fsS --max-time 5 "${BASE_URL}/api/snapshot")"
  render_snapshot "$SNAP_JSON"
  exit 0
fi

if [[ -t 1 ]]; then
  printf '\033[?1049h\033[?25l\033[2J'
  ALT_SCREEN=1
fi

curl -fsSN "${BASE_URL}/api/stream" | while IFS= read -r line; do
  if [[ "$line" == data:* ]]; then
    payload="${line#data:}"
    payload="${payload# }"
    [[ -n "$payload" ]] && render_snapshot "$payload"
  fi
done
