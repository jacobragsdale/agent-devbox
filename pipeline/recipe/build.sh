#!/usr/bin/env bash
# Builds one release of an app made from the dashboard template, smoke-tests the image, and writes the build's two
# outputs: image.tar (an OCI image layout archive) and evidence.json (BuildEvidence in crates/protocol/src/apps.rs).
#
#   build.sh SRC_DIR APP_ID RELEASE_ID REPO_ID SOURCE_COMMIT RUN_ID RUN_ATTEMPT PIPELINE_COMMIT OUT_DIR
#
# SRC_DIR is the app's tree at SOURCE_COMMIT and nothing else. Nothing in it decides how it is built: the recipe, its
# ignore file and the frozen file list come from this repository. The app's code runs only inside BuildKit steps with
# no network and no secrets, and in the smoke-test container, which has no network either.
#
# Environment:
#   PERCH_BASIS_UI_TGZ       required: the Basis UI tarball. Its SHA-256 must match templates/<template>/vendor.sha256.
#   PERCH_TEMPLATE_VERSION   the app's template version; must equal the version in template.toml (default: that version).
#   PERCH_BUILDX_BUILDER     an existing docker-container buildx builder to use. Without it, a fresh one is created for
#                          this build and removed afterwards, so no cache is shared with any other build.
#   PERCH_BUILD_MEMORY       memory cap of the builder this script creates (default 4g); PERCH_BUILD_CPUS its CPUs (2).
#   PERCH_IMAGE_TAG          tag for the image loaded for the smoke test (default perch-app-build:RELEASE_ID).
#   PERCH_KEEP_IMAGE=1       keep that tag after the smoke test; by default it is removed.
#   PERCH_SMOKE_CONTAINER    name of the smoke-test container (default perch-smoke-RELEASE_ID-RUN_ATTEMPT).
#   PERCH_NPM_REGISTRY, PERCH_UV_INDEX_URL   PORT: the internal npm and PyPI mirrors.
#   PERCH_BUILDKIT_IMAGE     PORT: the BuildKit image for a builder this script creates.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"

if [ "$#" -ne 9 ]; then
  echo "usage: $0 SRC_DIR APP_ID RELEASE_ID REPO_ID SOURCE_COMMIT RUN_ID RUN_ATTEMPT PIPELINE_COMMIT OUT_DIR" >&2
  exit 2
fi
src="$1" app_id="$2" release_id="$3" repo_id="$4" source_commit="$5"
run_id="$6" run_attempt="$7" pipeline_commit="$8" out="$9"

fail_usage() {
  echo "build.sh: $1" >&2
  exit 2
}
[[ "$app_id" =~ ^[a-z0-9]{8,24}$ ]] || fail_usage "app ID must be 8-24 lowercase letters or digits"
[[ "$release_id" =~ ^[A-Za-z0-9_][A-Za-z0-9_-]{0,127}$ ]] || fail_usage "release ID must be 1-128 of A-Z a-z 0-9 _ -, not starting with -"
[[ "$repo_id" =~ ^[0-9]{1,19}$ ]] || fail_usage "repository ID must be a number"
[[ "$source_commit" =~ ^[0-9a-f]{40}$ ]] || fail_usage "source commit must be a 40-character hex SHA"
[[ "$run_id" =~ ^[0-9]{1,19}$ ]] || fail_usage "run ID must be a number"
[[ "$run_attempt" =~ ^[0-9]{1,9}$ ]] || fail_usage "run attempt must be a number"
[[ "$pipeline_commit" =~ ^([0-9a-f]{40}|local)$ ]] || fail_usage "pipeline commit must be a 40-character hex SHA or 'local'"
[ -d "$src" ] || fail_usage "source directory $src does not exist"
[ -n "${PERCH_BASIS_UI_TGZ:-}" ] && [ -f "$PERCH_BASIS_UI_TGZ" ] || fail_usage "PERCH_BASIS_UI_TGZ must name the Basis UI tarball"
src="$(realpath "$src")"
mkdir -p "$out"
out="$(realpath "$out")"

recipe_version="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["version"])' "$here/recipe.toml")"
template="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["template"])' "$here/recipe.toml")"
template_dir="$repo/templates/$template"
template_version="$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["version"])' "$template_dir/template.toml")"

rm -f "${out:?}/image.tar" "${out:?}/evidence.json"
work="$(mktemp -d "$out/.build.XXXXXX")"
checks_file="$work/checks.jsonl"
: > "$checks_file"
builder="${PERCH_BUILDX_BUILDER:-}"
created_builder=""
smoke_container="${PERCH_SMOKE_CONTAINER:-perch-smoke-${release_id}-${run_attempt}}"
image_tag="${PERCH_IMAGE_TAG:-perch-app-build:${release_id}}"

cleanup() {
  local status=$?
  # Every failure leaves evidence.json behind, with the failed check last; this covers one that fail() did not see.
  if [ "$status" -ne 0 ] && [ ! -f "$out/evidence.json" ]; then
    record unexpected false "build.sh stopped with status $status; see its log"
    evidence ""
  fi
  docker rm -f "$smoke_container" >/dev/null 2>&1 || true
  if [ "${PERCH_KEEP_IMAGE:-0}" != 1 ]; then
    docker image rm "$image_tag" >/dev/null 2>&1 || true
  fi
  if [ -n "$created_builder" ]; then
    docker buildx rm "$created_builder" >/dev/null 2>&1 || true
  fi
  rm -rf "${work:?}"
}
trap cleanup EXIT

# record NAME PASSED DETAIL: one CheckResult.
record() {
  python3 -c 'import json, sys; print(json.dumps({"name": sys.argv[1], "passed": sys.argv[2] == "true", "detail": sys.argv[3]}))' \
    "$1" "$2" "$3" >> "$checks_file"
}

# evidence SHA: write evidence.json with every check recorded so far.
evidence() {
  python3 - "$checks_file" "$out/evidence.json" "$app_id" "$release_id" "$repo_id" "$source_commit" \
    "$recipe_version" "$pipeline_commit" "$run_id" "$run_attempt" "$1" <<'PY'
import json, sys
checks_path, out, app_id, release_id, repo_id, commit, recipe, pipeline, run_id, attempt, sha = sys.argv[1:]
checks = []
for line in open(checks_path, encoding="utf-8"):
    check = json.loads(line)
    if not check["detail"]:
        del check["detail"]
    checks.append(check)
evidence = {
    "app_id": app_id,
    "release_id": release_id,
    "repo_id": int(repo_id),
    "source_commit": commit,
    "recipe_version": recipe,
    "pipeline_commit": pipeline,
    "run_id": int(run_id),
    "run_attempt": int(attempt),
    "image_tar_sha256": sha,
    "checks": checks,
}
with open(out, "w", encoding="utf-8") as f:
    json.dump(evidence, f, indent=2)
    f.write("\n")
PY
}

fail() {
  record "$1" false "$2"
  evidence ""
  echo "build.sh: FAILED at $1: $2" >&2
  exit 1
}

echo "build.sh: app $app_id release $release_id commit $source_commit (template $template $template_version, recipe $recipe_version)"

# The template version this pipeline builds.
if [ -n "${PERCH_TEMPLATE_VERSION:-}" ] && [ "$PERCH_TEMPLATE_VERSION" != "$template_version" ]; then
  fail template_version "the app is on $template $PERCH_TEMPLATE_VERSION; this pipeline builds $template $template_version only"
fi

# A source tree holds regular files and directories only.
if [ -n "$(find "$src" -mindepth 1 \( -type l -o \( ! -type f ! -type d \) \) -print -quit)" ]; then
  fail source_tree "the source tree holds a symlink or a special file: $(find "$src" -mindepth 1 \( -type l -o \( ! -type f ! -type d \) \) -print -quit)"
fi

# The recipe context: the frozen files' hashes from this repository's template, and the vendor tarball.
mkdir -p "$work/recipe"
python3 - "$template_dir" "$work/recipe/frozen.sha256" <<'PY'
import hashlib, pathlib, sys, tomllib
template = pathlib.Path(sys.argv[1])
manifest = tomllib.load(open(template / "template.toml", "rb"))
with open(sys.argv[2], "w", encoding="utf-8") as out:
    for path in manifest["frozen"]:
        digest = hashlib.sha256((template / "project" / path).read_bytes()).hexdigest()
        out.write(f"{digest}  {path}\n")
PY
cp "$template_dir/vendor.sha256" "$work/recipe/vendor.sha256"
vendor_name="$(awk '{print $2}' "$template_dir/vendor.sha256")"
cp "$PERCH_BASIS_UI_TGZ" "$work/recipe/$vendor_name"

if [ -z "$builder" ]; then
  builder="perch-recipe-${release_id}-${run_attempt}"
  # PORT: mirror moby/buildkit.
  docker buildx create --name "$builder" --driver docker-container \
    --driver-opt "image=${PERCH_BUILDKIT_IMAGE:-moby/buildkit:v0.34.0@sha256:b059f8d7226d0b326bc871af489a5dddf65e36af4d20d14251b072974d9ee87c}" \
    --driver-opt "memory=${PERCH_BUILD_MEMORY:-4g}" \
    --driver-opt "cpu-period=100000" --driver-opt "cpu-quota=$((${PERCH_BUILD_CPUS:-2} * 100000))" \
    --bootstrap > "$out/build-builder.log" 2>&1
  created_builder="$builder"
fi

common=(
  docker buildx build
  --builder "$builder"
  --file "$here/Dockerfile"
  --build-context "recipe=$work/recipe"
  --platform linux/amd64
  --provenance=false --sbom=false
  --progress=plain
  --build-arg "NPM_REGISTRY=${PERCH_NPM_REGISTRY:-https://registry.npmjs.org/}"
  --build-arg "UV_INDEX_URL=${PERCH_UV_INDEX_URL:-https://pypi.org/simple}"
)

# stage CHECK TARGET: build one target, recording the check by name.
stage() {
  local check="$1" target="$2" started log
  started=$(date +%s)
  log="$out/build-$check.log"
  echo "build.sh: $check"
  if "${common[@]}" --target "$target" "$src" > "$log" 2>&1; then
    record "$check" true "$(($(date +%s) - started))s"
  else
    tail -n 40 "$log" >&2
    fail "$check" "target $target failed; see build-$check.log"
  fi
}

stage frozen_files verify
stage frontend_install frontend-deps
stage typecheck typecheck
stage frontend_tests frontend-tests
stage frontend_build frontend-build
stage backend_install backend-deps
stage backend_tests backend-tests

echo "build.sh: image"
started=$(date +%s)
# The docker exporter with OCI media types writes an OCI image layout (oci-layout, index.json, blobs/) plus Docker's
# manifest.json, so the one archive both publishes as an OCI archive and loads into any Docker for the smoke test.
if ! "${common[@]}" --target runtime \
  --build-arg "APP_ID=$app_id" --build-arg "RELEASE_ID=$release_id" \
  --build-arg "SOURCE_COMMIT=$source_commit" --build-arg "RECIPE_VERSION=$recipe_version" \
  --output "type=docker,oci-mediatypes=true,dest=$work/image.tar" "$src" > "$out/build-image.log" 2>&1; then
  tail -n 40 "$out/build-image.log" >&2
  fail image "target runtime failed; see build-image.log"
fi
record image true "$(($(date +%s) - started))s"

# Smoke test: the archive itself, run as the deployer runs it: no network, read-only, UID 10001, only /tmp writable.
echo "build.sh: smoke test"
loaded="$(docker load --input "$work/image.tar" 2>&1)" || fail smoke "docker load failed: $(echo "$loaded" | tail -n 1)"
image_id="$(echo "$loaded" | sed -n 's/^Loaded image ID: //p' | tail -n 1)"
[ -n "$image_id" ] || fail smoke "docker load printed no image ID: $(echo "$loaded" | tail -n 1)"
docker tag "$image_id" "$image_tag" || fail smoke "could not tag $image_id"
docker run -d --name "$smoke_container" --network none --read-only --tmpfs /tmp:size=16m \
  --user 10001:10001 --cap-drop ALL --security-opt no-new-privileges \
  --memory 256m --pids-limit 128 "$image_tag" >/dev/null || fail smoke "the image did not start"
smoke_result="$(docker exec -i "$smoke_container" python3 - <<'PY' 2>&1
import json, time, urllib.error, urllib.request

BASE = "http://127.0.0.1:8000"

def get(path):
    try:
        with urllib.request.urlopen(BASE + path, timeout=5) as r:
            return r.status, r.headers.get("content-type", ""), r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers.get("content-type", ""), e.read()

started = time.monotonic()
while True:
    try:
        status, _, body = get("/healthz")
        if status == 200:
            break
    except OSError:
        pass
    if time.monotonic() - started > 30:
        raise SystemExit("not ready: /healthz did not answer 200 within 30 s")
    time.sleep(0.25)
ready = time.monotonic() - started
assert json.loads(body)["status"] == "ok", "/healthz did not say ok"
status, ctype, body = get("/")
assert status == 200 and ctype.startswith("text/html") and b'id="root"' in body, f"/ answered {status} {ctype}"
status, ctype, body = get("/a/deep/link")
assert status == 200 and b'id="root"' in body, f"a deep link answered {status} {ctype}, not the app"
status, ctype, body = get("/api/__perch_smoke_missing__")
assert status == 404 and "json" in ctype, f"an unknown /api path answered {status} {ctype}, not a JSON 404"
# One real API route: the first GET route without parameters that the app's own OpenAPI document lists.
status, ctype, body = get("/api/openapi.json")
assert status == 200 and "json" in ctype, f"/api/openapi.json answered {status} {ctype}"
routes = sorted(
    path for path, ops in json.loads(body).get("paths", {}).items()
    if path.startswith("/api/") and "{" not in path and "get" in ops and path != "/api/openapi.json"
)
assert routes, "the app lists no GET route under /api without parameters"
status, ctype, body = get(routes[0])
assert status == 200 and "json" in ctype, f"{routes[0]} answered {status} {ctype}"
json.loads(body)
print(f"ready in {ready:.1f}s; /healthz ok; / and a deep link serve the app; {routes[0]} answers JSON; "
      "an unknown /api path is a JSON 404")
PY
)" || {
  docker logs "$smoke_container" 2>&1 | tail -n 20 >&2
  fail smoke "$(echo "$smoke_result" | tail -n 1)"
}
record smoke true "$smoke_result"

mv "$work/image.tar" "$out/image.tar"
evidence "$(sha256sum "$out/image.tar" | cut -d' ' -f1)"
echo "build.sh: wrote $out/image.tar and $out/evidence.json"
