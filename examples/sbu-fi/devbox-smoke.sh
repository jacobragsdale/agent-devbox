#!/usr/bin/env bash
set -euo pipefail

# Tier A (FI Data API) devbox smoke check.
# Proves non-root runtime, clean workspace dirs, zero DB credentials, and core Python tooling.

echo "[sbu-fi smoke] checking identity and privilege boundaries..."
test "$(id -u)" -eq 1000
test "$(id -g)" -eq 1000
if command -v sudo >/dev/null 2>&1; then
  echo "FAIL: sudo must not be installed in devbox images" >&2
  exit 1
fi

echo "[sbu-fi smoke] checking environment and workspace layout..."
test "${HOME:-}" = "/work/.home"
test -x /usr/sbin/sshd
command -v uv >/dev/null
command -v python3 >/dev/null
command -v git >/dev/null

if test -d /run/secrets/sbu && test -n "$(ls -A /run/secrets/sbu 2>/dev/null || true)"; then
  echo "FAIL: Tier A (api) image must not have static DB secrets mounted under /run/secrets/sbu" >&2
  exit 1
fi

if test -w /work/repo; then
  probe="/work/repo/.smoke-$$"
  touch "${probe:?}"
  rm -f "${probe:?}"
fi

echo "[sbu-fi smoke] checking Python packages..."
python3 - <<'PY'
import httpx, pandas, polars, duckdb
print(f"python ok: httpx={httpx.__version__} pandas={pandas.__version__} polars={polars.__version__} duckdb={duckdb.__version__}")
PY

echo "[sbu-fi smoke] PORT: add read-only FI Data API /health or catalog probe when running inside AKS."
echo "[sbu-fi smoke] PASS"
