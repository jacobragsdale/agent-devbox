---
name: agent-devbox-workspace
description: Operating rules for AI agents working inside an agent-devbox Linux workspace over Remote-SSH or a terminal. Covers app projects (frontend/, backend/, devbox.toml, PROJECT.md), saving with workspace-ctl app save, frozen dependencies, no outbound network, previews, the workspace lease, stopping safely, read-only secrets and data hygiene. Use whenever running inside an agent-devbox workspace.
---

# Agent Devbox Workspace (in the workspace)

You are inside an isolated, non-root Linux workspace (`UID 1000`, user `dev`) managed by `agent-devbox`. Read this before editing files, installing anything, starting servers or running queries.

There are two kinds of workspace:

- An **app workspace** belongs to one managed app. `workspace-ctl app status --json` succeeds and `/work/repo/devbox.toml` exists. Section 1 applies and overrides sections 3 and 4 where they differ.
- A **developer workspace** is a plain Linux box for code and data work. Skip section 1.

## 1. App workspaces

### Project layout

The project is at `/work/repo`, created from the app's template:

| Path | What it is |
| --- | --- |
| `PROJECT.md` | The brief: purpose, users, business definitions, decisions. Read it first. Update it when the owner decides something. The desktop shows it in `app status`. |
| `AGENTS.md` | The template's instructions for agents. Read it and follow it. |
| `devbox.toml` | Project settings the helper reads: the preview command and the check command. |
| `frontend/` | The web page. |
| `backend/` | The service that gives the page its data. |

Helper state lives in `/work/.adb`. Never edit it and never copy it into the project.

### Commands

```sh
workspace-ctl app status --json                                   # base commit, unsaved changes, changed files
workspace-ctl app check --json                                    # type checks, tests, frozen-dependency check
workspace-ctl app save --message "<what changed, in the owner's words>" --json
workspace-ctl app sync --json                                     # load the saved draft; refused with unsaved changes
workspace-ctl app sync --force --json                             # same, discarding unsaved changes: ask the owner first
```

`save` prints the `request_id` it used. If a save fails part-way, retry with `--request-id <that id>` so it is not saved twice. If an option is refused, `workspace-ctl app --help` is authoritative.

### Saving

- There is no autosave and no Git remote. `workspace-ctl app save` is the only way work leaves this workspace. `.git`, `node_modules`, `dist`, `build`, virtual environments and caches are never saved. A commit or push made here is not saved.
- Save when a step works and the owner is happy with it, and always before stopping.
- `saved`: done. `unchanged`: nothing new.
- `saved_partial`: the files listed in `rejected` were left out; the rest was saved. Fix each and save again: `secret_detected` (remove the credential; apps take none), `file_too_large` (over 512 KB), `binary_not_allowed` (only png, jpg, webp, ico and woff2 may be binary), `path_not_allowed` (environment files, keys, spreadsheets, databases, archives, logs, generated folders, links; an earlier saved version stays), `workflow_file` (`.github/` belongs to the platform).
- `dependencies_frozen`: nothing was saved, because a dependency manifest or lockfile changed. Put it back exactly (next section).
- `save_parent_mismatch`: nothing was saved, because a newer draft was saved elsewhere (a desktop chat, or a restore). Copy the content of your changed files (`app status` lists them), ask the owner, `sync --force`, redo your changes, check, save.
- `save_too_large`: over 600 files or 12 MB in total. Remove generated or large files.

### Frozen dependencies, no network

- The template version fixes the dependency manifests and lockfiles in `frontend/` and `backend/`. `check` and `save` refuse a project where one differs.
- Never run `npm install <package>`, `npm update`, `pnpm add`, `uv add`, `uv lock`, `pip install` or anything that rewrites a lockfile. Installing from the existing locks is part of the template's own commands; use those.
- The workspace has no outbound network. Package registries, CDNs, external APIs and fonts are unreachable, and the built app has no egress either. Do not add code that fetches from the internet.
- If something needs a package the template lacks, tell the owner: use what the template has, or ask the platform team for a newer template.
- If you changed a frozen file by mistake and cannot reverse the change exactly: copy the content of the other files you changed, ask the owner, run `workspace-ctl app sync --force --json` to return to the saved draft, then redo the other changes.

### Preview and data

- `devbox.toml` sets the preview command. The dev server binds to `127.0.0.1` on port 5173. Only the owner reaches it, through their own desktop.
- Pilot apps use synthetic data. Generate sample data in source code or small text files. Never load real or personal data, and never add credentials, connection strings or tokens.
- Apps in the pilot are read-only: no saved user input, uploads, app databases, scheduled jobs or external sharing. Never fake a durable write with a local file or browser storage; tell the owner what the pilot supports.

### Sharing and releasing happen on the desktop

This workspace's token cannot add viewers, build releases, promote to production, roll back, or touch other apps. When the owner wants to share, publish, roll back or check who can see the app, tell them to ask their desktop agent ("share it", "publish it", "who can see this") or run `agent-devbox` on their desktop. Do not try from here.

### Stopping

- Save first, then `workspace-ctl stop --json`. The stop reports whether the disk matches the saved draft.
- A disk that does not match (unsaved changes), or a workspace that stops without reporting (lease end, crash), is held. It is kept for 14 days and only a platform administrator can return it to the owner, extend it or discard it. Then it is deleted.

## 2. Directory layout

| Path | Purpose | Rules |
| --- | --- | --- |
| `/work/repo` | The project | Keep code and project files here only. In a developer workspace it is a Git working tree and `git clean -fdx` must stay safe. In an app workspace it is the app project (section 1). |
| `/work/.home` | Persistent `HOME` | Holds `.cursor-server`, `.vscode-server`, `uv`/npm caches and shell history. |
| `/work/scratch` | Scratch space | Ad-hoc query output, temporary files and exports. Never commit or save. |
| `/opt/agent-devbox/skills/` | Platform and SBU skills (read-only) | Server-cached, digest-pinned skills. Read any SBU skill here for dataset conventions. |
| `/opt/agent-devbox/bin/workspace-ctl` | Scoped workspace helper | Status, lease, stop, and app commands. |
| `/run/secrets/sbu/` | Tier B read-only SBU config and credentials | Mounted only if the environment declares it. **Never read, print, copy or commit.** |

Do not ask for or expect `agent-devbox.exe` here. The Windows CLI runs on the user's desktop; here you use `workspace-ctl`.

## 3. Packages and system access

- There is no `sudo`, no `apt-get` and no setuid binary. Do not try to escalate privileges or change system paths.
- Developer workspaces: install extra Python packages into the project with `uv add <package>` against the internal PyPI mirror. App workspaces: never (section 1).
- Corporate root CA certificates are preconfigured (`SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE`, `UV_NATIVE_TLS=1`, `NODE_EXTRA_CA_CERTS`). Never disable TLS verification (`verify=False`, `--insecure`, `NODE_TLS_REJECT_UNAUTHORIZED=0`).
- Outbound internet is blocked by `NetworkPolicy`. Developer workspaces reach only the approved package mirrors and SBU data endpoints listed for the environment; app workspaces reach none. Cloud IMDS (`169.254.169.254`) is blocked.
- If an OS driver or base package is missing, ask the user to request an updated SBU image through a PR against `catalog/envs.toml`.

## 4. Owner-only live preview

- Bind dev servers (Dash, Streamlit, Vite, FastAPI and so on) to `127.0.0.1` on an unprivileged port, such as `127.0.0.1:8080`. App workspaces use the port in `devbox.toml`.
- Cursor and VS Code Remote-SSH forward localhost ports to the user's desktop for an owner-only preview.
- Reverse port forwarding (`ssh -R`) is disabled (`PermitListen none`), and `PermitOpen` allows only `127.0.0.1:*` and `localhost:*`. Do not expose ports or work around the egress policy.

## 5. Lease and workspace lifecycle (`workspace-ctl`)

```sh
workspace-ctl status --json
workspace-ctl extend --json
workspace-ctl stop --json
```

- While the user's SSH tunnel is connected, heartbeats move `stop_at` forward up to `hard_end` (typically 8 hours after start or extend).
- Run `workspace-ctl extend --json` when a long task nears `hard_end` and the user wants to keep going.
- Run `workspace-ctl stop --json` only when the user asks. It keeps the `/work` disk. In an app workspace, save first (section 1).
- Never rely on auto-wake. Once stopped, SSH fails fast with `workspace_stopped`. Tell the user to resume from their desktop with `agent-devbox open <name>` (developer workspace) or their desktop agent (app).

## 6. Data and secret hygiene

- **Never** read, print, inspect, echo, commit or save anything under `/run/secrets/sbu/`, `.env` files, API tokens or connection credentials.
- Prefer the SBU wrapper libraries documented in the SBU skill under `/opt/agent-devbox/skills/`.
- Summarize **shapes, schemas, counts and aggregates** rather than dumping raw rows or large DataFrames into chat.
- **Never** commit or save data exports or secrets in `/work/repo`:
  - Blocked: `.csv` exports of real data, `.parquet`, `.xlsx`, `.xls`, `.sqlite`, `.db`, `.env`, private keys, archives, blobs over 10 MB.
  - Keep temporary exports in `/work/scratch/` and delete them when finished.
- `/work` is one disk with no automatic backup. In a developer workspace, work survives only once pushed to Git. In an app workspace, only once saved with `workspace-ctl app save`.
