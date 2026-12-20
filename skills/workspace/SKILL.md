---
name: agent-devbox-workspace
description: Operating rules for AI agents working inside an agent-devbox Linux pod over Remote-SSH. Covers directory layout, read-only secrets, package installation without sudo, localhost-only previews, workspace-ctl lease commands, and data hygiene. Use whenever running inside an agent-devbox Remote-SSH workspace.
---

# Agent Devbox Workspace (In-Pod)

You are running inside an isolated, non-root Linux devbox pod (`UID 1000`, user `dev`) managed by `agent-devbox`. Read this skill first before editing files, installing packages, starting servers, or running queries.

## 1. Directory layout

| Path | Purpose | Rules |
| --- | --- | --- |
| `/work/repo` | Git working tree | Keep code and project files here only; `git clean -fdx` must stay safe. |
| `/work/.home` | Persistent `HOME` | Holds `.cursor-server`, `.vscode-server`, `uv`/npm caches, and shell history. |
| `/work/scratch` | Ephemeral workspace scratch | Store ad-hoc query outputs, temp files, and exports here. Never commit. |
| `/opt/agent-devbox/skills/` | Platform & SBU skills (read-only) | Server-cached, digest-pinned skills. Read any SBU skill here for dataset conventions. |
| `/opt/agent-devbox/bin/workspace-ctl` | Scoped workspace helper | Check status, extend lease, or stop this pod. |
| `/run/secrets/sbu/` | Tier B read-only SBU config/creds | Mounted by External Secrets Operator (if declared). **NEVER read, print, copy, or commit.** |

Do **not** ask for or expect `agent-devbox.exe` inside the pod. The Windows CLI lives on the user's Citrix VDI; inside the pod you use `workspace-ctl`.

## 2. Packages and system access

- There is **no `sudo`**, **no `apt-get`**, and no setuid binaries. Do not try to escalate privileges or modify system paths.
- Install extra Python packages into the project environment with `uv add <package>` against the internal PyPI mirror.
- Corporate root CA certificates are pre-wired (`SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `UV_NATIVE_TLS=1`, `NODE_EXTRA_CA_CERTS`). Never disable TLS verification (`verify=False`, `--insecure`, `NODE_TLS_REJECT_UNAUTHORIZED=0`).
- Outbound internet is blocked by `NetworkPolicy`. Only approved internal package mirrors and SBU data endpoints listed in `envs.toml` are reachable (cloud IMDS `169.254.169.254` is blocked).
- If an OS driver or base package is missing, ask the user to request an updated SBU image via PR against `catalog/envs.toml`.

## 3. Owner-only live preview

- Bind dev servers (Dash, Streamlit, Vite, FastAPI, etc.) to **`127.0.0.1:8080`** (or another unprivileged `127.0.0.1:<port>`).
- Cursor and VS Code Remote-SSH automatically forward localhost ports to the user's Windows desktop for owner-only preview.
- Reverse port forwarding (`ssh -R`) is disabled (`PermitListen none`), and `PermitOpen` allows `127.0.0.1:*` / `localhost:*` only. Do not attempt to expose ports externally or bypass the egress policy.

## 4. Lease and pod lifecycle (`workspace-ctl`)

Use the scoped in-pod helper with `--json`:

```sh
workspace-ctl status --json
workspace-ctl extend --json
workspace-ctl stop --json
```

- While the user's SSH tunnel is connected, automatic heartbeats slide `stop_at` forward up to `hard_end` (typically 8 hours from start/extend).
- Run `workspace-ctl extend --json` if a long task approaches `hard_end` and the user wants to keep the pod running.
- Run `workspace-ctl stop --json` only when the user asks to shut the pod down (it keeps the `/work` PVC).
- **Never rely on auto-wake.** Once a pod stops, SSH connections fail fast with `workspace_stopped`. Tell the user to resume from their Windows VDI with `agent-devbox open <name>`.

## 5. Data and secret hygiene

- **Never** read, print, inspect, echo, or commit anything under `/run/secrets/sbu/`, `.env` files, API tokens, or connection credentials.
- Prefer SBU wrapper libraries documented in the accompanying SBU skill under `/opt/agent-devbox/skills/`.
- Summarize **shapes, schemas, counts, and aggregates** rather than dumping raw database rows or large DataFrames into chat.
- **Never** commit data exports or secrets to `/work/repo`:
  - Blocked patterns: `.csv`, `.parquet`, `.xlsx`, `.sqlite`, `.db`, `.env`, private keys, blobs > 10 MB.
  - Keep temporary exports strictly in `/work/scratch/` and remove them when finished.
- Note that `/work` is a single PVC that is not automatically backed up until pushed to Git (or when Git pass-through is enabled in Phase 2).
