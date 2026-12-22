#!/usr/bin/env bash
# Every check a change must pass; CI runs this script. A check whose tool is missing on this
# machine is reported and skipped, except in CI, where it fails.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

missing() {
  if [[ -n "${CI:-}" ]]; then
    echo "ERROR: $1 missing; CI must run every check" >&2
    exit 1
  fi
  echo "    SKIPPED: $1 missing."
}

echo "==> public-repo hygiene"
SECRETS='(ghp_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{35}|sk-[A-Za-z0-9]{32,}|ap_(pub|read)_[A-Za-z0-9]{16,})'
KEYS='-----BEGIN ((RSA|EC|DSA|OPENSSH|PGP|ENCRYPTED) )?PRIVATE KEY( BLOCK)?-----'
if git grep --untracked -IlE -e "$SECRETS" -e "$KEYS" --; then
  echo "ERROR: the files above may hold a secret token or a private key" >&2
  exit 1
fi

echo "==> pipeline rules"
python3 scripts/pipeline-check.py

echo "==> shellcheck"
if command -v shellcheck >/dev/null; then
  # Versions before 0.10 report trap handlers as unreachable (SC2317) and `a && b || fail` (SC2015).
  git grep --untracked -lz '' -- '*.sh' | xargs -0 shellcheck -x -e SC2015,SC2317
else
  missing shellcheck
fi

echo "==> helm lint and template"
chart=deploy/helm/agent-devbox
rendered() { helm template test "$chart" "$@"; }
# The chart must fail, for the reason given first.
refused() {
  local why="$1" output
  shift
  if output="$(rendered "$@" 2>&1)" || ! grep -Eq "$why" <<<"$output"; then
    echo "ERROR: the chart did not refuse '$*' with '$why'" >&2
    exit 1
  fi
}
if command -v helm >/dev/null; then
  helm lint "$chart"
  rendered >/dev/null
  for values in "$chart"/ci/*.yaml; do
    helm lint "$chart" -f "$values"
    rendered -f "$values" >/dev/null
  done
  apps=(-f "$chart/ci/apps-traefik-values.yaml")
  for cidr in 169.254.169.254/32 168.0.0.0/7 0.0.0.0/0; do
    refused 'egress (includes IMDS|requires a specific IPv4 CIDR)' "${apps[@]}" \
      --set "apps.deployer.kubeApiEgress.cidrs[0]=$cidr"
  done
  refused 'app origins need a different registrable domain' "${apps[@]}" --set apps.domains.prod=apps.contoso.internal
  refused 'apps.gateway.podLabel must be key=value' "${apps[@]}" --set apps.gateway.podLabel=
  refused 'secretMiddleware is empty' "${apps[@]}" --set apps.gateway.traefik.secretMiddleware=
else
  missing helm
fi

echo "==> cargo fmt and clippy"
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings

if [[ -z "${TEST_DATABASE_URL:-}" ]]; then
  echo "==> disposable PostgreSQL (TEST_DATABASE_URL is not set)"
  postgres="agent-devbox-check-$$-$RANDOM"
  trap 'docker rm --force --volumes "$postgres" >/dev/null' EXIT
  docker run --detach --name "$postgres" --env POSTGRES_PASSWORD=check \
    --publish 127.0.0.1::5432 postgres:16-alpine >/dev/null
  # Over TCP: while the image initializes, its server listens on the socket only.
  for _ in {1..60}; do
    if docker exec "$postgres" pg_isready --quiet --host 127.0.0.1; then break; fi
    sleep 1
  done
  TEST_DATABASE_URL="postgres://postgres:check@$(docker port "$postgres" 5432/tcp)/postgres"
  export TEST_DATABASE_URL
fi

echo "==> cargo test"
cargo test --locked --workspace -- --test-threads=4

echo "==> server with Kerberos"
if printf '#include <gssapi/gssapi.h>' | cc -E - >/dev/null 2>&1; then
  cargo clippy --locked -p agent-devbox-server --features kerberos --all-targets -- -D warnings
  cargo test --locked -p agent-devbox-server --features kerberos -- --test-threads=4
else
  missing "krb5 headers (libkrb5-dev)"
fi

echo "==> all checks passed."
