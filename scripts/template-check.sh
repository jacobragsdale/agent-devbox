#!/usr/bin/env bash
# End-to-end check of templates/dashboard with real builds: the development image, the runtime image every release
# shares, an app's preview loop, the release recipe, the image it makes, and the recipe's refusals.
#
#   scripts/template-check.sh [--keep]
#
#   (a) render the template as the server does, and hold the result to the save rules (count, size, paths, secrets)
#   (b) in the development image, with no network, 1 CPU and 1536 MiB: first-open install, preview, a page and an API
#       value through Vite, a screenshot, stopping the preview, every perch.toml check (scripts/preview-test.sh)
#   (c) commit the rendered tree to a scratch bare repository and build it with pipeline/local-build.sh, as the home
#       lab does; validate status.json, evidence.json and that image.tar is an OCI archive whose SHA-256 matches
#   (d) run the image read-only, with no network, as UID 10001: /healthz, an /api route, a deep link, a JSON 404
#   (e) change a frozen file: the recipe must refuse before it installs anything
#   (f) a probe: once as a postinstall script (refused with the frozen file it changes), once in the app's own code
#       (vite.config.ts and a pytest hook), to record what app code can see while the recipe builds it
#
# Needs: docker with buildx, python3, git, and the Basis UI tarball named in templates/dashboard/vendor.sha256, from
# PERCH_BASIS_UI_TGZ or target-scratch/vendor/. Builds run one at a time on one bounded buildx builder,
# perch-template-check-builder (4 GiB, 2 CPUs; its container is buildx_buildkit_perch-template-check-builder0). Scratch is
# target-scratch/template-check/, replaced on every run; logs, evidence, screenshots and summary.json stay there.
#
# It creates, and removes at the end by exact name: images perch-apps-dashboard-dev:test,
# perch-apps-dashboard-runtime:test and perch-app-recipe-test:<release>, containers perch-template-check-*, and the builder. --keep leaves the images and the
# builder for a quicker second run, and for scripts/apps-cluster-e2e.py, which needs both images. Exit status 1 when any step failed.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo" # buildx bake asks before it reads outside the current directory
keep=0
[ "${1:-}" = "--keep" ] && keep=1

template="$repo/templates/dashboard"
scratch="$repo/target-scratch/template-check"
builder=perch-template-check-builder
dev_image=perch-apps-dashboard-dev:test
runtime_image=perch-apps-dashboard-runtime:test
release="tc$(date +%s)"
recipe_image="perch-app-recipe-test:$release"
run_container="perch-template-check-run-$release"
app_id=tcheck000001
vendor_name="$(awk '{print $2}' "$template/vendor.sha256")"
tgz="${PERCH_BASIS_UI_TGZ:-$repo/target-scratch/vendor/$vendor_name}"
[ -f "$tgz" ] || { echo "template-check: Basis UI tarball not found at $tgz; set PERCH_BASIS_UI_TGZ" >&2; exit 2; }
tgz="$(realpath "$tgz")"
template_version="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["version"])' "$template/template.toml")"

mkdir -p "$repo/target-scratch"
exec 9> "$repo/target-scratch/template-check.lock"
flock -n 9 || { echo "template-check: another run holds target-scratch/template-check.lock" >&2; exit 2; }

created_builder=0
# shellcheck disable=SC2329  # run by the EXIT trap below
cleanup() {
  docker rm -f "$run_container" >/dev/null 2>&1 || true
  docker rm -f "perch-template-check-smoke-$release" "perch-template-check-smoke-$release-probe" >/dev/null 2>&1 || true
  docker image rm "$recipe_image" >/dev/null 2>&1 || true
  if [ "$keep" != 1 ]; then
    docker image rm "$dev_image" "$runtime_image" >/dev/null 2>&1 || true
    if [ "$created_builder" = 1 ]; then
      docker buildx rm "$builder" >/dev/null 2>&1 || true
    fi
  fi
  if [ -f "$scratch/build/image.tar" ] && [ "$keep" != 1 ]; then
    rm -f "${scratch:?}/build/image.tar"
  fi
}
trap cleanup EXIT

if [ -d "$scratch" ]; then
  rm -rf "${scratch:?}"
fi
mkdir -p "$scratch"
results="$scratch/steps.jsonl"
: > "$results"
failed=0
now() { date +%s.%N; }
elapsed() { python3 -c 'import sys; print(f"{float(sys.argv[2]) - float(sys.argv[1]):.1f}")' "$1" "$2"; }
# result STEP OK SECONDS DETAIL
result() {
  python3 -c 'import json, sys; print(json.dumps({"step": sys.argv[1], "ok": sys.argv[2] == "true", "seconds": float(sys.argv[3]), "detail": sys.argv[4]}))' \
    "$1" "$2" "$3" "$4" >> "$results"
  printf '%-34s %-4s %7ss  %s\n' "$1" "$([ "$2" = true ] && echo ok || echo FAIL)" "$3" "$4"
  [ "$2" = true ] || failed=1
}

echo "template-check: templates/dashboard $template_version, release $release, scratch $scratch"

# The builder: one, bounded, used for every build below.
if ! docker buildx inspect "$builder" >/dev/null 2>&1; then
  # PORT: mirror moby/buildkit.
  docker buildx create --name "$builder" --driver docker-container \
    --driver-opt "image=moby/buildkit:v0.34.0@sha256:b059f8d7226d0b326bc871af489a5dddf65e36af4d20d14251b072974d9ee87c" \
    --driver-opt memory=4g --driver-opt cpu-period=100000 --driver-opt cpu-quota=200000 --bootstrap \
    > "$scratch/builder.log" 2>&1
  created_builder=1
fi

# --- the development image ------------------------------------------------------------------------------------------
mkdir -p "$scratch/vendor"
cp "$tgz" "$scratch/vendor/$vendor_name"
old_dev="$(docker image inspect -f '{{.Id}}' "$dev_image" 2>/dev/null || true)"
t0="$(now)"
if REPO="$repo" VENDOR_DIR="$scratch/vendor" TAG="$dev_image" docker buildx bake --builder "$builder" \
  -f "$repo/examples/apps-dashboard/docker-bake.hcl" --progress=plain --load dev > "$scratch/dev-image.log" 2>&1; then
  size="$(docker image inspect -f '{{.Size}}' "$dev_image" | awk '{printf "%.2f GB", $1 / 1e9}')"
  result dev_image true "$(elapsed "$t0" "$(now)")" "$dev_image, $size; offline install inside the build: $(grep -o 'dependencies ready in [0-9]*s' "$scratch/dev-image.log" | tail -n 1)"
else
  result dev_image false "$(elapsed "$t0" "$(now)")" "see $scratch/dev-image.log"
  exit 1
fi
new_dev="$(docker image inspect -f '{{.Id}}' "$dev_image")"
# The image this script built last time, now untagged: remove it by ID.
if [ -n "$old_dev" ] && [ "$old_dev" != "$new_dev" ] && \
  [ -z "$(docker image inspect -f '{{join .RepoTags ","}}' "$old_dev" 2>/dev/null)" ]; then
  docker image rm "$old_dev" >/dev/null 2>&1 || true
fi

# --- the runtime image ----------------------------------------------------------------------------------------------
t0="$(now)"
if REPO="$repo" RUNTIME_TAG="$runtime_image" docker buildx bake --builder "$builder" \
  -f "$repo/examples/apps-dashboard/docker-bake.hcl" --progress=plain --load runtime > "$scratch/runtime-image.log" 2>&1 &&
  detail="$(docker run --rm --name "$run_container" --network none --read-only --cap-drop ALL "$runtime_image" \
    python -c 'import os, shutil, sys, fastapi, uvicorn; assert not any(map(shutil.which, ("pip", "node", "uv"))); print("Python", sys.version.split()[0], "with the packages, no pip or Node, UID", os.getuid())')"; then
  size="$(docker image inspect -f '{{.Size}}' "$runtime_image" | awk '{printf "%.0f MB", $1 / 1e6}')"
  result runtime_image true "$(elapsed "$t0" "$(now)")" "$runtime_image, $size; $detail"
else
  result runtime_image false "$(elapsed "$t0" "$(now)")" "see $scratch/runtime-image.log"
fi

# --- (a) render -----------------------------------------------------------------------------------------------------
t0="$(now)"
python3 "$template/../render.py" "$template" "$scratch/app" >/dev/null
python3 "$template/../render.py" "$template" "$scratch/app-quoted" --name 'Ops "Q4" <b>\ board' --slug ops-q4 \
  --purpose 'Uses "quotes", <tags> and back\slashes.' >/dev/null
if detail="$(python3 - "$scratch/app" "$scratch/app-quoted" "$template" <<'PY' 2>&1
import hashlib, json, pathlib, re, sys, tomllib
root, quoted, template = (pathlib.Path(p) for p in sys.argv[1:])
# crates/source/src/validate.rs and crates/protocol/src/apps.rs, mirrored.
max_files, max_file, max_total = 600, 512 * 1024, 12 * 1024 * 1024
denied_dirs = {".git", "node_modules", "dist", "build", ".venv", "venv", "__pycache__", ".pytest_cache", ".ruff_cache",
               ".mypy_cache", ".perch", "test-results", "playwright-report", "coverage"}
denied_suffixes = (".pem", ".key", ".pfx", ".p12", ".kdbx", ".sqlite", ".sqlite3", ".db", ".parquet", ".xlsx", ".xls",
                   ".zip", ".tar", ".gz", ".tgz", ".7z", ".exe", ".dll", ".so", ".pyc", ".log")
patterns = [r"-----BEGIN (?:[A-Z]+ )?PRIVATE KEY(?: BLOCK)?-----", r"\bgh[pousr]_[A-Za-z0-9]{36,}\b",
            r"\bgithub_pat_[A-Za-z0-9_]{22,}\b", r"\bAKIA[0-9A-Z]{16}\b", r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
            r"\bAIza[0-9A-Za-z_-]{35}\b", r"\bsk-(?:ant-)?[A-Za-z0-9_-]{32,}\b", r"(?i)\bAccountKey=[A-Za-z0-9+/]{40,}={0,2}",
            r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b", r"\bglpat-[A-Za-z0-9_-]{20,}\b",
            r"\bnpm_[A-Za-z0-9]{36}\b", r"\b[rs]k_live_[0-9A-Za-z]{24,}\b",
            r"(?i)\bSharedAccessKey=[A-Za-z0-9+/]{40,}={0,2}"]
generic = [r"(?i)\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqps?|mssql|sqlserver)://[^\s:/@]+:[^\s/@]{6,}@",
           r"""(?i)\b(?:password|passwd|pwd|secret|api[_-]?key|access[_-]?token|client[_-]?secret)\b\s*[:=]\s*["'][^"'\s]{12,}["']"""]
markers = ("example", "changeme", "change-me", "change_me", "placeholder", "your-", "your_", "<", "${", "{{", "xxxx",
           "****", "redacted", "dummy", "process.env", "os.environ", "import.meta.env")
problems = []
files = [p for p in root.rglob("*") if p.is_file()]
total = 0
for p in files:
    rel = p.relative_to(root).as_posix()
    data = p.read_bytes()
    total += len(data)
    parts = rel.lower().split("/")
    if len(data) > max_file:
        problems.append(f"{rel} is {len(data)} bytes")
    if parts[0] == ".github" or any(d in denied_dirs for d in parts[:-1]):
        problems.append(f"{rel} is under a directory saves refuse")
    name = parts[-1]
    if name == ".env" or (name.startswith(".env.") and name != ".env.example") or name in (".npmrc.local", ".netrc"):
        problems.append(f"{rel} is a file name saves refuse")
    if name.endswith(denied_suffixes):
        problems.append(f"{rel} has a suffix saves refuse")
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        problems.append(f"{rel} is not UTF-8")
        continue
    if "\0" in text:
        problems.append(f"{rel} holds a NUL byte")
    for pattern in patterns:
        if re.search(pattern, text):
            problems.append(f"{rel} matches the secret pattern {pattern[:30]}")
    for pattern in generic:
        for match in re.finditer(pattern, text):
            if not any(m in match.group(0).lower() for m in markers):
                problems.append(f"{rel} matches the credential pattern {pattern[:30]}")
    if re.search(r"\{\{app_(name|slug|purpose)\}\}", text):
        problems.append(f"{rel} still holds a placeholder")
if len(files) > max_files:
    problems.append(f"{len(files)} files")
if total > max_total:
    problems.append(f"{total} bytes in all")
manifest = tomllib.loads((template / "template.toml").read_text())
for path in manifest["frozen"]:
    if (root / path).read_bytes() != (template / "project" / path).read_bytes():
        problems.append(f"frozen {path} differs from the template")
# A name with quotes, angle brackets and a backslash lands in JSON files only, and they still parse.
for path in ("frontend/src/app.json", "backend/app/app.json"):
    if json.loads((quoted / path).read_text())["name"] != 'Ops "Q4" <b>\\ board':
        problems.append(f"{path} does not hold the quoted name intact")
if problems:
    raise SystemExit("; ".join(problems[:10]))
largest = max(files, key=lambda p: p.stat().st_size)
print(f"{len(files)} files, {total // 1024} KiB in all, largest {largest.relative_to(root)} "
      f"{largest.stat().st_size // 1024} KiB; no refused path, suffix, secret pattern or placeholder; "
      f"a quoted name stays valid JSON")
PY
)"; then
  result a_render true "$(elapsed "$t0" "$(now)")" "$detail"
else
  result a_render false "$(elapsed "$t0" "$(now)")" "$(echo "$detail" | tail -n 1)"
fi

# --- (b) the preview loop -----------------------------------------------------------------------------------------
t0="$(now)"
if "$repo/scripts/preview-test.sh" --cpus 1 --memory-mib 1536 --image "$dev_image" --tree "$scratch/app" \
  --out "$scratch/preview" > "$scratch/preview.log" 2>&1; then
  ok=true
else
  ok=false
fi
detail="$(python3 - "$scratch/preview/results.json" <<'PY' 2>/dev/null || echo "see $scratch/preview.log"
import json, sys
r = json.load(open(sys.argv[1]))
steps = {s["name"]: s for s in r["steps"]}
failed = [s["name"] for s in r["steps"] if not s["ok"]]
checks = sum(s["seconds"] for n, s in steps.items() if n.startswith("check: "))
print(f"cold start {steps['cold_start']['seconds']}s, screenshot {steps['screenshot']['seconds']}s, checks {checks:.1f}s; "
      f"memory.peak {r['memory_peak_mib']} MiB, peak anon {r['peak_anon_mib']} MiB, peak shmem {r['peak_shmem_mib']} MiB, "
      f"OOM kills {r['oom_kills']}" + (f"; FAILED: {', '.join(failed)}" if failed else ""))
PY
)"
result b_preview "$ok" "$(elapsed "$t0" "$(now)")" "$detail"

# --- (c) release build through local-build.sh ------------------------------------------------------------------------
t0="$(now)"
src="$scratch/src"
cp -R "$scratch/app" "$src"
export GIT_AUTHOR_NAME="Template Check" GIT_AUTHOR_EMAIL="template-check@example.com"
export GIT_COMMITTER_NAME="Template Check" GIT_COMMITTER_EMAIL="template-check@example.com"
git -C "$src" init -q -b main
git -C "$src" add -A
git -C "$src" commit -q -m "Rendered templates/dashboard $template_version"
git clone -q --bare "$src" "$scratch/app.git"
commit="$(git -C "$scratch/app.git" rev-parse HEAD)"
mkdir -p "$scratch/build"
python3 - "$scratch/build/request.json" "$release" "$app_id" "$commit" "$template_version" "$scratch/app.git" "$scratch/build" <<'PY'
import json, sys
out, release, app, commit, version, repo_path, build_dir = sys.argv[1:]
json.dump({"release_id": release, "app_id": app, "repo_id": 1001, "source_commit": commit, "template_version": version,
           "repo_path": repo_path, "build_dir": build_dir, "run_id": 7, "run_attempt": 1}, open(out, "w"))
PY
if PERCH_BASIS_UI_TGZ="$tgz" PERCH_BUILDX_BUILDER="$builder" PERCH_IMAGE_TAG="$recipe_image" PERCH_KEEP_IMAGE=1 \
  PERCH_SMOKE_CONTAINER="perch-template-check-smoke-$release" \
  "$repo/pipeline/local-build.sh" "$scratch/build/request.json" > "$scratch/build/build.log" 2>&1; then
  build_ok=true
else
  build_ok=false
fi
build_seconds="$(elapsed "$t0" "$(now)")"
if detail="$(python3 - "$scratch/build" "$release" "$app_id" "$commit" <<'PY' 2>&1
import hashlib, json, pathlib, sys, tarfile
build, release, app, commit = sys.argv[1:]
build = pathlib.Path(build)
status = json.loads((build / "status.json").read_text())
assert status["state"] == "succeeded", f"status.json says {status}"
assert status["run_id"] == 7 and status["run_attempt"] == 1, status
evidence = json.loads((build / "evidence.json").read_text())
types = {"app_id": str, "release_id": str, "repo_id": int, "source_commit": str, "recipe_version": str,
         "pipeline_commit": str, "run_id": int, "run_attempt": int, "image_tar_sha256": str, "checks": list}
assert set(evidence) == set(types), f"evidence keys {sorted(evidence)}"
for key, kind in types.items():
    assert isinstance(evidence[key], kind) and not isinstance(evidence[key], bool), f"evidence {key} is not {kind}"
want = {"app_id": app, "release_id": release, "repo_id": 1001, "source_commit": commit, "run_id": 7, "run_attempt": 1}
for key, value in want.items():
    assert evidence[key] == value, f"evidence {key} is {evidence[key]!r}, wanted {value!r}"
for check in evidence["checks"]:
    assert set(check) <= {"name", "passed", "detail"} and check["passed"], f"check {check}"
digest = hashlib.sha256((build / "image.tar").read_bytes()).hexdigest()
assert evidence["image_tar_sha256"] == digest, "image_tar_sha256 does not match image.tar"
# An OCI image layout archive: oci-layout, index.json, and every blob present with the digest it is named by.
with tarfile.open(build / "image.tar") as tar:
    names = set(tar.getnames())
    read = lambda name: tar.extractfile(name).read()
    assert json.loads(read("oci-layout"))["imageLayoutVersion"] == "1.0.0"
    index = json.loads(read("index.json"))
    assert index["mediaType"] == "application/vnd.oci.image.index.v1+json" and len(index["manifests"]) == 1
    descriptor = index["manifests"][0]
    assert descriptor["mediaType"] == "application/vnd.oci.image.manifest.v1+json", descriptor["mediaType"]
    def blob(d):
        algo, hexd = d["digest"].split(":")
        data = read(f"blobs/{algo}/{hexd}")
        assert hashlib.sha256(data).hexdigest() == hexd and len(data) == d["size"], f"blob {d['digest']} is wrong"
        return data
    manifest = json.loads(blob(descriptor))
    config = json.loads(blob(manifest["config"]))
    for layer in manifest["layers"]:
        assert layer["mediaType"] == "application/vnd.oci.image.layer.v1.tar+gzip", layer["mediaType"]
        blob(layer)
    cfg = config["config"]
    assert cfg.get("User") == "10001:10001", cfg.get("User")
    assert "8000/tcp" in cfg.get("ExposedPorts", {}), cfg.get("ExposedPorts")
print(f"status succeeded; evidence matches the request ({len(evidence['checks'])} checks passed, recipe "
      f"{evidence['recipe_version']}, pipeline {evidence['pipeline_commit'][:12]}); image.tar "
      f"{(build / 'image.tar').stat().st_size // 1048576} MiB is an OCI layout, sha256 {digest[:12]}, "
      f"{len(manifest['layers'])} layers, user 10001, port 8000")
PY
)" && [ "$build_ok" = true ]; then
  result c_recipe_build true "$build_seconds" "$detail"
else
  result c_recipe_build false "$build_seconds" "$(echo "$detail" | tail -n 1); see $scratch/build/build.log"
fi

# --- (d) the release image, as the deployer runs it ------------------------------------------------------------------
t0="$(now)"
if docker image inspect "$recipe_image" >/dev/null 2>&1 && docker run -d --name "$run_container" --network none \
  --read-only --tmpfs /tmp:size=16m --user 10001:10001 --cap-drop ALL --security-opt no-new-privileges \
  --memory 256m --pids-limit 128 "$recipe_image" >/dev/null && detail="$(docker exec -i "$run_container" python3 - <<'PY' 2>&1
import json, os, shutil, time, urllib.error, urllib.request
def get(path, method="GET"):
    request = urllib.request.Request("http://127.0.0.1:8000" + path, method=method)
    try:
        with urllib.request.urlopen(request, timeout=5) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()
started = time.monotonic()
while True:
    try:
        if get("/healthz")[0] == 200:
            break
    except OSError:
        pass
    assert time.monotonic() - started < 30, "not ready in 30 s"
    time.sleep(0.1)
ready = time.monotonic() - started
status, headers, body = get("/healthz")
assert json.loads(body) == {"status": "ok", "app": "milestone-monitor"}, body
status, headers, body = get("/api/summary")
summary = json.loads(body)
assert status == 200 and summary["total"] == 74 and summary["synthetic"] is True, (status, body[:200])
status, headers, body = get("/api/milestones?team=Operations")
assert status == 200 and len(json.loads(body)) > 0, (status, body[:200])
status, headers, body = get("/milestones/MS-1001")
assert status == 200 and b'id="root"' in body and "text/html" in headers.get("content-type", ""), status
asset = next(p for p in os.listdir("/app/frontend/dist/assets") if p.endswith(".js"))
status, headers, body = get(f"/assets/{asset}")
assert status == 200 and "immutable" in headers.get("cache-control", ""), (status, headers.get("cache-control"))
status, headers, body = get("/api/no-such-route")
assert status == 404 and headers.get("content-type", "").startswith("application/problem+json"), (status, headers)
status, _, _ = get("/api/summary", method="POST")
assert status in (404, 405), f"POST answered {status}"
assert os.getuid() == 10001, os.getuid()
for tool in ("node", "npm", "pnpm", "uv", "pip", "gcc", "cc", "make", "git", "curl"):
    assert shutil.which(tool) is None, f"{tool} is in the image"
for path in ("/app/backend/app/probe", "/tmp/../app/x"):
    try:
        open(path, "w").close()
        raise AssertionError(f"{path} is writable")
    except OSError:
        pass
open("/tmp/ok", "w").close()
print(f"ready in {ready:.1f}s; /healthz, /api/summary (total 74), a deep link (the app's HTML), an immutable asset, "
      "a JSON 404 for an unknown /api path, POST refused; UID 10001; no node/npm/pnpm/uv/pip/compiler/git/curl; "
      "only /tmp writable")
PY
)"; then
  mem="$(docker stats --no-stream --format '{{.MemUsage}}' "$run_container" | cut -d/ -f1 | tr -d ' ')"
  size="$(docker image inspect -f '{{.Size}}' "$recipe_image" | awk '{printf "%d MB", $1 / 1e6}')"
  result d_release_image true "$(elapsed "$t0" "$(now)")" "$detail; image $size, $mem in use after the probes"
else
  docker logs "$run_container" > "$scratch/run.log" 2>&1 || true
  result d_release_image false "$(elapsed "$t0" "$(now)")" "$(echo "${detail:-the image did not start}" | tail -n 1)"
fi
docker rm -f "$run_container" >/dev/null 2>&1 || true

# --- (e) a changed frozen file --------------------------------------------------------------------------------------
recipe() {
  # recipe TREE OUT [RELEASE-SUFFIX]
  PERCH_BASIS_UI_TGZ="$tgz" PERCH_BUILDX_BUILDER="$builder" PERCH_TEMPLATE_VERSION="$template_version" \
    PERCH_SMOKE_CONTAINER="perch-template-check-smoke-$release$3" PERCH_IMAGE_TAG="perch-app-recipe-test:$release$3" \
    "$repo/pipeline/recipe/build.sh" "$1" "$app_id" "$release$3" 1001 "$commit" 8 1 local "$2" > "$2.log" 2>&1
}
last_check() {
  python3 -c '
import json, sys
c = json.load(open(sys.argv[1]))["checks"][-1]
print(c["name"], "passed" if c["passed"] else "failed", c.get("detail", ""))' "$1/evidence.json" 2>/dev/null || echo "no evidence.json"
}
t0="$(now)"
cp -R "$scratch/app" "$scratch/frozen-tree"
python3 - "$scratch/frozen-tree/backend/pyproject.toml" <<'PY'
import sys
path = sys.argv[1]
before = open(path).read()
text = before.replace('"uvicorn==0.58.0",', '"uvicorn==0.58.0",\n    "requests==2.33.1",')
assert text != before, "pyproject.toml has no uvicorn==0.58.0 line to change"
open(path, "w").write(text)
PY
if recipe "$scratch/frozen-tree" "$scratch/frozen" -frozen; then
  result e_frozen_refused false "$(elapsed "$t0" "$(now)")" "the recipe built a tree with a changed backend/pyproject.toml"
else
  last="$(last_check "$scratch/frozen")"
  if [[ "$last" == "frozen_files failed"* ]] && grep -q 'backend/pyproject.toml: FAILED' "$scratch/frozen/build-frozen_files.log"; then
    result e_frozen_refused true "$(elapsed "$t0" "$(now)")" "refused at frozen_files, before any install: 'backend/pyproject.toml: FAILED'"
  else
    result e_frozen_refused false "$(elapsed "$t0" "$(now)")" "failed, but not at frozen_files: $last"
  fi
fi

# --- (f) what app code sees during the build -------------------------------------------------------------------------
probe_dir="$repo/pipeline/probe"
t0="$(now)"
# (f1) as a postinstall script: package.json is frozen, so the recipe refuses the tree before anything runs.
cp -R "$scratch/app" "$scratch/postinstall-tree"
cp "$probe_dir/probe.cjs" "$scratch/postinstall-tree/frontend/probe.cjs"
python3 - "$scratch/postinstall-tree/frontend/package.json" <<'PY'
import json, sys
path = sys.argv[1]
pkg = json.load(open(path))
pkg["scripts"]["postinstall"] = "node probe.cjs postinstall"
json.dump(pkg, open(path, "w"), indent=2)
PY
if recipe "$scratch/postinstall-tree" "$scratch/postinstall" -postinstall; then
  result f1_postinstall false "$(elapsed "$t0" "$(now)")" "the recipe built a tree with a postinstall script"
else
  seen="$(cat "$scratch"/postinstall/build-*.log | grep -c 'PERCH-PROBE' || true)"
  last="$(last_check "$scratch/postinstall")"
  if [ "$seen" = 0 ] && [[ "$last" == "frozen_files failed"* ]]; then
    result f1_postinstall true "$(elapsed "$t0" "$(now)")" "refused at frozen_files (package.json changed); the probe printed nothing, so it never ran"
  else
    result f1_postinstall false "$(elapsed "$t0" "$(now)")" "last check: $last; probe lines: $seen"
  fi
fi
# (f2) in the app's own code, which the recipe does run: vite.config.ts (tests and build) and a pytest hook.
t0="$(now)"
cp -R "$scratch/app" "$scratch/probe-tree"
cp "$probe_dir/probe.cjs" "$scratch/probe-tree/frontend/probe.cjs"
printf '\n// template-check probe\nawait import(/* @vite-ignore */ ["node:child_process"].join("")).then((cp) =>\n  process.stdout.write(cp.execFileSync("node", ["probe.cjs", process.argv.slice(2).join("-") || "vite"], { encoding: "utf8" })),\n);\n' \
  >> "$scratch/probe-tree/frontend/vite.config.ts"
cp "$probe_dir/conftest.py" "$scratch/probe-tree/backend/tests/conftest.py"
# New bytes in every run: a build that comes from the cache of a kept builder prints nothing.
printf '\n// %s\n' "$release" >> "$scratch/probe-tree/frontend/vite.config.ts"
printf '\n# %s\n' "$release" >> "$scratch/probe-tree/backend/tests/conftest.py"
if recipe "$scratch/probe-tree" "$scratch/probe" -probe; then
  probe_ok=true
else
  probe_ok=false
fi
grep -h 'PERCH-PROBE' "$scratch"/probe/build-*.log | sed -e 's/^#[0-9]* [0-9.]* //' | sort -u > "$scratch/probe-report.txt" || true
lines="$(wc -l < "$scratch/probe-report.txt")"
net="$(grep -E 'tcp|dns' "$scratch/probe-report.txt" | sed 's/^PERCH-PROBE //' | sort -u | tr '\n' ';' | cut -c1-400 || true)"
secrets="$(grep 'secret-like env' "$scratch/probe-report.txt" | sed 's/^PERCH-PROBE //' | sort -u | tr '\n' ';' || true)"
if [ "$probe_ok" = true ] && [ "$lines" -gt 0 ] && ! grep -Eq '(tcp|dns) [^:]+:[0-9]*: connected|dns [a-z.]+: [0-9]' "$scratch/probe-report.txt"; then
  result f2_probe_in_app_code true "$(elapsed "$t0" "$(now)")" "$lines probe lines (probe-report.txt); no DNS, no TCP: $net $secrets"
else
  result f2_probe_in_app_code false "$(elapsed "$t0" "$(now)")" "build $probe_ok, $lines probe lines: $net $secrets"
fi

python3 - "$results" "$scratch/summary.json" <<'PY'
import json, sys
steps = [json.loads(line) for line in open(sys.argv[1])]
json.dump({"ok": all(s["ok"] for s in steps), "steps": steps}, open(sys.argv[2], "w"), indent=2)
PY
echo "template-check: $([ "$failed" = 0 ] && echo passed || echo FAILED); summary $scratch/summary.json"
exit "$failed"
