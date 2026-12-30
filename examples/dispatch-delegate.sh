#!/usr/bin/env bash
# Single-turn dispatch helper for `gemlatch delegate` on Linux / macOS.
set -euo pipefail

# Default total run budget (seconds) so delegate closes leaked tabs and writes JSON
# before an outer tool runner sends SIGKILL. Set to 0 to disable.
export GEMLATCH_TOTAL_BUDGET_SEC="${GEMLATCH_TOTAL_BUDGET_SEC:-240}"
export GEMLATCH_EVENTS_JSONL="${GEMLATCH_EVENTS_JSONL:-1}"

CHILD_PID=""
forward_signal() {
  if [[ -n "$CHILD_PID" ]]; then
    kill -TERM "$CHILD_PID" 2>/dev/null || true
    wait "$CHILD_PID" 2>/dev/null || true
  fi
  exit 143
}
trap forward_signal INT TERM

TASK_FILE=""
TASK_TEXT=""
TARGET_DIR="$(pwd)"
MODE="new"
MODE_EXPLICIT=0
TAB_URL=""
TEMPLATE=""
ACCEPTANCE=()
ACCEPTANCE_NOTES=()
ATTACH=()
ATTACH_ANY=0
ACCEPTANCE_CWD=""
ACCEPTANCE_TIMEOUT_SEC=180
MAX_ACCEPTANCE_RETRIES=3
MAX_STDOUT_BYTES=3072
REPORT_PATH=""
CROSS_REVIEW=0
REVIEW_MODEL=""
REVIEW_TIMEOUT_SEC=300
FAIL_ON_REVIEW_BLOCKER=0
DELEGATE_ARGS=()
DETACH=0
BATCH_FILE=""
RESUME=""
MAX_PARALLEL=""
BASE_REF=""
EXPORT_PATCH_ONLY=0
SHARE_CARGO_TARGET=0
STOP_ON_ERROR=0
MENTION="${GEMLATCH_MENTION:-gemlatch}"
UI_MODE="${GEMLATCH_UI_MODE:-}"
WEB_MODEL=""
TASK_REASONING=""
GEMLATCH_BIN="${GEMLATCH_BIN:-}"
TIMEOUT_SEC=600
APPROVAL_TIMEOUT_SEC=180
PORT=3006
CDP_PORT=9222
FORCE=0
CONCURRENT=0
ALLOW_CROSS_ROOT=0
AUTO_SWITCH_WORKSPACE=0
CHECK_ONLY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --task-file) TASK_FILE="$2"; shift 2 ;;
    --task-text) TASK_TEXT="$2"; shift 2 ;;
    --target-dir) TARGET_DIR="$2"; shift 2 ;;
    --mode) MODE="$2"; MODE_EXPLICIT=1; shift 2 ;;
    --tab-url) TAB_URL="$2"; shift 2 ;;
    --template) TEMPLATE="$2"; shift 2 ;;
    --acceptance) ACCEPTANCE+=("$2"); shift 2 ;;
    --acceptance-note) ACCEPTANCE_NOTES+=("$2"); shift 2 ;;
    --attach) ATTACH+=("$2"); shift 2 ;;
    --attach-any) ATTACH_ANY=1; shift ;;
    --acceptance-cwd) ACCEPTANCE_CWD="$2"; shift 2 ;;
    --acceptance-timeout-sec) ACCEPTANCE_TIMEOUT_SEC="$2"; shift 2 ;;
    --max-acceptance-retries) MAX_ACCEPTANCE_RETRIES="$2"; shift 2 ;;
    --max-stdout-bytes) MAX_STDOUT_BYTES="$2"; shift 2 ;;
    --report-path) REPORT_PATH="$2"; shift 2 ;;
    --cross-review) CROSS_REVIEW=1; shift ;;
    --review-model) REVIEW_MODEL="$2"; shift 2 ;;
    --review-timeout-sec) REVIEW_TIMEOUT_SEC="$2"; shift 2 ;;
    --fail-on-review-blocker) FAIL_ON_REVIEW_BLOCKER=1; shift ;;
    --isolate) DELEGATE_ARGS+=("$1"); shift ;;
    --export-patch-only) EXPORT_PATCH_ONLY=1; shift ;;
    --share-cargo-target) SHARE_CARGO_TARGET=1; shift ;;
    --base-ref) BASE_REF="$2"; shift 2 ;;
    --allow-write|--forbid-write) DELEGATE_ARGS+=("$1" "$2"); shift 2 ;;
    --detach) DETACH=1; DELEGATE_ARGS+=("$1"); shift ;;
    --concurrent) CONCURRENT=1; DELEGATE_ARGS+=("$1"); shift ;;
    --batch-file) BATCH_FILE="$2"; shift 2 ;;
    --resume) RESUME="$2"; shift 2 ;;
    --max-parallel) MAX_PARALLEL="$2"; shift 2 ;;
    --stop-on-error) STOP_ON_ERROR=1; shift ;;
    --mention) MENTION="$2"; shift 2 ;;
    --ui-mode) UI_MODE="$2"; shift 2 ;;
    --web-model) WEB_MODEL="$2"; shift 2 ;;
    --task-reasoning) TASK_REASONING="$2"; shift 2 ;;
    --gemlatch-bin) GEMLATCH_BIN="$2"; shift 2 ;;
    --timeout-sec) TIMEOUT_SEC="$2"; shift 2 ;;
    --approval-timeout-sec) APPROVAL_TIMEOUT_SEC="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --cdp-port) CDP_PORT="$2"; shift 2 ;;
    --force) FORCE=1; shift ;;
    --allow-cross-root) ALLOW_CROSS_ROOT=1; shift ;;
    --auto-switch-workspace) AUTO_SWITCH_WORKSPACE=1; shift ;;
    --check-only) CHECK_ONLY=1; shift ;;
    *)
      echo "{\"ok\":false,\"exit_code\":1,\"error\":\"unknown_argument\",\"message\":\"Unknown argument: $1\"}"
      exit 1
      ;;
  esac
done

TEMP_TASK_FILE=""
cleanup() {
  if [[ -n "$TEMP_TASK_FILE" && -f "$TEMP_TASK_FILE" ]]; then
    rm -f "$TEMP_TASK_FILE"
  fi
}
trap cleanup EXIT

if [[ -n "$MAX_PARALLEL" ]]; then
  if ! [[ "$MAX_PARALLEL" =~ ^[1-8]$ ]]; then
    echo '{"ok":false,"exit_code":1,"error":"invalid_max_parallel","message":"--max-parallel must be an integer between 1 and 8"}'
    exit 1
  fi
fi

IS_BATCH=0
if [[ -n "$BATCH_FILE" && -n "$RESUME" ]]; then
  echo '{"ok":false,"exit_code":1,"error":"conflicting_batch_args","message":"Cannot specify both --batch-file and --resume"}'
  exit 1
fi
if [[ -n "$BATCH_FILE" ]]; then
  IS_BATCH=1
  if [[ ! -f "$BATCH_FILE" ]]; then
    echo "{\"ok\":false,\"exit_code\":1,\"error\":\"batch_file_missing\",\"message\":\"Batch file not found: $BATCH_FILE\"}"
    exit 1
  fi
elif [[ -n "$RESUME" ]]; then
  IS_BATCH=1
else
  if [[ -z "$TASK_FILE" ]]; then
    if [[ -z "$TASK_TEXT" ]]; then
      echo '{"ok":false,"exit_code":1,"error":"missing_task_input","message":"Provide --task-file, --task-text, --batch-file, or --resume"}'
      exit 1
    fi
    TEMP_TASK_FILE="$(mktemp "${TMPDIR:-/tmp}/gemlatch-task.XXXXXX.md")"
    printf '%s' "$TASK_TEXT" > "$TEMP_TASK_FILE"
    TASK_FILE="$TEMP_TASK_FILE"
  elif [[ ! -f "$TASK_FILE" ]]; then
    echo "{\"ok\":false,\"exit_code\":1,\"error\":\"task_file_missing\",\"message\":\"Task file not found: $TASK_FILE\"}"
    exit 1
  fi
fi
if [[ ! -d "$TARGET_DIR" ]]; then
  echo "{\"ok\":false,\"exit_code\":1,\"error\":\"target_dir_missing\",\"message\":\"Target directory not found: $TARGET_DIR\"}"
  exit 1
fi
if [[ "$MODE" != "new" && "$MODE" != "continue" ]]; then
  echo "{\"ok\":false,\"exit_code\":1,\"error\":\"invalid_mode\",\"message\":\"--mode must be new or continue\"}"
  exit 1
fi
if [[ "$IS_BATCH" -eq 0 && -n "$TAB_URL" && "$MODE_EXPLICIT" -eq 1 && "$MODE" == "new" ]]; then
  echo '{"ok":false,"exit_code":1,"error":"conflicting_tab_url_mode","message":"Cannot specify --mode new together with --tab-url; omit --mode or use --mode continue."}'
  exit 1
fi
if [[ "$CONCURRENT" -eq 1 ]]; then
  if [[ "$IS_BATCH" -eq 1 ]]; then
    echo '{"ok":false,"exit_code":1,"error":"conflicting_concurrent_batch","message":"--concurrent is for single-task delegation; use --max-parallel with --batch-file."}'
    exit 1
  fi
  if [[ "$FORCE" -eq 1 ]]; then
    echo '{"ok":false,"exit_code":1,"error":"conflicting_concurrent_force","message":"Cannot combine --concurrent with --force."}'
    exit 1
  fi
  if [[ "$MODE" == "continue" || -n "$TAB_URL" ]]; then
    echo '{"ok":false,"exit_code":1,"error":"conflicting_concurrent_mode","message":"Cannot combine --concurrent with --mode continue or --tab-url."}'
    exit 1
  fi
fi
if [[ -n "$TEMPLATE" && "$TEMPLATE" != "recon" && "$TEMPLATE" != "build" && "$TEMPLATE" != "test" && "$TEMPLATE" != "review" ]]; then
  echo "{\"ok\":false,\"exit_code\":1,\"error\":\"invalid_template\",\"message\":\"--template must be recon, build, test, or review\"}"
  exit 1
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo '{"ok":false,"error":"python3_missing","message":"python3 is required to parse /health JSON and canonicalize paths"}'
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [[ -n "$GEMLATCH_BIN" ]]; then
  BIN_PATH="$GEMLATCH_BIN"
elif command -v gemlatch >/dev/null 2>&1; then
  BIN_PATH="$(command -v gemlatch)"
elif [[ -x "$SCRIPT_DIR/../gemlatch" ]]; then
  BIN_PATH="$SCRIPT_DIR/../gemlatch"
elif [[ -x "$SCRIPT_DIR/../target/release/gemlatch" ]]; then
  BIN_PATH="$SCRIPT_DIR/../target/release/gemlatch"
else
  echo '{"ok":false,"error":"gemlatch_not_found","message":"Cannot locate gemlatch binary via --gemlatch-bin, GEMLATCH_BIN, PATH, ../gemlatch, or ../target/release/gemlatch"}'
  exit 1
fi

if [[ ! -x "$BIN_PATH" ]]; then
  echo "{\"ok\":false,\"error\":\"gemlatch_not_executable\",\"message\":\"Binary is not executable: $BIN_PATH\"}"
  exit 1
fi

HEALTH_URL="http://127.0.0.1:${PORT}/health"
if ! HEALTH_RAW="$(curl --noproxy '*' -fsS --max-time 3 "$HEALTH_URL" 2>/dev/null)"; then
  echo "{\"ok\":false,\"exit_code\":10,\"error\":\"gateway_unreachable\",\"message\":\"Cannot reach gemlatch gateway at ${HEALTH_URL}\"}"
  exit 10
fi

set +e
PREFLIGHT_JSON="$(
  python3 - "$HEALTH_RAW" "$TARGET_DIR" "$ALLOW_CROSS_ROOT" "$AUTO_SWITCH_WORKSPACE" <<'PY'
import json, os, sys

health_raw, target_dir = sys.argv[1], sys.argv[2]
allow_cross = sys.argv[3] == "1"
auto_switch = sys.argv[4] == "1"
try:
    h = json.loads(health_raw)
except Exception as e:
    print(json.dumps({"ok": False, "exit_code": 10, "error": "gateway_invalid_health", "message": str(e)}))
    sys.exit(10)

if h.get("status") != "ok":
    print(json.dumps({"ok": False, "exit_code": 10, "error": "gateway_unhealthy", "message": f"status={h.get('status')}"}))
    sys.exit(10)
if not h.get("delegate"):
    print(json.dumps({"ok": False, "exit_code": 10, "error": "delegate_disabled", "message": "Gateway has delegate disabled; restart with --enable-delegate."}))
    sys.exit(10)

unrestricted_fs = bool(h.get("unrestricted_fs", False))
fs_mode = h.get("fs_mode") or ("unrestricted" if unrestricted_fs else "sandbox")
root = h.get("root") or ""
target_real = os.path.realpath(target_dir)
will_switch = False
is_subdir = False
if root:
    root_real = os.path.realpath(root)
    is_subdir = target_real != root_real and target_real.startswith(os.path.join(root_real, ""))
    inside = target_real == root_real or is_subdir
    if not inside and not unrestricted_fs:
        if auto_switch:
            will_switch = True
        elif not allow_cross:
            print(json.dumps({
                "ok": False,
                "exit_code": 11,
                "error": "outside_gateway_root",
                "message": f"TargetDir '{target_real}' is outside gateway root '{root_real}'. Pass --auto-switch-workspace or --allow-cross-root to override.",
                "target_dir": target_real,
                "gateway_root": root_real,
                "fs_mode": fs_mode,
            }))
            sys.exit(11)

print(json.dumps({
    "ok": True,
    "gateway_root": root,
    "target_dir": target_real,
    "fs_mode": fs_mode,
    "unrestricted_fs": unrestricted_fs,
    "will_switch": will_switch,
    "is_subdir": is_subdir,
}))
PY
)"
PREFLIGHT_RC=$?
set -e
if [[ "$PREFLIGHT_RC" -ne 0 ]]; then
  echo "$PREFLIGHT_JSON"
  exit "$PREFLIGHT_RC"
fi

WILL_SWITCH="$(python3 -c 'import json,sys; print("1" if json.loads(sys.argv[1]).get("will_switch") else "0")' "$PREFLIGHT_JSON")"
IS_SUBDIR="$(python3 -c 'import json,sys; print("1" if json.loads(sys.argv[1]).get("is_subdir") else "0")' "$PREFLIGHT_JSON")"
TARGET_REAL="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1]).get("target_dir",""))' "$PREFLIGHT_JSON")"

if [[ "$CHECK_ONLY" -eq 1 ]]; then
  echo "$PREFLIGHT_JSON"
  exit 0
fi

if [[ "$IS_BATCH" -eq 1 ]]; then
  if [[ "$WILL_SWITCH" -eq 1 && -n "$TARGET_REAL" ]]; then
    if ! WS_ERR="$("$BIN_PATH" workspace set "$TARGET_REAL" --port "$PORT" 2>&1)"; then
      python3 - "$TARGET_REAL" "$WS_ERR" <<'PY'
import json, sys
print(json.dumps({
    "ok": False,
    "exit_code": 11,
    "error": "workspace_switch_failed",
    "message": f"Failed to switch workspace to '{sys.argv[1]}': {sys.argv[2].strip()}",
}))
PY
      exit 11
    fi
  fi
  CMD=("$BIN_PATH" delegate-batch)
  if [[ -n "$RESUME" ]]; then
    CMD+=(--resume "$RESUME")
  else
    CMD+=(--batch-file "$BATCH_FILE")
  fi
  CMD+=(
    --port "$PORT"
    --cdp-port "$CDP_PORT"
    --max-stdout-bytes "$MAX_STDOUT_BYTES"
    --format json
  )
  if [[ -n "$MAX_PARALLEL" ]]; then
    CMD+=(--max-parallel "$MAX_PARALLEL")
  fi
  if [[ -n "$BASE_REF" ]]; then
    CMD+=(--base-ref "$BASE_REF")
  fi
  if [[ "$EXPORT_PATCH_ONLY" -eq 1 ]]; then
    CMD+=(--export-patch-only)
  fi
  if [[ "$SHARE_CARGO_TARGET" -eq 1 ]]; then
    CMD+=(--share-cargo-target)
  fi
  if [[ -n "$MENTION" ]]; then
    CMD+=(--mention "$MENTION")
  fi
  if [[ -n "$UI_MODE" ]]; then
    CMD+=(--ui-mode "$UI_MODE")
  fi
  if [[ -n "$TASK_REASONING" ]]; then
    CMD+=(--task-reasoning "$TASK_REASONING")
  fi
  if [[ -n "$WEB_MODEL" ]]; then
    CMD+=(--web-model "$WEB_MODEL")
  fi
  if [[ "$STOP_ON_ERROR" -eq 1 ]]; then
    CMD+=(--stop-on-error)
  fi
  if [[ -n "$REPORT_PATH" ]]; then
    CMD+=(--report-path "$REPORT_PATH")
  fi
else
  CMD=(
    "$BIN_PATH" delegate
    --task-file "$TASK_FILE"
    --port "$PORT"
    --cdp-port "$CDP_PORT"
    --timeout-sec "$TIMEOUT_SEC"
    --approval-timeout-sec "$APPROVAL_TIMEOUT_SEC"
    --max-stdout-bytes "$MAX_STDOUT_BYTES"
    --format json
  )

  if [[ -n "$TAB_URL" ]]; then
    CMD+=(--continue --tab-url "$TAB_URL")
  elif [[ "$MODE" == "continue" ]]; then
    CMD+=(--continue)
  else
    CMD+=(--new-chat)
    if [[ -n "$MENTION" ]]; then
      CMD+=(--mention "$MENTION")
    fi
  fi

  if [[ -n "$TEMPLATE" ]]; then
    CMD+=(--template "$TEMPLATE")
  fi
  for cmd_item in "${ACCEPTANCE[@]}"; do
    if [[ -n "$cmd_item" ]]; then
      CMD+=(--acceptance "$cmd_item")
    fi
  done
  for note_item in "${ACCEPTANCE_NOTES[@]}"; do
    if [[ -n "$note_item" ]]; then
      CMD+=(--acceptance-note "$note_item")
    fi
  done
  for attach_item in "${ATTACH[@]}"; do
    if [[ -n "$attach_item" ]]; then
      CMD+=(--attach "$attach_item")
    fi
  done
  if [[ "$ATTACH_ANY" -eq 1 ]]; then
    CMD+=(--attach-any)
  fi
  if [[ -z "$ACCEPTANCE_CWD" && ${#ACCEPTANCE[@]} -gt 0 && "$IS_SUBDIR" -eq 1 ]]; then
    ACCEPTANCE_CWD="$(python3 - "$PREFLIGHT_JSON" <<'PY'
import json, os, sys

preflight = json.loads(sys.argv[1])
print(os.path.relpath(preflight["target_dir"], os.path.realpath(preflight["gateway_root"])))
PY
)"
  fi
  if [[ -n "$ACCEPTANCE_CWD" ]]; then
    CMD+=(--acceptance-cwd "$ACCEPTANCE_CWD")
  fi
  if [[ ${#ACCEPTANCE[@]} -gt 0 || "$ACCEPTANCE_TIMEOUT_SEC" -ne 180 ]]; then
    CMD+=(--acceptance-timeout-sec "$ACCEPTANCE_TIMEOUT_SEC")
  fi
  if [[ ${#ACCEPTANCE[@]} -gt 0 || "$MAX_ACCEPTANCE_RETRIES" -ne 3 ]]; then
    CMD+=(--max-acceptance-retries "$MAX_ACCEPTANCE_RETRIES")
  fi
  if [[ -n "$REPORT_PATH" ]]; then
    CMD+=(--report-path "$REPORT_PATH")
  fi
  if [[ "$CROSS_REVIEW" -eq 1 ]]; then
    CMD+=(--cross-review)
  fi
  if [[ -n "$REVIEW_MODEL" ]]; then
    CMD+=(--review-model "$REVIEW_MODEL")
  fi
  if [[ "$CROSS_REVIEW" -eq 1 || "$REVIEW_TIMEOUT_SEC" -ne 300 ]]; then
    CMD+=(--review-timeout-sec "$REVIEW_TIMEOUT_SEC")
  fi
  if [[ "$FAIL_ON_REVIEW_BLOCKER" -eq 1 ]]; then
    CMD+=(--fail-on-review-blocker)
  fi
  if [[ -n "${DELEGATE_ARGS[0]:-}" ]]; then
    CMD+=("${DELEGATE_ARGS[@]}")
  fi
  if [[ -n "$BASE_REF" ]]; then
    CMD+=(--base-ref "$BASE_REF")
  fi
  if [[ "$EXPORT_PATCH_ONLY" -eq 1 ]]; then
    CMD+=(--export-patch-only)
  fi
  if [[ "$SHARE_CARGO_TARGET" -eq 1 ]]; then
    CMD+=(--share-cargo-target)
  fi
  if [[ -n "$UI_MODE" ]]; then
    CMD+=(--ui-mode "$UI_MODE")
  fi
  if [[ -n "$TASK_REASONING" ]]; then
    CMD+=(--task-reasoning "$TASK_REASONING")
  fi
  if [[ -n "$WEB_MODEL" ]]; then
    CMD+=(--web-model "$WEB_MODEL")
  fi
  if [[ "$FORCE" -eq 1 ]]; then
    CMD+=(--force)
  fi
  if [[ "$WILL_SWITCH" -eq 1 && -n "$TARGET_REAL" ]]; then
    CMD+=(--workspace "$TARGET_REAL")
  fi
fi

run_once() {
  local err_file out_file rc=0 run_cmd=()
  err_file="$(mktemp)" || return $?
  out_file="$(mktemp)" || { rm -f "$err_file"; return 1; }
  run_cmd=("${CMD[@]}")
  if [[ "$DETACH" -eq 0 && "${GEMLATCH_TOTAL_BUDGET_SEC:-0}" =~ ^[0-9]+$ && "${GEMLATCH_TOTAL_BUDGET_SEC:-0}" -gt 0 ]] && command -v timeout >/dev/null 2>&1; then
    local wrap_timeout=$(( GEMLATCH_TOTAL_BUDGET_SEC + 15 ))
    run_cmd=(timeout --signal=TERM --kill-after=10 "$wrap_timeout" "${CMD[@]}")
  fi
  "${run_cmd[@]}" >"$out_file" 2>"$err_file" &
  CHILD_PID=$!
  wait "$CHILD_PID" || rc=$?
  CHILD_PID=""
  LAST_STDOUT="$(cat "$out_file")"
  LAST_STDERR="$(cat "$err_file")"
  rm -f "$out_file" "$err_file"
  return "$rc"
}

LAST_STDOUT=""
LAST_STDERR=""
RC=0
run_once || RC=$?

if [[ "$IS_BATCH" -eq 0 && "$DETACH" -eq 0 && ( "$RC" -eq 1 || "$RC" -eq 12 ) && "$MODE" == "new" && -z "$TAB_URL" && "$LAST_STDERR" =~ input\ box\ did\ not\ become\ ready\ within\ [0-9]+s ]]; then
  sleep 2
  RC=0
  run_once || RC=$?
fi

if [[ -n "$LAST_STDERR" ]]; then
  printf '%s\n' "$LAST_STDERR" >&2
fi
if [[ -n "$LAST_STDOUT" ]]; then
  printf '%s\n' "$LAST_STDOUT"
fi
exit "$RC"
