#!/usr/bin/env bash
# Packs what the release build needs from this repository into one tar, so the build job needs no checkout and no
# token: the release workflow's fetch job runs it and uploads the tar as recipe-<release_id>.
#
#   pipeline/recipe-bundle.sh OUT.tar
#
# The tar keeps the repository's layout, so pipeline/recipe/build.sh runs from it unchanged:
#   PIPELINE_COMMIT                        this checkout's commit (the build checks it against GITHUB_SHA)
#   pipeline/recipe/                       Dockerfile, Dockerfile.dockerignore, recipe.toml, build.sh
#   pipeline/source-tree.py                unpacks the source artifact
#   templates/<template>/template.toml, vendor.sha256, and project/<each frozen file>
# Files are owned by root with a zero timestamp; modes are kept.
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: $0 OUT.tar" >&2
  exit 2
fi
out="$(realpath -m "$1")"
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

commit="$(git rev-parse HEAD)"
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || { echo "recipe-bundle: no commit checked out" >&2; exit 1; }
template="$(python3 -c 'import tomllib; print(tomllib.load(open("pipeline/recipe/recipe.toml", "rb"))["template"])')"
mapfile -t frozen < <(python3 -c '
import sys, tomllib
for path in tomllib.load(open(sys.argv[1], "rb"))["frozen"]:
    print(f"{sys.argv[2]}/project/{path}")' "templates/$template/template.toml" "templates/$template")

stage="$(mktemp -d "${RUNNER_TEMP:-$repo/target-scratch}/recipe-bundle.XXXXXX")"
trap 'rm -rf "${stage:?}"' EXIT
printf '%s\n' "$commit" > "$stage/PIPELINE_COMMIT"
files=(
  pipeline/recipe/Dockerfile
  pipeline/recipe/Dockerfile.dockerignore
  pipeline/recipe/recipe.toml
  pipeline/recipe/build.sh
  pipeline/source-tree.py
  "templates/$template/template.toml"
  "templates/$template/vendor.sha256"
  "${frozen[@]}"
)
for file in "${files[@]}"; do
  [ -f "$file" ] && [ ! -L "$file" ] || { echo "recipe-bundle: $file is missing or not a plain file" >&2; exit 1; }
done
tar --create --file "$out" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 \
  -C "$stage" PIPELINE_COMMIT -C "$repo" "${files[@]}"
echo "recipe-bundle: $out holds ${#files[@]} files and PIPELINE_COMMIT $commit"
