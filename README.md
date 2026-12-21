# agent-devbox

An agent-first Rust CLI and thin AKS control plane giving engineers and technical builders on-demand, isolated Linux dev containers built from SBU-maintained ACR images, accessed natively via **Cursor** or **VS Code Remote-SSH** with pre-installed `agent-plugins` skills — zero `kubectl`, zero manual SSH keys, and zero local code checkouts on the Citrix Windows VDI.

The [Phase 0 test report](docs/phase0-report.md) covers live PostgreSQL, SSH through an inspecting proxy, both Windows editors and K3s. The [porting guide](docs/porting.md) lists the tested client settings and remaining corporate acceptance checks.

## Architecture

One server binary deployed as two separate Kubernetes Deployments (`--role api` and `--role tunnel`) so pod-creating RBAC and SSH CA keys never sit in the process relaying untrusted streams:

```text
Citrix VDI (Windows)                    AKS Control Plane (Namespace: adb-system)
┌─────────────────────────────────┐     ┌───────────────────────────────────────────────┐
│ Cursor / VS Code (+ Copilot)    │     │ Deployment 1: agent-devbox-api                │
│  • Desktop skill (agent-plugins)│HTTPS│  • Kerberos SSO + AD and Entra ID checks      │
│  • agent-devbox.exe (Rust CLI)  │────▶│  • Static envs.toml catalog + access API      │
│    - Match exec: ssh-cert       │     │  • K8s StatefulSet/PVC orchestrator           │
│    - ProxyCommand: ssh-proxy    │     │  • User SSH CA signer (5-min certificates)    │
│  • Editor localhost preview     │     │  • Server-side agent-plugins skill cache      │
└───────────────┬─────────────────┘     │  • PostgreSQL 16 (quotas, leases, audit)      │
                │ HTTPS/1.1 WebSocket   └──────────────────────┬────────────────────────┘
                ▼                                              │ K8s API (adb-sbu-* only)
┌─────────────────────────────────┐                            ▼
│ Deployment 2: agent-devbox-     │     ┌───────────────────────────────────────────────┐
│               tunnel            │     │ Per-SBU Namespace: adb-sbu-<sbu>              │
│  • Zero K8s RBAC, zero CA keys  │     │  • StatefulSet: ws-<id> (replicas: 0 | 1)     │
│  • Validates short-lived JWTs   │────▶│  • /work/repo, /work/.home, /work/scratch     │
│  • Relays WS bytes ↔ Pod :2222  │     │  • /opt/agent-devbox/skills (RO)              │
└─────────────────────────────────┘     │  • /run/secrets/sbu (Tier B ESO, RO)          │
                                        │  • non-root sshd :2222 (tunnel-only ingress)  │
                                        └───────────────────────────────────────────────┘
```

## Workspace layout

```text
crates/protocol/   Shared wire types, envs.toml schema, exit codes, lease math, redaction
crates/cli/        Signed Windows + Linux CLI binary (`agent-devbox`)
crates/server/     Axum control plane supporting `--role api` and `--role tunnel`
crates/pod-init/   Debian init/entrypoint + in-pod `workspace-ctl` helper (`agent-devbox-pod`)
crates/source/     Source host for managed applications (GitHub, local Git for the lab, memory for tests)
crates/deployer/   Per-target app deployer (`agent-devbox-deployer`)
templates/         App starters (`dashboard/`: Basis UI + FastAPI, frozen dependencies)
pipeline/          Central release recipe and the lab's local build
catalog/           Static, PR-reviewed SBU environment definitions (`envs.toml`)
base-image/        Platform base image (`debian-12`, UID 1000 `dev`, sshd, git, uv, CAs)
skills/desktop/    `official/agent-devbox` skill for Cursor / VS Code on Windows VDIs
skills/workspace/  `official/agent-devbox-workspace` skill mounted read-only in pods
deploy/helm/       Separate api/tunnel Deployments, per-SBU Namespace/NetworkPolicy templates
docs/porting.md    Complete `PORT:` checklist, Cloud/InfoSec questionnaire & Phase 0 runbook
docs/apps.md       Managed applications: build, share and publish a small app from a desktop agent
scripts/           `check.sh` (fmt, clippy, tests, hygiene, lint) and `phase0-smoke.sh`
```

## Data access standards

Every environment in `catalog/envs.toml` requires a PR-reviewed `[data]` attestation block with `read_only = true`:

| Tier | Pattern | Pod access | Unlocks |
| --- | --- | --- | --- |
| **Tier A (`api`)** | SBU Data API / Query Service | Zero DB credentials; optional audience-scoped workload identity SA | v1 owner-only devbox + eligible for future v2 shared previews |
| **Tier B (`service_account`)** | Scoped read-only dev/UAT/replica service account | Mounted read-only at `/run/secrets/sbu/` via Azure Key Vault + External Secrets Operator | Owner-only v1 devbox (**no prod write credentials**) |

**Honest threat boundary:** Inside a running devbox, the user and their editor's AI agent have a real Linux shell and can exercise the read access granted to that SBU environment. Platform controls eliminate prod write credentials, isolate SBU namespaces/secrets/egress (blocking IMDS `169.254.169.254`), enforce live AD/Entra revocation, and keep audit logs.

## CLI commands

All user-facing commands accept `--json` and emit `{ "ok": true, "data": ... }` or `{ "ok": false, "error": { "code", "message", "hint", "details" } }`:

| Command | Purpose |
| --- | --- |
| `agent-devbox doctor --json` | Check proxy, TLS, SSO, server reachability, OpenSSH, Cursor/VS Code |
| `agent-devbox whoami --json` | Authenticated identity, resolved groups, running (`x/2`) and total (`y/5`) quota |
| `agent-devbox env list \| show <id> \| check <id> --json` | Browse `envs.toml` and check live security-group access |
| `agent-devbox ws up --env <id> --name <name> --json` | Idempotently create or wake a workspace and wait for readiness |
| `agent-devbox ws list \| show <name> --json` | List workspaces, K8s status, `image_drift`, and lease expiry |
| `agent-devbox ws extend \| stop \| rm --yes <name> --json` | Extend lease, scale to `0` (keep PVC), or delete StatefulSet + PVC |
| `agent-devbox ws upgrade <name> [--dry-run] --json` | Repin to the catalog image and rotate the generation. Running workspaces restart with the same PVC. Stopped ones stay stopped. |
| `agent-devbox open <name> [--editor cursor\|code\|ssh\|none] [--no-ssh-include] --json` | Write isolated SSH config + host key, wake if stopped, launch Remote-SSH |
| `agent-devbox ssh-cert <alias>` | Hidden synchronous `Match exec` 5-min SSH certificate refresher |
| `agent-devbox ssh-proxy <alias>` | Hidden `ProxyCommand` WebSocket relay (stdout = raw SSH bytes only) |

By default, `open` prepends a global Include to `~/.ssh/config`. Set `AGENT_DEVBOX_USER_SSH_CONFIG` to use a different file or pass `--no-ssh-include` and point `remote.SSH.configFile` at the managed file printed by `open`. On Windows the CLI uses SSPI for the configured HTTPS API unless a bearer or dev override is set.

Inside a pod, agents use `/opt/agent-devbox/bin/workspace-ctl status|extend|stop --json`.

**Exit codes:** `0` ok, `1` internal/runtime, `2` usage, `3` setup/access denied/workspace stopped, `4` not found, `5` conflict/quota exceeded, `7` unauthorized, `124` timeout.

## Managed applications

A builder with no development background can describe a small tool to the desktop agent, try it, share it with a few colleagues and publish it. The application outlives the workspace it was edited in. [docs/apps.md](docs/apps.md) is the design, and the [test report](docs/apps-report.md) says what has run and what has not.

- **Editing:** `agent-devbox mcp` gives OpenCode remote file, search, command, preview and screenshot tools over one SSH session. A managed profile denies local edit and shell.
- **Source:** one private repository per app. Saves go to `draft` when the agent asks and before a stop. `main` moves only when a release is serving in production.
- **Release:** one platform workflow builds an image from frozen dependencies with no credentials in reach of app code. A per-target deployer applies it. Approval is recorded in PostgreSQL and confirmed by a person on a portal page.
- **Containment:** every app runs with no egress, no credentials and a read-only root, behind a gateway that asks the API on every request.

```text
agent-devbox app create|list|status|open|save|check|preview|history|restore|stop
agent-devbox deploy dev|status           agent-devbox release request|rollback|history
agent-devbox access list|check|grant|revoke   agent-devbox confirm status
agent-devbox admin apps|pause|resume|held|held-release|reconcile
agent-devbox mcp
```

## Quick local development

Run the full check suite:

```sh
./scripts/check.sh
```

Run the reproducible local smoke test (starts `--role api` and `--role tunnel` in dev/memory mode against `catalog/envs.toml`, verifies Bob allowed vs. Carol denied, exercises the workspace lifecycle, and kills only its own PIDs):

```sh
./scripts/phase0-smoke.sh
```

The smoke script needs `jq` and free loopback ports 28080 and 28081. For live PostgreSQL, set `TEST_DATABASE_URL` to an isolated PostgreSQL 16 database and run `CARGO_BUILD_JOBS=2 cargo test --locked -p agent-devbox-server --test pg_store -- --test-threads=2`. Without the variable the test returns early.

For the real container test, use a Linux Docker bridge and a UID 1000 checkout. Build from the repository root.

```sh
docker build -t agent-devbox-base:phase0 base-image
docker build -t agent-devbox-init:phase0 -f crates/pod-init/Dockerfile .
python3 scripts/container-smoke.py
```

The test builds the workspace, signs a fixture archive, runs the API router with test directory and runtime adapters, and starts a separate tunnel process. It uses real OpenSSH and removes its own test container.

## Porting to work

This repo is public and uses `contoso` / `example.com` placeholders only. See [`docs/porting.md`](docs/porting.md) for the complete `PORT:` checklist, the Pre-Phase 1 Cloud Team & InfoSec questionnaire, and the Phase 0 real-VDI verification runbook.

## License

[MIT](LICENSE)
