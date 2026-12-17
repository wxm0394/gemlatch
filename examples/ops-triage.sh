#!/usr/bin/env bash
# Controlled read-only local/Homelab incident triage helper for GemLatch.
#
# Temporarily locks gateway writes (`workspace pause-writes`) for the duration
# of the triage session, delegates with `--template ops --no-cache`, and
# restores the previous write state on exit.
#
# Examples:
#   ./examples/ops-triage.sh "为什么 nginx 反复重启？"
#   ./examples/ops-triage.sh --unit docker.service "排查容器网络超时"
#   ./examples/ops-triage.sh --container switchyard "查最近 100 行报错原因"

set -euo pipefail

GEMLATCH_BIN="${GEMLATCH_BIN:-$(command -v gemlatch || echo "$HOME/gemlatch/gemlatch")}"
PORT="${GEMLATCH_PORT:-3006}"
CDP_PORT="${GEMLATCH_CDP_PORT:-9222}"
TIMEOUT_SEC="${GEMLATCH_OPS_TIMEOUT_SEC:-240}"
FORMAT="${GEMLATCH_OPS_FORMAT:-markdown}"
LOCK_WRITES=1
UNIT=""
CONTAINER=""

usage() {
  cat <<'EOF'
Usage: ops-triage.sh [options] "<incident question>"

Options:
  --unit <service>        Hint systemd unit name to inspect first
  --container <name>      Hint Docker container name to inspect first
  --port <port>           Gateway port (default: 3006)
  --cdp-port <port>       Chrome/Brave CDP port (default: 9222)
  --timeout-sec <sec>     Delegation timeout (default: 240)
  --format <json|markdown> Output format (default: markdown)
  --no-lock-writes        Do not toggle gateway pause-writes around triage
  -h, --help              Show this help
EOF
}

ARGS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --unit) UNIT="${2:?missing unit}"; shift 2 ;;
    --container) CONTAINER="${2:?missing container}"; shift 2 ;;
    --port) PORT="${2:?missing port}"; shift 2 ;;
    --cdp-port) CDP_PORT="${2:?missing cdp-port}"; shift 2 ;;
    --timeout-sec) TIMEOUT_SEC="${2:?missing timeout}"; shift 2 ;;
    --format) FORMAT="${2:?missing format}"; shift 2 ;;
    --no-lock-writes) LOCK_WRITES=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) ARGS+=("$1"); shift ;;
  esac
done

if [[ ${#ARGS[@]} -eq 0 ]]; then
  usage >&2
  exit 2
fi

QUESTION="${ARGS[*]}"
PROMPT="Incident triage request: ${QUESTION}"
if [[ -n "$UNIT" ]]; then
  PROMPT="${PROMPT}\nPrimary systemd unit to inspect: ${UNIT} (use presets systemd_status / journal_unit)."
fi
if [[ -n "$CONTAINER" ]]; then
  PROMPT="${PROMPT}\nPrimary Docker container to inspect: ${CONTAINER} (use presets docker_ps / docker_logs)."
fi

WAS_PAUSED=""
restore_writes() {
  if [[ "$LOCK_WRITES" == "1" && "$WAS_PAUSED" == "false" ]]; then
    "$GEMLATCH_BIN" workspace resume-writes --port "$PORT" >/dev/null 2>&1 || true
  fi
}

if [[ "$LOCK_WRITES" == "1" ]]; then
  if command -v curl >/dev/null 2>&1; then
    WAS_PAUSED="$(curl --noproxy '*' -sf "http://127.0.0.1:${PORT}/local/writes" \
      | sed -n 's/.*"writes_paused"[[:space:]]*:[[:space:]]*\(true\|false\).*/\1/p' || true)"
  fi
  trap restore_writes EXIT
  "$GEMLATCH_BIN" workspace pause-writes --port "$PORT" >/dev/null 2>&1 || true
fi

"$GEMLATCH_BIN" delegate \
  --port "$PORT" \
  --cdp-port "$CDP_PORT" \
  --template ops \
  --wait-for-approval \
  --no-cache \
  --timeout-sec "$TIMEOUT_SEC" \
  --format "$FORMAT" \
  --prompt "$(printf '%b' "$PROMPT")"
