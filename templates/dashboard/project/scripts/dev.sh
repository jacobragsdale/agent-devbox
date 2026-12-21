#!/usr/bin/env bash
# The preview: FastAPI on 127.0.0.1:8000 and Vite on 0.0.0.0:5173, which proxies /api to FastAPI.
# Stays in the foreground. SIGTERM, Ctrl+C, or either server exiting stops both, with every process they started.
# It starts no process group of its own, so stopping the group it was started in also stops everything.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# First open of a fresh workspace: install the frozen dependencies, offline, from the image.
if [ ! -x "$root/frontend/node_modules/.bin/vp" ] || [ ! -x "$root/backend/.venv/bin/python" ]; then
  adb-app-install "$root"
fi

pids=()

# Every process below $1, deepest first. `vp dev` runs Vite in a child process, and uvicorn's reloader runs the app in one.
descendants() {
  local child
  for child in $(ps -o pid= --ppid "$1" 2>/dev/null); do
    descendants "$child"
    echo "$child"
  done
}

stop() {
  trap - INT TERM EXIT
  local victims=() pid
  for pid in "${pids[@]}"; do
    mapfile -t -O "${#victims[@]}" victims < <(descendants "$pid")
    victims+=("$pid")
  done
  kill -TERM "${victims[@]}" 2>/dev/null || true
  wait || true
}
trap stop INT TERM EXIT

cd "$root/backend"
.venv/bin/python -m uvicorn app.main:app --host 127.0.0.1 --port 8000 --reload --reload-dir app &
pids+=("$!")

cd "$root/frontend"
BASIS_API_URL=http://127.0.0.1:8000 node_modules/.bin/vp dev &
pids+=("$!")

# Return as soon as either server stops; the trap stops the other.
wait -n
