# agent-devbox: contributor guide (human or agent)

`agent-devbox` is a Rust workspace implementing an agent-first CLI and thin two-role AKS control plane for isolated, Remote-SSH Linux dev containers.

## Layout

4-crate Rust workspace (`Cargo.toml`, Rust 2021 edition, `warnings = "deny"`):

```text
crates/protocol/   Shared wire types, envs.toml schema + validation, error/exit codes,
                   lease math, SSH alias/principal helpers, secret redaction
crates/cli/        `agent-devbox` binary (Windows + Linux)
crates/server/     `agent-devbox-server` binary (`--role api` and `--role tunnel`)
crates/pod-init/   `agent-devbox-pod` Debian init/entrypoint + in-pod `workspace-ctl`
catalog/           Static PR-reviewed `envs.toml` (immutable `@sha256:` image digests)
base-image/        `agent-devbox/base:debian-12` (UID 1000 `dev`, non-root sshd, uv, CAs)
skills/            `desktop/` (`official/agent-devbox`) and `workspace/` (`official/agent-devbox-workspace`)
deploy/helm/       Separate api/tunnel Deployments, per-SBU Namespace/NetworkPolicy templates
docs/              `porting.md` (`PORT:` checklist, Cloud/InfoSec questionnaire, Phase 0 runbook)
scripts/           `check.sh` and `phase0-smoke.sh`
```

## Build & verify

Always cap parallelism on shared hosts:

```sh
./scripts/check.sh
# Or individually:
cargo fmt --all --check
CARGO_BUILD_JOBS=2 cargo clippy --locked --workspace --all-targets -- -D warnings
CARGO_BUILD_JOBS=2 cargo test --locked --workspace -- --test-threads=4
```

Windows cross-check:

```sh
CARGO_BUILD_JOBS=2 cargo check --locked -p agent-devbox-cli --target x86_64-pc-windows-gnu
```

## Core invariants

- **Strict lints:** Keep `warnings = "deny"` everywhere and `unsafe_code = "forbid"` outside CLI. CLI denies unsafe code except for documented Windows FFI in `sspi.rs`.
- **Two-role server separation:** `--role api` owns K8s RBAC (strictly `adb-sbu-*` namespaces), SSH CA signing keys, directory auth, skill caching, and Postgres. `--role tunnel` holds **zero** K8s RBAC and **zero** CA private keys — it only validates short-lived tunnel JWTs and relays WebSocket bytes to pod `:2222`.
- **Kubernetes is truth for live state:** Workspaces map to one `StatefulSet` (`replicas: 0 | 1`) + PVC per workspace in `adb-sbu-<sbu>`. Reconcile Postgres against K8s rather than trusting cached DB status alone.
- **Synchronous `Match exec` SSH cert refresh:** OpenSSH loads `CertificateFile` before launching `ProxyCommand`. Refresh 5-min user certs in `agent-devbox ssh-cert <alias>` via `Match exec`, scoped to one opaque `ws-<id>-g<gen>` principal. Never interpolate user-supplied names into SSH aliases (`adb-<ws-id>` only).
- **`ssh-proxy` never wakes:** Stopped pods fail fast with `workspace_stopped` (exit `3`) and hint `agent-devbox open <name>`. `ssh-proxy` stdout is strictly raw SSH bytes only.
- **Lease math:** Reuse `agent_devbox_protocol::lease` (`compute_initial_lease`, `compute_heartbeat_stop_at`, `compute_explicit_extend`). Heartbeats must never shorten `stop_at` or exceed `hard_end`.
- **Data & catalog security:**
  - Every `envs.toml` entry requires `data.read_only = true`, `@sha256:` pinned image digests, stable AD `objectGUID` / Entra OID group IDs, and skills strictly in `official` or the owning SBU namespace.
  - Reject `0.0.0.0/0` and any CIDR overlapping cloud IMDS (`169.254.169.254`).
  - Never put credentials in images or pod `env`; Tier B secrets mount read-only at `/run/secrets/sbu/`.
- **Public-repo hygiene:** Use `contoso` / `example.com` placeholders only. Never commit real orgs, people, keys, tokens, or hostnames. Mark every work-specific value with `PORT:` and list it in `docs/porting.md`.
- **CLI contract:** `--json` emits `Envelope<T>`, caps stdout at `MAX_STDOUT_BYTES` (12 KB), redacts sensitive keys/tokens, and maps `ErrorCode` to exit codes `0/1/2/3/4/5/7/124`.
- **Safe shell commands:** Never use `pkill -f` or `pgrep -f` (match exact PIDs). For `rm`, always use a literal absolute path or guarded `"${DIR:?}"` as a standalone command.

## Key `agent_devbox_protocol` APIs

- `api`: `routes`, `WhoamiResponse`, `EnvListResponse`, `EnvShowResponse`, `EnvCheckResponse`, `WorkspaceView`, `WorkspaceUpRequest`, `WorkspaceUpResponse`, `SshCertRequest`, `SshCertResponse`, `TunnelTicketResponse`, `TunnelHeartbeatRequest`, `TunnelRevokeRequest`
- `catalog`: `Catalog`, `EnvSpec`, `DataTier`, `DataClassification`, `DirectoryKind`, `is_valid_slug`, `is_sha256_prefixed`, `is_pinned_image_digest`
- `error`: `ExitCode`, `ErrorCode`, `ErrorBody`, `Envelope`
- `lease`: `LeaseWindow`, `compute_initial_lease`, `compute_heartbeat_stop_at`, `compute_explicit_extend`, `workspace_host_alias`, `workspace_ssh_principal`, `is_valid_workspace_name`, `is_valid_workspace_id`
- `redact`: `MAX_STDOUT_BYTES`, `redact_text`, `redact_json`, `is_sensitive_key`, `sha256_prefixed`
