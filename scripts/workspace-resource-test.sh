#!/usr/bin/env bash
# Runs one app workspace's working loop in the development image under a CPU and memory limit, with no network, and
# reports what it used: the first preview (cold start, which includes the first-open install), a page and an API call
# through Vite, a screenshot, stopping the preview, and every check in devbox.toml.
#
#   scripts/workspace-resource-test.sh [--cpus 1] [--memory-mib 1536] [--image adb-apps-dashboard-dev:test]
#                                      [--tree RENDERED_PROJECT] [--out DIR] [--keep]
#
# Without --tree it renders templates/dashboard into the output directory. The image must already exist
# (scripts/template-check.sh builds it). Prints a summary and writes results.json to the output directory, which
# defaults to target-scratch/workspace-<cpus>cpu-<memory>mib. Memory comes from the container's cgroup, sampled every
# 200 ms: `current` is what the limit counts (page cache included), `anon` is process memory, `shmem` is /dev/shm and
# other shared memory. Exit status 1 when a step failed.
#
# Container: adb-template-check-ws-<cpus>cpu-<memory>mib. It and the output directory's workspace are removed at the
# end (the workspace stays with --keep).
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cpus=1
memory=1536
image=adb-apps-dashboard-dev:test
tree=""
out=""
keep=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --cpus) cpus="$2"; shift 2 ;;
    --memory-mib) memory="$2"; shift 2 ;;
    --image) image="$2"; shift 2 ;;
    --tree) tree="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --keep) keep=1; shift ;;
    *) echo "usage: $0 [--cpus N] [--memory-mib N] [--image TAG] [--tree DIR] [--out DIR] [--keep]" >&2; exit 2 ;;
  esac
done
[[ "$cpus" =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "--cpus must be a number" >&2; exit 2; }
[[ "$memory" =~ ^[0-9]+$ ]] || { echo "--memory-mib must be a whole number" >&2; exit 2; }
docker image inspect "$image" >/dev/null 2>&1 || { echo "image $image does not exist; build it first" >&2; exit 2; }

label="${cpus}cpu-${memory}mib"
out="${out:-$repo/target-scratch/workspace-$label}"
mkdir -p "$out"
out="$(realpath "$out")"
work="$out/work"
container="adb-template-check-ws-$label"
sampler_pid=""

# shellcheck disable=SC2329  # run by the EXIT trap below
cleanup() {
  if [ -n "$sampler_pid" ]; then
    kill "$sampler_pid" 2>/dev/null || true
  fi
  docker rm -f "$container" >/dev/null 2>&1 || true
  if [ "$keep" != 1 ] && [ -d "$work" ]; then
    rm -rf "${work:?}"
  fi
}
trap cleanup EXIT

if [ -d "$work" ]; then
  rm -rf "${work:?}"
fi
mkdir -p "$work/.home"
if [ -n "$tree" ]; then
  cp -R "$tree" "$work/repo"
else
  python3 "$repo/templates/render.py" "$repo/templates/dashboard" "$work/repo" >/dev/null
fi
phases="$out/phases.tsv"
samples="$out/samples.tsv"
steps="$out/steps.jsonl"
: > "$phases"
: > "$samples"
: > "$steps"

now() { date +%s.%N; }
# step NAME OK DETAIL SECONDS
step() {
  python3 -c 'import json, sys; print(json.dumps({"name": sys.argv[1], "ok": sys.argv[2] == "true", "detail": sys.argv[3], "seconds": round(float(sys.argv[4]), 2)}))' \
    "$1" "$2" "$3" "$4" >> "$steps"
  printf '  %-28s %-4s %6.1fs  %s\n' "$1" "$([ "$2" = true ] && echo ok || echo FAIL)" "$4" "$3"
}
phase() { printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$phases"; }
in_ws() { docker exec -w /work/repo "$container" "$@"; }
# in_ws_stdin: the same, with this script's stdin passed through (for a heredoc).
in_ws_stdin() { docker exec -i -w /work/repo "$container" "$@"; }
elapsed() { python3 -c 'import sys; print(f"{float(sys.argv[2]) - float(sys.argv[1]):.2f}")' "$1" "$2"; }

docker rm -f "$container" >/dev/null 2>&1 || true
echo "workspace-resource-test: $image, $cpus CPU, $memory MiB, no network"
docker run -d --name "$container" --network none --cpus "$cpus" --memory "${memory}m" --memory-swap "${memory}m" \
  --cap-drop ALL --security-opt no-new-privileges --pids-limit 1024 \
  -v "$work:/work" --entrypoint sleep "$image" infinity >/dev/null

# The container's cgroup, read from the host.
pid="$(docker inspect -f '{{.State.Pid}}' "$container")"
cgroup="/sys/fs/cgroup$(sed -n 's/^0:://p' "/proc/$pid/cgroup")"
[ -r "$cgroup/memory.current" ] || { echo "cannot read $cgroup/memory.current (cgroup v2 needed)" >&2; exit 1; }
python3 - "$cgroup" "$samples" <<'PY' &
import sys, time
cg, out = sys.argv[1], sys.argv[2]
with open(out, "w") as f:
    while True:
        try:
            current = int(open(f"{cg}/memory.current").read())
            stat = dict(line.split() for line in open(f"{cg}/memory.stat"))
            cpu = dict(line.split() for line in open(f"{cg}/cpu.stat"))
        except OSError:
            break
        f.write(f"{time.time():.3f}\t{current}\t{stat['anon']}\t{stat['shmem']}\t{cpu['usage_usec']}\t{cpu.get('throttled_usec', 0)}\n")
        f.flush()
        time.sleep(0.2)
PY
sampler_pid=$!

failed=0
fail_step() { step "$1" false "$2" "$3"; failed=1; }

# 1. Cold start: the first preview of a fresh workspace, through the first-open install, until Vite answers / and
#    proxies /api to FastAPI.
preview_cmd="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["preview"]["command"])' "$work/repo/devbox.toml")"
port="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["preview"].get("port", 5173))' "$work/repo/devbox.toml")"
t0="$(now)"
docker exec -d -w /work/repo -e "PORT=$port" -e "ADB_PREVIEW_PORT=$port" "$container" \
  setsid bash -c 'echo $$ > /work/.preview.pid; exec bash -lc "$0" > /work/preview.log 2>&1' "$preview_cmd"
ready=0
for _ in $(seq 1 600); do
  code="$(in_ws curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/" 2>/dev/null || true)"
  api="$(in_ws curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/api/teams" 2>/dev/null || true)"
  if [[ "$code" =~ ^[23] ]] && [ "$api" = 200 ]; then ready=1; break; fi
  sleep 0.2
done
t1="$(now)"
phase cold_start "$t0" "$t1"
if [ "$ready" = 1 ]; then
  step cold_start true "preview answered / and /api/teams; $(grep -o 'dependencies ready in [0-9]*s' "$work/preview.log" || echo 'no install needed')" "$(elapsed "$t0" "$t1")"
else
  fail_step cold_start "the preview did not become healthy in 120 s; see $out/preview.log" "$(elapsed "$t0" "$t1")"
fi

# 2. Through Vite: the page, and an API value only the backend computes (the frontend has no copy of the data).
t0="$(now)"
if proof="$(in_ws_stdin python3 - "$port" <<'PY' 2>&1
import json, sys, urllib.error, urllib.request
port = sys.argv[1]
def get(url):
    try:
        with urllib.request.urlopen(url, timeout=10) as r:
            return r.status, r.headers.get("content-type", ""), r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers.get("content-type", ""), e.read()
status, ctype, body = get(f"http://127.0.0.1:{port}/")
assert status == 200 and b'id="root"' in body, f"/ answered {status}"
status, ctype, via_vite = get(f"http://127.0.0.1:{port}/api/summary")
assert status == 200 and "json" in ctype, f"/api/summary through Vite answered {status} {ctype}"
status, _, direct = get("http://127.0.0.1:8000/api/summary")
assert status == 200, f"/api/summary from FastAPI answered {status}"
summary = json.loads(via_vite)
assert summary == json.loads(direct), "Vite's /api/summary differs from FastAPI's"
assert summary["synthetic"] is True and summary["as_of"] == "2026-11-30", summary
status, ctype, _ = get(f"http://127.0.0.1:{port}/api/no-such-route")
assert status == 404 and "json" in ctype, f"unknown /api path through Vite answered {status} {ctype}"
print(f"/ is the app; /api/summary through Vite equals FastAPI's (total {summary['total']}, overdue {summary['overdue']}); unknown /api is a JSON 404")
PY
)"; then
  step via_vite true "$proof" "$(elapsed "$t0" "$(now)")"
else
  fail_step via_vite "$(echo "$proof" | tail -n 1)" "$(elapsed "$t0" "$(now)")"
fi

# 3. A screenshot with the project's [screenshot] command, as the helper runs it, then, for comparison only, one with
#    the helper's own Chromium flags (what it does for a project without [screenshot]). A blank PNG of this size is a
#    few KiB, so the second step reports the file's size rather than passing or failing.
shot_cmd="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb")).get("screenshot", {}).get("command", ""))' "$work/repo/devbox.toml")"
t0="$(now)"
if [ -n "$shot_cmd" ] && shot="$(docker exec -w /work/repo -e "ADB_SCREENSHOT_URL=http://127.0.0.1:$port/" \
  -e ADB_SCREENSHOT_OUT=/work/screenshot.png -e ADB_SCREENSHOT_WIDTH=1366 -e ADB_SCREENSHOT_HEIGHT=900 \
  "$container" bash -lc "$shot_cmd" 2>&1)" && [ -s "$work/screenshot.png" ]; then
  t1="$(now)"
  step screenshot true "$(echo "$shot" | tail -n 1)" "$(elapsed "$t0" "$t1")"
else
  t1="$(now)"
  fail_step screenshot "$(echo "${shot:-no [screenshot] command}" | tail -n 1)" "$(elapsed "$t0" "$t1")"
fi
phase screenshot "$t0" "$t1"
cp "$work/screenshot.png" "$out/screenshot.png" 2>/dev/null || true
t0="$(now)"
if in_ws bash -lc "timeout 60 chrome-headless-shell --headless=new --no-sandbox --disable-gpu --disable-dev-shm-usage \
  --window-size=1366,900 --screenshot=/work/screenshot-cli.png http://127.0.0.1:$port/" > "$out/screenshot-cli.log" 2>&1 \
  && [ -s "$work/screenshot-cli.png" ]; then
  cp "$work/screenshot-cli.png" "$out/screenshot-cli.png"
  size="$(stat -c %s "$out/screenshot-cli.png")"
  step screenshot_helper_flags true "info only: $size bytes ($([ "$size" -lt 20000 ] && echo 'blank: the page renders after load' || echo 'not blank; look at it, it may show loading placeholders')); [screenshot] above is $(stat -c %s "$out/screenshot.png" 2>/dev/null || echo 0) bytes" "$(elapsed "$t0" "$(now)")"
else
  step screenshot_helper_flags true "info only: chrome-headless-shell --screenshot failed; see $out/screenshot-cli.log" "$(elapsed "$t0" "$(now)")"
fi
phase screenshot_helper_flags "$t0" "$(now)"
shm_used="$(in_ws df -k /dev/shm | awk 'NR == 2 {print $3}')"

# 4. Stopping the preview: SIGTERM to its leader only must stop every process it started.
t0="$(now)"
leader="$(cat "$work/.preview.pid")"
in_ws kill -TERM "$leader" || true
left=""
for _ in $(seq 1 50); do
  left="$(in_ws ps -eo pid=,stat=,args= | awk '$2 !~ /^Z/ && $3 != "sleep" && $3 != "ps" {print}' || true)"
  [ -z "$left" ] && break
  sleep 0.2
done
if [ -z "$left" ]; then
  step preview_stop true "SIGTERM to the preview stopped Vite, uvicorn and their children" "$(elapsed "$t0" "$(now)")"
else
  fail_step preview_stop "still running: $(echo "$left" | tr '\n' ';' | cut -c1-300)" "$(elapsed "$t0" "$(now)")"
  in_ws kill -KILL -- "-$leader" 2>/dev/null || true
fi
cp "$work/preview.log" "$out/preview.log" 2>/dev/null || true

# 5. Every check in devbox.toml, in order, as the helper runs them.
python3 -c '
import json, sys, tomllib
for check in tomllib.load(open(sys.argv[1], "rb")).get("check", []):
    print(json.dumps([check["name"], check["command"], check.get("timeout_secs", 120)]))' "$work/repo/devbox.toml" > "$out/checks.jsonl"
while IFS= read -r line; do
  name="$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])[0])' "$line")"
  cmd="$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])[1])' "$line")"
  secs="$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])[2])' "$line")"
  log="$out/check-${name// /-}.log"
  t0="$(now)"
  if in_ws timeout "$secs" bash -lc "$cmd" > "$log" 2>&1; then
    t1="$(now)"
    step "check: $name" true "$(tail -n 1 "$log" | cut -c1-120)" "$(elapsed "$t0" "$t1")"
  else
    t1="$(now)"
    fail_step "check: $name" "$(tail -n 1 "$log" | cut -c1-200)" "$(elapsed "$t0" "$t1")"
  fi
  phase "check: $name" "$t0" "$t1"
done < "$out/checks.jsonl"

peak="$(cat "$cgroup/memory.peak" 2>/dev/null || echo 0)"
ooms="$(awk '$1 == "oom_kill" {print $2}' "$cgroup/memory.events" 2>/dev/null || echo 0)"
kill "$sampler_pid" 2>/dev/null || true
wait "$sampler_pid" 2>/dev/null || true
sampler_pid=""

python3 - "$phases" "$samples" "$steps" "$out/results.json" "$cpus" "$memory" "$peak" "$ooms" "${shm_used:-0}" <<'PY'
import json, sys
phases_path, samples_path, steps_path, out, cpus, memory, peak, ooms, shm_kib = sys.argv[1:]
samples = [tuple(float(v) for v in line.split("\t")) for line in open(samples_path) if line.count("\t") == 5]
mib = lambda b: round(b / 1048576)
def window(start, end):
    rows = [s for s in samples if start - 0.2 <= s[0] <= end + 0.2]
    if not rows:
        return {}
    cpu = (rows[-1][4] - rows[0][4]) / 1e6
    wall = max(rows[-1][0] - rows[0][0], 0.001)
    return {
        "peak_current_mib": mib(max(r[1] for r in rows)),
        "peak_anon_mib": mib(max(r[2] for r in rows)),
        "peak_shmem_mib": mib(max(r[3] for r in rows)),
        "cpu_seconds": round(cpu, 1),
        "cpu_busy": round(cpu / wall, 2),
        "throttled_seconds": round((rows[-1][5] - rows[0][5]) / 1e6, 1),
    }
phases = {}
for line in open(phases_path):
    name, start, end = line.rstrip("\n").split("\t")
    phases[name] = window(float(start), float(end))
results = {
    "cpus": float(cpus),
    "memory_mib": int(memory),
    "memory_peak_mib": mib(int(peak)),
    "peak_anon_mib": mib(max((s[2] for s in samples), default=0)),
    "peak_shmem_mib": mib(max((s[3] for s in samples), default=0)),
    "dev_shm_used_kib_after_screenshots": int(shm_kib),
    "oom_kills": int(ooms),
    "steps": [json.loads(line) for line in open(steps_path)],
    "phases": phases,
}
json.dump(results, open(out, "w"), indent=2)
print(f"\n  memory.peak {results['memory_peak_mib']} MiB of {memory} MiB (page cache included); "
      f"peak anon {results['peak_anon_mib']} MiB; peak shmem {results['peak_shmem_mib']} MiB; "
      f"/dev/shm used after screenshots {shm_kib} KiB; OOM kills {ooms}")
for name, p in phases.items():
    if p:
        print(f"  {name:28} peak {p['peak_current_mib']:5} MiB (anon {p['peak_anon_mib']:4}), "
              f"cpu {p['cpu_seconds']:5}s busy {p['cpu_busy']:4}, throttled {p['throttled_seconds']}s")
PY
echo "  results: $out/results.json"
exit "$failed"
