#!/usr/bin/env bash
set -euo pipefail

# Tier B (Risk legacy read-only service account) devbox smoke check.
# Proves non-root runtime, ODBC runtime availability, and safe /run/secrets/sbu/ handling.

echo "[sbu-risk smoke] checking identity and privilege boundaries..."
test "$(id -u)" -eq 1000
test "$(id -g)" -eq 1000
if command -v sudo >/dev/null 2>&1; then
  echo "FAIL: sudo must not be installed in devbox images" >&2
  exit 1
fi

echo "[sbu-risk smoke] checking environment and runtime tools..."
test "${HOME:-}" = "/work/.home"
test -x /usr/sbin/sshd
command -v uv >/dev/null
command -v python3 >/dev/null
command -v odbcinst >/dev/null

if test -w /work/repo; then
  probe="/work/repo/.smoke-$$"
  touch "${probe:?}"
  rm -f "${probe:?}"
fi

echo "[sbu-risk smoke] checking /run/secrets/sbu read-only contract..."
if test -d /run/secrets/sbu; then
  if test -w /run/secrets/sbu; then
    echo "FAIL: /run/secrets/sbu must be mounted read-only" >&2
    exit 1
  fi
  # Never print secret contents in smoke logs; only verify expected file presence.
  echo "[sbu-risk smoke] /run/secrets/sbu exists and is read-only."
else
  echo "[sbu-risk smoke] /run/secrets/sbu not mounted (offline build smoke mode)."
fi

echo "[sbu-risk smoke] checking Python packages..."
python3 - <<'PY'
import pandas, sqlalchemy
print(f"python ok: pandas={pandas.__version__} sqlalchemy={sqlalchemy.__version__}")
PY

echo "[sbu-risk smoke] PORT: add read-only SELECT 1 probe via mounted /run/secrets/sbu/ credentials inside AKS."
echo "[sbu-risk smoke] PASS"
