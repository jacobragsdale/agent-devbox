#!/usr/bin/env bash
# The home lab's stand-in for the release workflow: the LocalHost source's `build_command`.
#
#   pipeline/local-build.sh BUILDS_DIR/<release_id>/request.json
#
# request.json (LocalBuildRequest in crates/source/src/local.rs) holds release_id, app_id, repo_id, source_commit,
# template_version and repo_path (a bare Git repository), and, when the server wrote it, build_dir, run_id and
# run_attempt. This script writes status.json beside it (state running, then succeeded or failed, with a message when
# it failed), takes the tree at source_commit with `git archive` into a scratch directory beside the request (never
# /tmp, which may be RAM), and runs pipeline/recipe/build.sh with its output in the request's directory: image.tar,
# evidence.json and one build-<check>.log per step. Like the workflow's fetch job it never runs the app's code itself;
# only build.sh's sandboxed steps do.
#
# Environment: PERCH_BASIS_UI_TGZ (required), and every other variable build.sh reads.
set -euo pipefail

if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
  echo "usage: $0 BUILDS_DIR/<release_id>/request.json" >&2
  exit 2
fi
request="$(realpath "$1")"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
platform="$(cd "$here/.." && pwd)"

field() {
  python3 -c '
import json, sys
value = json.load(open(sys.argv[1], encoding="utf-8")).get(sys.argv[2])
print("" if value is None else value)' "$request" "$1"
}

release_id="$(field release_id)"
app_id="$(field app_id)"
repo_id="$(field repo_id)"
source_commit="$(field source_commit)"
template_version="$(field template_version)"
repo_path="$(field repo_path)"
build_dir="$(field build_dir)"
run_id="$(field run_id)"
run_attempt="$(field run_attempt)"
[ -n "$build_dir" ] || build_dir="$(dirname "$request")"
[ -n "$run_id" ] || run_id="$(date +%s)"
[ -n "$run_attempt" ] || run_attempt=1
pipeline_commit="$(git -C "$platform" rev-parse HEAD 2>/dev/null || true)"
[[ "$pipeline_commit" =~ ^[0-9a-f]{40}$ ]] || pipeline_commit=local
# A checkout with uncommitted changes is not the commit it names.
if [ "$pipeline_commit" != local ] && [ -n "$(git -C "$platform" status --porcelain -- pipeline templates 2>/dev/null)" ]; then
  pipeline_commit=local
fi

# status STATE [MESSAGE]: replace status.json in one rename.
status() {
  python3 - "$build_dir/status.json" "$1" "$run_id" "$run_attempt" "$pipeline_commit" "${2:-}" <<'PY'
import json, os, sys
path, state, run_id, attempt, commit, message = sys.argv[1:]
status = {"state": state, "run_id": int(run_id), "run_attempt": int(attempt), "pipeline_commit": commit}
if message:
    status["message"] = message
tmp = path + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(status, f)
    f.write("\n")
os.replace(tmp, path)
PY
}

scratch=""
finish() {
  local code=$?
  if [ -n "$scratch" ]; then
    rm -rf "${scratch:?}"
  fi
  if [ "$code" -eq 0 ]; then
    status succeeded
  else
    local message="the build stopped with status $code"
    if [ -f "$build_dir/evidence.json" ]; then
      message="$(python3 -c '
import json, sys
failed = [c for c in json.load(open(sys.argv[1]))["checks"] if not c["passed"]]
print(failed[-1]["name"] + ": " + failed[-1].get("detail", "") if failed else sys.argv[2])' \
        "$build_dir/evidence.json" "$message" 2>/dev/null || echo "$message")"
    fi
    status failed "$message"
  fi
}

mkdir -p "$build_dir"
status running
trap finish EXIT

[[ "$source_commit" =~ ^[0-9a-f]{40}$ ]] || { echo "local-build: source_commit is not a commit ID" >&2; exit 1; }
[ -d "$repo_path" ] || { echo "local-build: repo_path $repo_path is not a directory" >&2; exit 1; }
echo "local-build: release $release_id of app $app_id at $source_commit (run $run_id attempt $run_attempt)"

scratch="$(mktemp -d "$build_dir/.source.XXXXXX")"
mkdir "$scratch/tree"
# A tree from `git archive` holds what the commit holds; tar refuses absolute paths and `..` by default.
git -C "$repo_path" archive --format=tar "$source_commit" | tar -x -C "$scratch/tree" --no-same-owner --no-same-permissions

PERCH_TEMPLATE_VERSION="$template_version" "$platform/pipeline/recipe/build.sh" \
  "$scratch/tree" "$app_id" "$release_id" "$repo_id" "$source_commit" \
  "$run_id" "$run_attempt" "$pipeline_commit" "$build_dir"
