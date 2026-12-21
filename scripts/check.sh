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
if git grep --untracked -IlE -e "$SECRET_REGEX" --; then
  echo "ERROR: Potential secret token found in repository files." >&2
  HYGIENE_HITS=1
fi

# Check for PEM/OpenSSH private key headers followed by key body markers.
KEY_REGEX='-----BEGIN ((RSA|EC|DSA|OPENSSH|PGP|ENCRYPTED) )?PRIVATE KEY( BLOCK)?-----'
if git grep --untracked -IlE -e "$KEY_REGEX" --; then
  echo "ERROR: Potential private key material found in repository files." >&2
  HYGIENE_HITS=1
fi

if [[ "$HYGIENE_HITS" -ne 0 ]]; then
  exit 1
fi
echo "    hygiene check passed."

echo "==> pipeline rules (build job holds no credentials)"
python3 scripts/pipeline-check.py

echo "==> backup script copies match"
cmp deploy/backup/backup.sh deploy/helm/agent-devbox/files/backup.sh

echo "==> shellcheck"
if command -v shellcheck >/dev/null 2>&1; then
  shellcheck scripts/*.sh deploy/backup/*.sh pipeline/*.sh pipeline/recipe/*.sh
else
  echo "    shellcheck not installed; skipping."
fi

echo "==> helm lint deploy/helm/agent-devbox"
if [[ -d deploy/helm/agent-devbox ]]; then
  if command -v helm >/dev/null 2>&1; then
    chart=deploy/helm/agent-devbox
    helm lint "$chart"
    helm template test "$chart" --set 'network.internalPypiCidrs[0]=10.20.30.0/24' \
      --set api.storageClass=example --set api.rwoPod=true \
      --set api.skillFetcherUrl=https://plugins.example.com --set api.skillAudience=example >/dev/null
    for cidr in 169.254.169.254/32 168.0.0.0/7 0.0.0.0/0; do
      if output=$(helm template test "$chart" --set "network.internalPypiCidrs[0]=$cidr" 2>&1) ||
        ! grep -Eq 'egress (includes IMDS|requires a specific IPv4 CIDR)' <<<"$output"; then
        echo "ERROR: unexpected egress validation result for $cidr" >&2
        exit 1
      fi
    done
    for values in "$chart"/ci/apps-*-values.yaml; do
      helm lint "$chart" -f "$values" >/dev/null
      helm template test "$chart" -f "$values" >/dev/null
    done
    helm template test "$chart" --set apps.backup.enabled=true \
      --set 'apps.backup.databaseEgress.cidrs[0]=10.60.0.10/32' >/dev/null
    if output=$(helm template test "$chart" -f "$chart/ci/apps-traefik-values.yaml" \
      --set apps.domains.prod=apps.contoso.internal 2>&1) ||
      ! grep -q 'app origins need a different registrable domain' <<<"$output"; then
      echo "ERROR: an app domain inside the management site was not rejected" >&2
      exit 1
    fi
    if helm template test "$chart" -f "$chart/ci/apps-traefik-values.yaml" \
      --set apps.gateway.podLabel= >/dev/null 2>&1; then
      echo "ERROR: an empty gateway pod label was not rejected" >&2
      exit 1
    fi
  else
    echo "    helm not installed; skipping."
  fi
else
  echo "    deploy/helm/agent-devbox not present yet; skipping."
fi

echo "==> all checks passed."
