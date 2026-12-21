#!/usr/bin/env bash
set -euo pipefail

# Local reproducible Phase 0 / smoke test against dev/memory server mode.
# Starts agent-devbox-server (--role api and --role tunnel), runs CLI checks
# for Bob (allowed) and Carol (denied), exercises ws lifecycle + ssh-proxy
# stopped fast-fail, and cleans up only its own background PIDs (never pkill -f).
# Uses the empty PostgreSQL database ADB_DATABASE_URL names, or starts one in Docker.

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

unset AGENT_DEVBOX_DEV_GROUPS
API_PORT="${API_PORT:-28080}"
TUNNEL_PORT="${TUNNEL_PORT:-28081}"
CATALOG_PATH="${CATALOG_PATH:-$REPO_ROOT/catalog/envs.toml}"
ENV_ID="${ENV_ID:-fi/python-data}"
WS_NAME="${WS_NAME:-smoke-bond-prices}"

DEV_USER_BOB="${DEV_USER_BOB:-bob@contoso.com}"
DEV_GROUPS_BOB="${DEV_GROUPS_BOB:-11111111-1111-1111-1111-111111111111}"
DEV_USER_CAROL="${DEV_USER_CAROL:-carol@contoso.com}"
DEV_GROUPS_CAROL="${DEV_GROUPS_CAROL:-}"

AGENT_DEVBOX_BIN="${AGENT_DEVBOX_BIN:-$REPO_ROOT/target/debug/agent-devbox}"
AGENT_DEVBOX_SERVER_BIN="${AGENT_DEVBOX_SERVER_BIN:-$REPO_ROOT/target/debug/agent-devbox-server}"

API_PID=""
TUNNEL_PID=""
SMOKE_DIR=""
POSTGRES=""

cleanup() {
  local rc=$?
  if [[ -n "$TUNNEL_PID" ]] && kill -0 "$TUNNEL_PID" 2>/dev/null; then
    kill "$TUNNEL_PID" 2>/dev/null || true
    wait "$TUNNEL_PID" 2>/dev/null || true
  fi
  if [[ -n "$API_PID" ]] && kill -0 "$API_PID" 2>/dev/null; then
    kill "$API_PID" 2>/dev/null || true
    wait "$API_PID" 2>/dev/null || true
  fi
  if [[ -n "$POSTGRES" ]]; then
    docker rm -f "$POSTGRES" >/dev/null 2>&1 || true
  fi
  if [[ -n "$SMOKE_DIR" ]] && [[ -d "$SMOKE_DIR" ]]; then
    rm -rf "${SMOKE_DIR:?}"
  fi
  exit "$rc"
}
trap cleanup EXIT INT TERM

if [[ ! -f "$CATALOG_PATH" ]]; then
  echo "ERROR: catalog not found at $CATALOG_PATH" >&2
  exit 1
fi

if [[ ! -x "$AGENT_DEVBOX_BIN" ]] || [[ ! -x "$AGENT_DEVBOX_SERVER_BIN" ]]; then
  echo "==> Building agent-devbox and agent-devbox-server"
  CARGO_BUILD_JOBS=2 cargo build --locked --bin agent-devbox --bin agent-devbox-server
fi

SMOKE_DIR="$(mktemp -d)"
API_URL="http://127.0.0.1:${API_PORT}"
TUNNEL_WS_URL="ws://127.0.0.1:${TUNNEL_PORT}/api/v1/tunnel/ws"

export AGENT_DEVBOX_URL="$API_URL"
export AGENT_DEVBOX_USER_SSH_CONFIG="$SMOKE_DIR/.ssh/config"
export AGENT_DEVBOX_STATE_DIR="$SMOKE_DIR/state"
mkdir -p "$AGENT_DEVBOX_STATE_DIR"

INTERNAL_SECRET="smoke-internal-$(date +%s)-$$"
JWT_SECRET="smoke-jwt-secret-must-be-at-least-32-bytes-long"
TICKET_SECRET="smoke-ticket-secret-at-least-32-bytes-long"

if [[ -z "${ADB_DATABASE_URL:-}" ]]; then
  echo "==> Starting a disposable PostgreSQL"
  POSTGRES="adb-smoke-pg-$$"
  docker run -d --rm --name "$POSTGRES" -e POSTGRES_PASSWORD=smoke -p 127.0.0.1::5432 \
    postgres:16-alpine >/dev/null
  ADB_DATABASE_URL="postgres://postgres:smoke@$(docker port "$POSTGRES" 5432/tcp)/postgres"
  # Over TCP: the image's first start listens on its socket only, then restarts.
  for ((i = 1; i <= 60; i++)); do
    docker exec "$POSTGRES" pg_isready -q -h 127.0.0.1 -U postgres && break
    sleep 0.5
  done
fi

api_args=(
  --role api
  --listen "127.0.0.1:${API_PORT}"
  --catalog "$CATALOG_PATH"
  --runtime memory
  --tunnel-public-ws-url "$TUNNEL_WS_URL"
  --tunnel-internal-url "http://127.0.0.1:${TUNNEL_PORT}"
  --internal-secret "$INTERNAL_SECRET"
  --jwt-secret "$JWT_SECRET"
  --ticket-secret "$TICKET_SECRET"
  --dev-auth
)
if [[ -n "${API_EXTRA_ARGS:-}" ]]; then
  read -r -a extra_api <<< "$API_EXTRA_ARGS"
  api_args+=("${extra_api[@]}")
fi

tunnel_args=(
  --role tunnel
  --listen "127.0.0.1:${TUNNEL_PORT}"
  --api-internal-url "$API_URL"
  --internal-secret "$INTERNAL_SECRET"
  --ticket-secret "$TICKET_SECRET"
)
if [[ -n "${TUNNEL_EXTRA_ARGS:-}" ]]; then
  read -r -a extra_tunnel <<< "$TUNNEL_EXTRA_ARGS"
  tunnel_args+=("${extra_tunnel[@]}")
fi

echo "==> Starting agent-devbox-server --role api on ${API_URL}"
ADB_DATABASE_URL="$ADB_DATABASE_URL" "$AGENT_DEVBOX_SERVER_BIN" "${api_args[@]}" >"$SMOKE_DIR/api.log" 2>&1 &
API_PID=$!

echo "==> Starting agent-devbox-server --role tunnel on http://127.0.0.1:${TUNNEL_PORT}"
env -u ADB_DATABASE_URL "$AGENT_DEVBOX_SERVER_BIN" "${tunnel_args[@]}" >"$SMOKE_DIR/tunnel.log" 2>&1 &
TUNNEL_PID=$!

wait_for_health() {
  local name="$1"
  local url="$2"
  local attempts=40
  for ((i=1; i<=attempts; i++)); do
    if curl -fsS "$url" >/dev/null 2>&1; then
      echo "    ${name} healthy."
      return 0
    fi
    sleep 0.25
  done
  echo "ERROR: ${name} failed to become healthy at ${url}" >&2
  echo "--- ${name} log ---" >&2
  cat "$SMOKE_DIR/${name}.log" >&2 || true
  return 1
}

wait_for_health "api" "${API_URL}/healthz"
wait_for_health "tunnel" "http://127.0.0.1:${TUNNEL_PORT}/healthz"

command -v jq >/dev/null || { echo "jq is required for smoke assertions" >&2; exit 1; }

check_ok() {
  local label="$1"
  local payload="$2"
  if ! printf '%s' "$payload" | jq -e '.ok == true' >/dev/null; then
    echo "ERROR: ${label} returned ok != true: ${payload}" >&2
    exit 1
  fi
}

echo "==> [1/12] doctor (Bob)"
DOCTOR_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" doctor --json)"
check_ok "doctor" "$DOCTOR_OUT"

echo "==> [2/12] whoami (Bob)"
WHOAMI_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" whoami --json)"
check_ok "whoami" "$WHOAMI_OUT"

echo "==> [3/12] env list (Bob)"
ENV_LIST_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" env list --json)"
check_ok "env list" "$ENV_LIST_OUT"

echo "==> [4/12] env check ${ENV_ID} (Bob — expect allowed)"
BOB_CHECK="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" env check "$ENV_ID" --json)"
check_ok "env check (Bob)" "$BOB_CHECK"
printf '%s' "$BOB_CHECK" | jq -e '.data.allowed == true' >/dev/null

echo "==> [5/12] env check ${ENV_ID} (Carol — expect denied, exit 3)"
set +e
CAROL_CHECK="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_CAROL" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_CAROL" "$AGENT_DEVBOX_BIN" env check "$ENV_ID" --json)"
CAROL_RC=$?
set -e
if [[ "$CAROL_RC" -ne 3 ]]; then
  echo "ERROR: expected exit 3 for Carol env check, got ${CAROL_RC}: ${CAROL_CHECK}" >&2
  exit 1
fi
printf '%s' "$CAROL_CHECK" | jq -e '.data.allowed == false and (.data.missing_groups[0].id|length)>0 and (.data.request_url|startswith("https://"))' >/dev/null

echo "==> [6/12] ws up --env ${ENV_ID} --name ${WS_NAME}"
WS_UP_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" ws up --env "$ENV_ID" --name "$WS_NAME" --json)"
check_ok "ws up" "$WS_UP_OUT"

HOST_ALIAS="$(printf '%s' "$WS_UP_OUT" | jq -r '.data.workspace.host_alias')"

echo "==> [7/12] open ${WS_NAME} --editor none"
OPEN_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" open "$WS_NAME" --editor none --json)"
check_ok "open" "$OPEN_OUT"


echo "==> [8/12] ssh-cert ${HOST_ALIAS}"
AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" \
  "$AGENT_DEVBOX_BIN" ssh-cert "$HOST_ALIAS"

echo "==> [9/12] ws extend ${WS_NAME}"
EXTEND_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" ws extend "$WS_NAME" --json)"
check_ok "ws extend" "$EXTEND_OUT"

echo "==> [10/12] ws stop ${WS_NAME}"
STOP_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" ws stop "$WS_NAME" --json)"
check_ok "ws stop" "$STOP_OUT"

echo "==> [11/12] ssh-proxy on stopped workspace (expect fast-fail exit 3, no auto-wake)"
set +e
AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" ssh-proxy "$HOST_ALIAS" >"$SMOKE_DIR/proxy.out" 2>"$SMOKE_DIR/proxy.err"
PROXY_RC=$?
set -e
if [[ "$PROXY_RC" -ne 3 ]] || [[ -s "$SMOKE_DIR/proxy.out" ]]; then
  echo "ERROR: expected exit 3 and empty stdout from ssh-proxy on stopped workspace, got rc=${PROXY_RC} stdout_bytes=$(wc -c <"$SMOKE_DIR/proxy.out") stderr=$(cat "$SMOKE_DIR/proxy.err")" >&2
  exit 1
fi

grep -Fq 'workspace is stopped' "$SMOKE_DIR/proxy.err"
grep -Fq "agent-devbox open $WS_NAME" "$SMOKE_DIR/proxy.err"
AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" "$AGENT_DEVBOX_BIN" ws show "$WS_NAME" --json | jq -e '.data.status=="stopped" and .data.desired_state=="stopped"' >/dev/null
echo "    proxy exit=$PROXY_RC stdout_bytes=$(wc -c <"$SMOKE_DIR/proxy.out")"
echo "==> [12/12] ws rm ${WS_NAME} --yes"
RM_OUT="$(AGENT_DEVBOX_DEV_USER="$DEV_USER_BOB" AGENT_DEVBOX_DEV_GROUPS="$DEV_GROUPS_BOB" "$AGENT_DEVBOX_BIN" ws rm "$WS_NAME" --yes --json)"
check_ok "ws rm" "$RM_OUT"

echo "==> Phase 0 local smoke suite completed successfully."
