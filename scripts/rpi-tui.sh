#!/usr/bin/env bash
set -euo pipefail
umask 077

CONFIG_BASE="${XDG_CONFIG_HOME:-}"
if [[ -z "$CONFIG_BASE" || "$CONFIG_BASE" != /* ]]; then
  CONFIG_BASE="${HOME:-}"
  [[ "$CONFIG_BASE" == /* ]] || {
    echo "Error: HOME must be set to an absolute path" >&2
    exit 1
  }
  CONFIG_BASE="${CONFIG_BASE%/}/.config"
else
  CONFIG_BASE="${CONFIG_BASE%/}"
fi
CONFIG_DIR="${CONFIG_BASE}/pifly"
CONFIG_FILE="${CONFIG_DIR}/tui.env"

RPI_USER="${RPI_USER:-}"
RPI_HOST="${RPI_HOST:-}"
RPI_PORT="${RPI_PORT:-}"
RPI_LOCAL_PORT="${RPI_LOCAL_PORT:-}"
RPI_URL="${RPI_URL:-}"
ONCE=0
RESET_CONFIG=0
CLI_USER_SET=0
CLI_HOST_SET=0
CLI_URL_SET=0

die() {
  echo "Error: $*" >&2
  exit 1
}

need_arg() {
  [[ $# -ge 2 ]] || die "$1 requires an argument"
  [[ -n "$2" ]] || die "$1 requires a non-empty argument"
}

have() {
  command -v "$1" >/dev/null 2>&1
}

usage() {
  cat <<'EOF'
rpi-tui.sh - Terminal UI client for pifly

Usage:
  rpi-tui.sh [OPTIONS]

Connection options (priority: CLI flags > env vars > saved config):
  -u, --user <USER>         SSH username on the Raspberry Pi (env: RPI_USER)
  -H, --host <HOST>         SSH hostname or IP of the Raspberry Pi (env: RPI_HOST)
  -p, --port <PORT>         Remote pifly port [default: 9100] (env: RPI_PORT)
      --local-port <PORT>   Local TCP port for the SSH tunnel
                            [default: private Unix domain socket]
                            (env: RPI_LOCAL_PORT)
      --url <URL>           Connect directly to an HTTP(S) base URL without SSH
                            (e.g. http://<host>:9100 or https://<host>/monitor;
                            query strings and fragments are not supported)
                            (env: RPI_URL)
      --once                Fetch a single snapshot, render once, and exit
      --reset-config        Remove saved SSH user/host config and re-prompt
  -h, --help                Show this help message and exit

Interactive fallback & saved config:
  If neither --url nor both --user and --host (via CLI, env, or saved config)
  are set, the script prompts interactively for SSH user and host and saves
  them as plain KEY=VALUE lines to ${XDG_CONFIG_HOME:-~/.config}/pifly/tui.env
  (mode 600) for future runs.
  Explicit --user/--host (or RPI_USER/RPI_HOST) take precedence over a saved
  RPI_URL in the config file.

Requirements:
  Local machine:
    - bash (4+)
    - curl
    - jq (1.6+)
    - ssh (with key-based or password auth to the Raspberry Pi, unless --url is used)
  Raspberry Pi:
    - pifly service running and listening on the configured port (default 9100)

Examples:
  rpi-tui.sh
  rpi-tui.sh --user <user> --host <host>
  RPI_USER=<user> RPI_HOST=<host> rpi-tui.sh
  rpi-tui.sh --url http://<host>:9100
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -u|--user)      need_arg "$@"; RPI_USER="$2"; CLI_USER_SET=1; shift 2 ;;
    -H|--host)      need_arg "$@"; RPI_HOST="$2"; CLI_HOST_SET=1; shift 2 ;;
    -p|--port)      need_arg "$@"; RPI_PORT="$2"; shift 2 ;;
    --local-port)   need_arg "$@"; RPI_LOCAL_PORT="$2"; shift 2 ;;
    --url)          need_arg "$@"; RPI_URL="$2"; CLI_URL_SET=1; shift 2 ;;
    --once)         ONCE=1; shift ;;
    --reset-config) RESET_CONFIG=1; shift ;;
    -h|--help)      usage; exit 0 ;;
    *)              die "unknown option: $1 (run with --help for usage)" ;;
  esac
done

if (( (CLI_USER_SET || CLI_HOST_SET) && ! CLI_URL_SET )); then
  RPI_URL=""
fi

EXPLICIT_SSH=0
if [[ -n "$RPI_USER" || -n "$RPI_HOST" ]]; then
  EXPLICIT_SSH=1
fi

load_config() {
  [[ ! -L "$CONFIG_DIR" ]] || die "refusing symlink config directory: ${CONFIG_DIR}"
  [[ ! -L "$CONFIG_FILE" ]] || die "refusing symlink config file: ${CONFIG_FILE}"
  [[ -f "$CONFIG_FILE" ]] || return 0
  [[ -O "$CONFIG_DIR" ]] || die "refusing config directory not owned by current user: ${CONFIG_DIR}"
  [[ -O "$CONFIG_FILE" ]] || die "refusing config file not owned by current user: ${CONFIG_FILE}"

  local line key val
  while IFS= read -r line || [[ -n "$line" ]]; do
    line="${line%$'\r'}"
    [[ -z "$line" || "$line" == \#* || "$line" != *=* ]] && continue
    key="${line%%=*}"
    val="${line#*=}"
    if [[ ${#val} -ge 2 ]]; then
      if [[ "${val:0:1}" == "'" && "${val: -1}" == "'" ]]; then
        val="${val:1:${#val}-2}"
      elif [[ "${val:0:1}" == '"' && "${val: -1}" == '"' ]]; then
        val="${val:1:${#val}-2}"
      fi
    fi
    case "$key" in
      RPI_USER)       [[ -n "$RPI_USER" ]] || RPI_USER="$val" ;;
      RPI_HOST)       [[ -n "$RPI_HOST" ]] || RPI_HOST="$val" ;;
      RPI_PORT)       [[ -n "$RPI_PORT" ]] || RPI_PORT="$val" ;;
      RPI_LOCAL_PORT) [[ -n "$RPI_LOCAL_PORT" ]] || RPI_LOCAL_PORT="$val" ;;
      RPI_URL)        if (( ! EXPLICIT_SSH )) && [[ -z "$RPI_URL" ]]; then RPI_URL="$val"; fi ;;
      *)              ;;
    esac
  done < "$CONFIG_FILE"
}

if (( RESET_CONFIG )); then
  [[ ! -L "$CONFIG_DIR" ]] || die "refusing symlink config directory: ${CONFIG_DIR}"
  [[ ! -L "$CONFIG_FILE" ]] || die "refusing symlink config file: ${CONFIG_FILE}"
  rm -f "$CONFIG_FILE"
fi

load_config
: "${RPI_PORT:=9100}"

validate_user() {
  local re='^[a-zA-Z0-9._][a-zA-Z0-9._-]*$'
  [[ "$1" =~ $re ]] || die "invalid SSH username: $1"
}

validate_host() {
  local re='^([a-zA-Z0-9][a-zA-Z0-9._-]*|\[[0-9a-fA-F:.%]+\]|[0-9a-fA-F:]+)$'
  [[ "$1" =~ $re ]] || die "invalid SSH host: $1"
}

validate_port() {
  local label="$1" val="$2"
  local re='^[1-9][0-9]{0,4}$'
  if ! [[ "$val" =~ $re ]] || (( 10#$val < 1 || 10#$val > 65535 )); then
    die "invalid ${label}: ${val} (must be 1..65535)"
  fi
}

validate_url() {
  local re='^https?://([^/?#@[:space:][:cntrl:]]+@)?[^/?#@[:space:][:cntrl:]]+(/[^?#[:space:][:cntrl:]]*)?$'
  [[ "$1" =~ $re ]] || die "invalid URL: $1 (must be http:// or https:// with a host and optional path, without query, fragment, or whitespace)"
}

check_deps() {
  local missing=()
  have curl || missing+=("curl")
  have jq || missing+=("jq")
  if [[ -z "$RPI_URL" ]]; then
    have ssh || missing+=("ssh")
  fi
  if (( ${#missing[@]} > 0 )); then
    die "missing required tool(s): ${missing[*]} (run with --help to see requirements)"
  fi
}

check_deps

save_config() {
  validate_user "$RPI_USER"
  validate_host "$RPI_HOST"
  validate_port "port" "$RPI_PORT"

  [[ ! -L "$CONFIG_DIR" ]] || die "refusing symlink config directory: ${CONFIG_DIR}"
  [[ ! -L "$CONFIG_FILE" ]] || die "refusing symlink config file: ${CONFIG_FILE}"
  if [[ -e "$CONFIG_DIR" ]]; then
    [[ -d "$CONFIG_DIR" && -O "$CONFIG_DIR" ]] \
      || die "refusing config directory not owned by current user: ${CONFIG_DIR}"
  fi
  if [[ -e "$CONFIG_FILE" ]]; then
    [[ -f "$CONFIG_FILE" && -O "$CONFIG_FILE" ]] \
      || die "refusing config file not owned by current user: ${CONFIG_FILE}"
  fi

  install -d -m 0700 "$CONFIG_DIR"
  local tmp
  tmp="$(mktemp "${CONFIG_DIR}/tui.env.XXXXXX")"
  if ! printf 'RPI_USER=%s\nRPI_HOST=%s\nRPI_PORT=%s\n' \
       "$RPI_USER" "$RPI_HOST" "$RPI_PORT" > "$tmp"; then
    rm -f "$tmp"
    die "failed to write config to ${CONFIG_FILE}"
  fi
  mv -f "$tmp" "$CONFIG_FILE"
  echo "Saved connection settings to ${CONFIG_FILE}" >&2
}

PROMPTED=0
if [[ -n "$RPI_URL" ]]; then
  validate_url "$RPI_URL"
else
  if [[ -z "$RPI_USER" && -t 0 ]]; then
    read -r -p "Raspberry Pi SSH user: " RPI_USER
    PROMPTED=1
  fi
  if [[ -z "$RPI_HOST" && -t 0 ]]; then
    read -r -p "Raspberry Pi host / IP: " RPI_HOST
    PROMPTED=1
  fi
  if [[ -z "$RPI_USER" || -z "$RPI_HOST" ]]; then
    die "SSH user and host are required (or pass --url; run with --help for usage)"
  fi

  validate_user "$RPI_USER"
  validate_host "$RPI_HOST"
  validate_port "port" "$RPI_PORT"
  if [[ -n "$RPI_LOCAL_PORT" ]]; then
    validate_port "local port" "$RPI_LOCAL_PORT"
  fi

  if (( PROMPTED )); then
    save_config
  fi
fi

TMP_DIR=""
CTL_SOCK=""
TUNNEL_SOCK=""
SSH_TUNNEL=0
ALT_SCREEN=0

cleanup() {
  if (( ALT_SCREEN )); then
    printf '\033[?25h\033[?1049l'
    ALT_SCREEN=0
  fi
  if [[ -n "$CTL_SOCK" && -S "$CTL_SOCK" ]]; then
    ssh -S "$CTL_SOCK" -O exit -- "$RPI_HOST" >/dev/null 2>&1 || true
  fi
  if [[ -n "$TMP_DIR" && -d "$TMP_DIR" && ! -L "$TMP_DIR" ]]; then
    rm -rf "$TMP_DIR" || true
  fi
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

TMP_DIR="$(mktemp -d)"

api_curl() {
  local url="$1"
  shift
  local args=(-q -fsS -g --proto "=http,https" --proto-redir "=http,https" --connect-timeout 5)
  if [[ -n "$TUNNEL_SOCK" ]]; then
    args+=(--unix-socket "$TUNNEL_SOCK")
  fi
  if (( SSH_TUNNEL )); then
    args+=(--noproxy "*")
  fi
  if (( $# > 0 )); then
    args+=("$@")
  fi
  curl "${args[@]}" -- "$url"
}

if [[ -n "$RPI_URL" ]]; then
  BASE_URL="${RPI_URL%/}"
else
  SSH_TUNNEL=1
  CTL_SOCK="${TMP_DIR}/ctl.sock"
  if [[ -n "$RPI_LOCAL_PORT" ]]; then
    BASE_URL="http://127.0.0.1:${RPI_LOCAL_PORT}"
    FORWARD_SPEC="127.0.0.1:${RPI_LOCAL_PORT}:127.0.0.1:${RPI_PORT}"
  else
    TUNNEL_SOCK="${TMP_DIR}/tunnel.sock"
    BASE_URL="http://localhost"
    FORWARD_SPEC="${TUNNEL_SOCK}:127.0.0.1:${RPI_PORT}"
  fi

  ssh -f -N -M \
    -S "$CTL_SOCK" \
    -o ControlPersist=no \
    -o ForwardAgent=no \
    -o ForwardX11=no \
    -o ForwardX11Trusted=no \
    -o RequestTTY=no \
    -o Tunnel=no \
    -o PermitLocalCommand=no \
    -o GatewayPorts=no \
    -o ConnectTimeout=10 \
    -o ExitOnForwardFailure=yes \
    -o ServerAliveInterval=15 \
    -o ServerAliveCountMax=3 \
    -L "$FORWARD_SPEC" \
    -l "$RPI_USER" \
    -- "$RPI_HOST" \
    || die "SSH tunnel to ${RPI_USER}@${RPI_HOST} failed."

  api_curl "${BASE_URL}/api/health" --max-time 5 --max-filesize 1048576 >/dev/null \
    || die "could not reach pifly via ${RPI_USER}@${RPI_HOST}:${RPI_PORT} (make sure pifly is running)."
fi

SYSTEM_JSON="$(api_curl "${BASE_URL}/api/system" --max-time 5 --max-filesize 8388608)" \
  || die "failed to fetch /api/system from ${BASE_URL}"
jq -e 'type == "object"' >/dev/null <<< "$SYSTEM_JSON" \
  || die "invalid JSON object received from /api/system"

read -r -d '' JQ_RENDER <<'JQ' || true
def sanitize_str:
  explode
  | map(select(
      (. >= 32 and . <= 126)
      or (. >= 160 and (. < 8234 or . > 8238) and (. < 8294 or . > 8297))
    ))
  | implode;

def sanitize_all:
  walk(if type == "string" then sanitize_str else . end);

def to_hex:
  floor |
  if . <= 0 then "0"
  else
    "0123456789abcdef" as $d |
    [recurse(if . >= 16 then (. / 16 | floor) else empty end) | . % 16 | $d[.:.+1]]
    | reverse | add
  end;

def c_reset: "\u001b[0m";
def c_bold:  "\u001b[1m";
def c_dim:   "\u001b[2m";
def c_cyan:  "\u001b[1;36m";
def c_blue:  "\u001b[1;34m";
def c_green: "\u001b[1;32m";
def c_yellow:"\u001b[1;33m";
def c_red:   "\u001b[1;31m";

def level_color($v; $warn; $crit):
  if $v >= $crit then c_red
  elif $v >= $warn then c_yellow
  else c_green end;

def rpad($w):
  tostring | if length >= $w then .[:$w] else . + (" " * ($w - length)) end;

def lpad($w):
  tostring | if length >= $w then .[:$w] else (" " * ($w - length)) + . end;

def round1: ((. * 10 | round) / 10);

def fmt1:
  (round1 | tostring) | if contains(".") then . else . + ".0" end;

def bar($pct; $width):
  (($pct | if . < 0 then 0 elif . > 100 then 100 else . end) * $width / 100 | round) as $filled |
  level_color($pct; 60; 85) + ("█" * $filled) + c_dim + ("░" * ($width - $filled)) + c_reset;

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

(sanitize_all) as $snap |
($sys | sanitize_all) as $s |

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
     else c_red + "0x\($snap.cpu.throttled_flags | to_hex)" end) + c_reset
   else "" end) + "\n"
),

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

(
  "\n" + c_blue + "GPU & Temperatures" + c_reset + "\n" +
  (if $snap.gpu != null then
    "  GPU    " + ($snap.gpu.model // "GPU") +
    (if $snap.gpu.temperature_celsius != null then
      "  " + level_color($snap.gpu.temperature_celsius; 60; 75) + "\($snap.gpu.temperature_celsius | round1)°C" + c_reset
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
        level_color(.celsius; 60; 75) + "\(.celsius | round1)°C" + c_reset +
        c_dim + " (" + .source + ")" + c_reset
      )
    | join("\n")
  )
),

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
          "  " + level_color(.temperature_celsius; 60; 75) + "\(.temperature_celsius | round1)°C" + c_reset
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

"\n" + c_dim + "Press Ctrl+C to quit (pifly returns to idle automatically)." + c_reset
JQ

render_snapshot() {
  local json="$1"
  local frame
  frame="$(jq -r --argjson sys "$SYSTEM_JSON" "$JQ_RENDER" <<< "$json")"
  if (( ONCE )); then
    printf '%s\n' "$frame"
  else
    printf '\033[H%s\033[J' "$frame"
  fi
}

if (( ONCE )); then
  SNAP_JSON="$(api_curl "${BASE_URL}/api/snapshot" --max-time 5 --max-filesize 8388608)" \
    || die "failed to fetch /api/snapshot from ${BASE_URL}"
  render_snapshot "$SNAP_JSON"
  exit 0
fi

if [[ -t 1 ]]; then
  printf '\033[?1049h\033[?25l\033[2J'
  ALT_SCREEN=1
fi

STREAM_ERR="${TMP_DIR}/stream.err"
set +e
api_curl "${BASE_URL}/api/stream" -N 2>"$STREAM_ERR" | while IFS= read -r line; do
  line="${line%$'\r'}"
  if [[ "$line" == data:* ]]; then
    payload="${line#data:}"
    payload="${payload# }"
    [[ -n "$payload" ]] && { render_snapshot "$payload" 2>/dev/null || true; }
  fi
done
STREAM_RC=${PIPESTATUS[0]}
set -e

if (( ALT_SCREEN )); then
  printf '\033[?25h\033[?1049l'
  ALT_SCREEN=0
fi

if (( STREAM_RC != 0 )); then
  err_msg=""
  [[ -s "$STREAM_ERR" ]] && err_msg="$(<"$STREAM_ERR")"
  if [[ -n "$err_msg" ]]; then
    die "telemetry stream disconnected: ${err_msg}"
  else
    die "telemetry stream disconnected (exit ${STREAM_RC})"
  fi
fi
