#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

echo "==> cargo fmt --all --check"
cargo fmt --all --check

echo "==> cargo clippy (workspace, -D warnings)"
CARGO_BUILD_JOBS=2 cargo clippy --locked --workspace --all-targets -- -D warnings

echo "==> cargo test (workspace)"
CARGO_BUILD_JOBS=2 cargo test --locked --workspace -- --test-threads=4

echo "==> public-repo hygiene check"
HYGIENE_HITS=0
# Scan non-target, non-.git text files for real secret formats.
SECRET_REGEX='(ghp_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{35}|sk-[A-Za-z0-9]{32,}|ap_(pub|read)_[A-Za-z0-9]{16,})'
if git ls-files -co --exclude-standard | xargs -r grep -nE "$SECRET_REGEX" -- 2>/dev/null; then
  echo "ERROR: Potential secret token found in repository files." >&2
  HYGIENE_HITS=1
fi

# Check for PEM/OpenSSH private key headers followed by key body markers.
KEY_REGEX='-----BEGIN (RSA|EC|DSA|OPENSSH|PGP|PRIVATE) KEY-----'
if git ls-files -co --exclude-standard | xargs -r grep -nE "$KEY_REGEX" -- 2>/dev/null; then
  echo "ERROR: Potential private key material found in repository files." >&2
  HYGIENE_HITS=1
fi

if [[ "$HYGIENE_HITS" -ne 0 ]]; then
  exit 1
fi
echo "    hygiene check passed."

echo "==> shellcheck scripts/*.sh"
if command -v shellcheck >/dev/null 2>&1; then
  shellcheck scripts/*.sh
else
  echo "    shellcheck not installed; skipping."
fi

echo "==> helm lint deploy/helm/agent-devbox"
if [[ -d deploy/helm/agent-devbox ]]; then
  if command -v helm >/dev/null 2>&1; then
    helm lint deploy/helm/agent-devbox
  else
    echo "    helm not installed; skipping."
  fi
else
  echo "    deploy/helm/agent-devbox not present yet; skipping."
fi

echo "==> all checks passed."
