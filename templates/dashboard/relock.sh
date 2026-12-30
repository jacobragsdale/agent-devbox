#!/usr/bin/env bash
# Regenerates the dashboard template's lockfiles with the pinned toolchain, and records the Basis UI tarball's
# SHA-256 in vendor.sha256. Run it only when cutting a new template version (docs/app-template.md).
#
#   templates/dashboard/relock.sh [--fresh] /path/to/basis-ui.tgz
#
# By default it starts from the current lockfiles, so only what package.json or pyproject.toml changed is resolved
# again and every other package keeps its version. --fresh resolves everything to the newest versions the manifests
# allow (transitive dependencies move too).
#
# Each lockfile is written in a container that has registry access (PORT: point NPM_REGISTRY and UV_INDEX_URL at the
# internal mirrors). The tarball is mounted at the same fixed path the development image and the release recipe use,
# /opt/perch/vendor/basis-ui-<version>.tgz, and the project at /work/repo, so the lockfile is valid in both.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
project="$here/project"

# PORT: internal npm and PyPI mirrors.
NPM_REGISTRY="${NPM_REGISTRY:-https://registry.npmjs.org/}"
UV_INDEX_URL="${UV_INDEX_URL:-https://pypi.org/simple}"
# Pinned toolchain, the same as examples/apps-dashboard/Dockerfile and pipeline/recipe/Dockerfile.
NODE_IMAGE="node:26.15.1-bookworm-slim@sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214"
PYTHON_IMAGE="python:3.12.15-slim-bookworm@sha256:6a0e06f5ba0b373d051aabd3fffb9b873f27f9a2a3a14bcbe37dee6f0e3bbc70"
UV_VERSION="0.13.1"
PNPM_VERSION="12.18.0"

fresh=0
if [ "${1:-}" = "--fresh" ]; then
  fresh=1
  shift
fi
if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
  echo "usage: $0 [--fresh] /path/to/basis-ui.tgz" >&2
  exit 2
fi
tarball="$(realpath "$1")"
version="$(tar -xzOf "$tarball" package/package.json | jq -r .version)"
vendor_name="basis-ui-${version}.tgz"
if ! grep -q "\"file:/opt/perch/vendor/${vendor_name}\"" "$project/frontend/package.json"; then
  echo "frontend/package.json does not name /opt/perch/vendor/${vendor_name}; update it first" >&2
  exit 1
fi

scratch="$repo/target-scratch/relock-$$"
mkdir -p "$scratch/frontend" "$scratch/backend" "$scratch/uv-home"
cleanup() { rm -rf "${scratch:?}"; }
trap cleanup EXIT
cp "$project/frontend/package.json" "$project/frontend/pnpm-workspace.yaml" "$scratch/frontend/"
cp "$project/backend/pyproject.toml" "$scratch/backend/"
if [ "$fresh" = 0 ]; then
  cp "$project/frontend/pnpm-lock.yaml" "$scratch/frontend/" 2>/dev/null || true
  cp "$project/backend/uv.lock" "$scratch/backend/" 2>/dev/null || true
fi

user="$(id -u):$(id -g)"

echo "relock: pnpm-lock.yaml with pnpm ${PNPM_VERSION}"
docker run --rm --name "perch-relock-pnpm-$$" --user "$user" \
  -e HOME=/tmp -e NPM_CONFIG_PREFIX=/tmp/npm-global -e "npm_config_registry=${NPM_REGISTRY}" \
  -v "$tarball:/opt/perch/vendor/${vendor_name}:ro" \
  -v "$scratch/frontend:/work/repo/frontend" -w /work/repo/frontend \
  "$NODE_IMAGE" \
  sh -c "npm install --global --no-fund --no-audit pnpm@${PNPM_VERSION} >/dev/null && /tmp/npm-global/bin/pnpm install --lockfile-only --ignore-scripts"

echo "relock: uv.lock"
docker run --rm --name "perch-relock-uv-$$" --user "$user" \
  -e HOME=/uv-home -e UV_CACHE_DIR=/uv-home/cache -e UV_PYTHON_DOWNLOADS=never \
  -e "UV_INDEX_URL=${UV_INDEX_URL}" -e "PIP_INDEX_URL=${UV_INDEX_URL}" \
  -v "$scratch/uv-home:/uv-home" -v "$scratch/backend:/work/repo/backend" -w /work/repo/backend \
  "$PYTHON_IMAGE" \
  sh -c "pip install --quiet --user --no-warn-script-location uv==${UV_VERSION} && /uv-home/.local/bin/uv lock --python /usr/local/bin/python3"

cp "$scratch/frontend/pnpm-lock.yaml" "$project/frontend/pnpm-lock.yaml"
cp "$scratch/backend/uv.lock" "$project/backend/uv.lock"
printf '%s  %s\n' "$(sha256sum "$tarball" | cut -d' ' -f1)" "$vendor_name" > "$here/vendor.sha256"
echo "relock: wrote frontend/pnpm-lock.yaml, backend/uv.lock and vendor.sha256 ($vendor_name)"
