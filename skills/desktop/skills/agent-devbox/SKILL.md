---
name: agent-devbox
description: Discover SBU devbox environments, check security-group access, start/stop/remove isolated AKS Linux workspaces, and open them in Cursor or VS Code Remote-SSH from a Windows Citrix VDI. Use when the user asks to create, open, resume, inspect, extend, stop, or delete an agent-devbox workspace or check devbox access.
---

# Agent Devbox CLI (Desktop)

`agent-devbox` manages isolated, on-demand Linux dev containers running in AKS (`adb-sbu-<sbu>`) and connects Cursor or VS Code Remote-SSH over an authenticated HTTPS/1.1 WebSocket tunnel. No `kubectl`, no manual SSH keys, and no local code checkouts on the Citrix VDI.

<!-- PORT: Replace contoso placeholders below with internal URLs in the work ADO copy. -->

## 1. Check installation and health first

```sh
agent-devbox --version
agent-devbox doctor --json
```

If `agent-devbox` is missing or outdated:
- Ask the user to install or update the signed Windows binary via the internal `agent-plugins` release channel (e.g. `https://marketplace.contoso.internal`).
- **Never** ask the user to paste tokens or passwords into chat.
- **Never** bypass AppLocker, WDAC, Defender ASR rules, or corporate TLS/proxy checks.

Read every check in `agent-devbox doctor --json` (proxy, TLS, Kerberos/Entra SSO, server reachability, OpenSSH version, Cursor/VS Code detection) before continuing.

## 2. Envelope and exit codes

Always pass `--json`. Responses use one envelope:

- Success: `{ "ok": true, "data": ... }`
- Error: `{ "ok": false, "error": { "code", "message", "hint", "details" } }`

| Exit | Meaning | Agent action |
| --- | --- | --- |
| `0` | Success | Read `data` and proceed |
| `1` | Internal / runtime / directory unavailable | Surface `message` and `hint`; do not retry blindly |
| `2` | Invalid input / usage | Fix flags or names and retry |
| `3` | Setup required / access denied / workspace stopped | Stop and give the user the exact action (`request_url`, `open`, or `doctor` fix) |
| `4` | Not found | Verify env ID or workspace name via `env list` / `ws list` |
| `5` | Conflict / quota exceeded | Show current quota (`running`/`total`) and suggest stopping or removing a workspace |
| `7` | Unauthorized | Guide the user to refresh corporate sign-in (`doctor --json`) |
| `124` | Timed out | Retry once or tell the user cold node wake from zero may take minutes |

Note: stdout JSON is capped at 12 KB; if a response spills, inspect the referenced file.

## 3. Check identity, quota, and environment access BEFORE creating a workspace

```sh
agent-devbox whoami --json
agent-devbox env list --json
agent-devbox env show <sbu>/<env> --json
agent-devbox env check <sbu>/<env> --json
```

- Always run `agent-devbox env check <sbu>/<env> --json` **before** calling `ws up`.
- If `env check` exits `3` (`allowed: false` / `access_denied`): **stop immediately**. Do not try alternate environments without asking. Give the user:
  - Every entry in `missing_groups` (`name` and `id`)
  - The exact `request_url`
  - The exact `request_instructions`
- Quotas are enforced server-side: max **2 running** pods and max **5 total** workspaces (PVCs) per user.

## 4. Workspace lifecycle

```sh
# Create or resume a workspace (idempotent) and wait for readiness
agent-devbox ws up --env <sbu>/<env> --name <name> --json

# Inspect existing workspaces, status, lease expiry, and image_drift
agent-devbox ws list --json
agent-devbox ws show <name> --json

# On request, apply the current catalog image. A running workspace restarts,
# disconnecting active sessions and retaining /work. A stopped one stays stopped.
agent-devbox ws upgrade <name> --dry-run --json
agent-devbox ws upgrade <name> --json

# Configure SSH (use --no-ssh-include to manage the user config separately),
# wake if stopped, and launch Remote-SSH
agent-devbox open <name> --json
agent-devbox open <name> --editor cursor --json   # cursor | code | ssh | none

# Extend lease, stop pod (keeps PVC), or permanently delete StatefulSet + PVC
agent-devbox ws extend <name> --json
agent-devbox ws stop <name> --json
agent-devbox ws rm <name> --yes --json
```

Rules:
- Workspace names are `1..=32` lowercase alphanumeric characters or hyphens (`bond-prices`, not `Bond_Prices`).
- Never pass `--yes` to `ws rm` unless the user explicitly asked to delete that workspace and its PVC.
- If `open` or `ws up` wakes a stopped workspace on a scaled-to-zero node pool, warn the user that cold boot takes minutes (warm-node resume is ~15–30 seconds).
- Never invoke `agent-devbox ssh-cert` or `agent-devbox ssh-proxy` directly unless debugging SSH; OpenSSH calls them automatically via `Match exec` and `ProxyCommand`.
- `ssh-proxy` **never** auto-wakes a stopped pod. If a reconnect fails with `workspace_stopped` (exit `3`), run `agent-devbox open <name>`.

## 5. Handoff to the Remote-SSH window

Once `agent-devbox open <name>` launches Cursor or VS Code over Remote-SSH:
- Code lives inside the pod at `/work/repo` — do **not** clone or edit the project locally on Windows.
- The Remote-SSH agent reads `/opt/agent-devbox/skills/` (starting with `official/agent-devbox-workspace` plus any SBU skill pinned in `envs.toml`).
- From inside the pod, the agent manages its own lease and status with `workspace-ctl status|extend|stop --json` instead of the Windows `agent-devbox.exe`.
- Owner-only live previews work via built-in Cursor / VS Code localhost port forwarding when the dev server binds to `127.0.0.1` inside the pod.
