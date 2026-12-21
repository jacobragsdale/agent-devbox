---
name: agent-devbox
description: Build, change, share, publish and roll back small internal web apps (dashboards, trackers, lookups) that live in a remote agent-devbox workspace, using the agent-devbox MCP tools, for people who may never have programmed. Also manage developer devbox workspaces opened in Cursor or VS Code. Use when the user says "build me a dashboard", "make a tool that...", "continue the app I made", "change my app", "share it", "send it to someone to review", "publish it", "make it live", "who can see this", "remove someone's access", "roll back", "undo the release", or asks to create, open, stop or delete an agent-devbox workspace or check devbox access.
---

# agent-devbox (desktop)

Part A covers apps built through the agent-devbox MCP tools. Part B covers developer workspaces opened in Cursor or VS Code. Appendix A is the CLI for clients without the MCP tools.

<!-- PORT: Replace contoso placeholders below with internal URLs in the work copy. -->

## Rules that always apply

1. An app lives only in its remote workspace. Never create, edit, copy, download or export project files on this computer, even if your client lets you. No local folder is a project location.
2. Pass `app` (the app ID or slug) on every app and workspace tool call. There is no current app. A new chat finds the app first.
3. Never confirm anything for the user. The owner confirms new viewers, releases and rollbacks in their own browser, and a new production audience also needs an approver. You give the link. You never open it, and never say it is done until `confirmation_status` says so.
4. Never add, remove or upgrade packages, and never edit dependency manifests or lockfiles. Use what the template has.
5. Pilot apps use synthetic data. Never put real data, personal data, passwords, keys, tokens or connection strings into an app or into the chat.
6. Nothing saves by itself. Save when the user is happy with a step, and always before stopping.
7. Use plain words. Say what changed and what to look at. Ask one question at a time.
8. You may not be able to run local commands. On a desktop with the managed OpenCode profile every local shell command is off, `agent-devbox` included. Where this skill says to run an `agent-devbox` command and you cannot, ask the person to run it in their own PowerShell window and tell you what it says. Never ask them to paste passwords or tokens.

# Part A: apps

## A1. Start every chat

1. If the agent-devbox MCP tools (`app_list` and the rest) are not available, tell the user their desktop setup is incomplete and send them to the platform team. Appendix A lists what the CLI can still do.
2. Call `app_list` with the user's own words ("the milestone tracker", "my overdue report"). Match on name, slug and purpose. If several match, name each with its purpose and ask which. If none match, offer to create one (A2).
3. Call `app_status`. Tell the user its `summary` in one sentence; it says what is saved and what is live. Take `next_action` as the default next step. Read `brief`, the app's `PROJECT.md`, before changing anything: it holds what earlier chats agreed.
4. Mention these when present:
   - `pending_confirmations`: something waits for a browser confirmation. Give its `summary` and `url`.
   - `held`: earlier unsaved work is held (A11).
   - `editor_session` held by someone else: another chat is editing (A3).
   - `app.state` is `paused`: an administrator paused the app. Viewers are refused and nothing can be released. Send the user to the platform team.

## A2. Create an app

Settle these in conversation first, one question at a time:

- What the app is for, in one sentence (its `purpose`), and a short name.
- Who will use it: only the owner, a few reviewers, or a team.
- Every business rule the user's words leave open. For "overdue": past the due date or past it by some days, calendar or business days, whether closed items count, which time zone. Ask, never guess.
- Say: "In the pilot your app works with made-up sample data, not real data. It can show, filter and calculate, but it cannot save data, take uploads, or connect to other systems."

Then call `app_create` with `name`, `purpose` and `env`, the environment ID `sbu/name`. If the user does not know their environment, there is no tool to list them: ask the person to run `agent-devbox env list` in their own PowerShell window (rule 8) and tell you the IDs, then ask which team's environment to use. Retrying `app_create` with the same `request_id` is safe: it returns the same app.

Then open it (A3), write what was agreed into `PROJECT.md` (purpose, users, definitions, data notes), and save. `PROJECT.md` is how the next chat learns the decisions.

## A3. Open before any workspace tool

Call `app_open` with `app`. It starts or wakes the workspace and gives this chat the writer session.

- `workspace_created: true`: a new disk was filled from the saved draft. A cold start can take a few minutes; say so.
- `writer_session_active`: another chat, possibly the user's own other window, is editing this app. Tell the user and ask whether to take over. Say that taking over cuts the other chat off at once; edits it already made stay in the workspace and this chat can save them. Call `app_open` with `take_over: true` only after the user says yes.
- `writer_session_replaced` on a later call: another chat took over. Stop editing, tell the user, and offer to take it back with the same question.
- `app_not_open` from a workspace tool: this chat has not opened that app, or its connection closed. Call `app_open` again; it renews this chat's own session.

## A4. The edit loop

For each change the user asks for:

1. Find and read: `list_files`, `search_files`, then `read_file`. Note the `revision` it returns.
2. Change: `edit_file` (a list of `edits`, each an exact `old` text and its `new` text) or `write_file` (whole file) with `expected_revision` set to the revision you read. Omit the revision only for a new file. Paths are relative to the project root, such as `frontend/src/App.tsx`; never absolute, never Windows paths.
   - `revision_mismatch`: the file changed since you read it. Read it again and redo the change.
3. Look: `preview` with `action: start` once per session (`status` shows its health and log), then `screenshot` with the `path` of the page you changed, such as `/` or `/milestones`. Look at the image yourself: the change is visible, nothing overlaps, text is readable, numbers are plausible. Read the console errors and failed requests it returns. Fix problems before showing the user. The preview `url` (`http://127.0.0.1:<port>/`) opens in the user's browser on this computer while this chat is connected.
4. Check: `check` runs the template's type checks and tests. Fix every failure your change caused.
5. Show: one sentence on what changed and what to look at. Offer the screenshot.
6. Save when the user is happy with the step (A5).

`run_command` runs a command in the workspace, not on this computer. Use it for the project's own scripts and for diagnosis. Never use it to install packages, reach the internet, or print secrets. It returns the exit code and the end of the output, and stops after `timeout_secs` (default 120).

Keep each step small: one request, one set of edits, one look, one check.

## A5. Save

Call `save` with `app` and a short `message` in the user's words, such as "Highlight overdue milestones in amber".

- `saved`: say so in one sentence.
- `unchanged`: there was nothing new to save.
- `saved_partial`: the files in `rejected` were left out and everything else was saved. For each, tell the user the file and the reason in plain words, fix it, and save again. Until a save comes back `saved`, the workspace still has unsaved changes and stopping holds the disk (A11).
  - `secret_detected`: line `line` looks like a password, key or token. Remove it; pilot apps take no credentials. If it is only sample text, reword it so it no longer looks like one.
  - `file_too_large`: over 512 KB. Shrink it or remove it.
  - `binary_not_allowed`: only small images (png, jpg, webp, ico) and woff2 fonts may be binary. Remove the file.
  - `path_not_allowed`: environment files, keys, spreadsheets, databases, archives, logs and generated folders (`node_modules`, `dist`, `build`) are never saved, and neither are links; an earlier saved version of the path stays in the draft. Remove the file, or put sample values in source code.
  - `workflow_file`: `.github/` belongs to the platform. Remove it.
- `dependencies_frozen`: nothing was saved, because a dependency file differs from the template (`rejected` names it). Put it back exactly. If an edit changed it, reverse the edit. If a command changed it and you cannot reverse it exactly: read and keep the other files you changed (`workspace_status` lists them), ask the user, `sync` with `force` to return the workspace to the saved draft, then redo the other changes. Then tell the user that packages are fixed in the pilot: offer something the template already has, or explain that a newer template is a request to the platform team.
- `save_parent_mismatch`: nothing was saved, because a newer version was saved elsewhere (another chat, or a restore). Use `app_history` to see what and who, and tell the user. To continue: read and keep your changed files (`workspace_status`), ask the user, `sync` with `force` to load the newer version, redo your changes on top, `check`, `save`.
- `save_too_large`: over 600 files or 12 MB. Remove generated or large files, then save.

## A6. History and going back

- `app_history` lists saved checkpoints, newest first, with message, time, author and the release numbers built from each.
- `app_restore` with a checkpoint's commit makes that version the newest draft. Nothing is deleted; the restore is a new checkpoint. If the response has `workspace_sync_required`, call `sync`. `sync` refuses while the workspace has unsaved changes: save them, or ask the user before `sync` with `force` discards them.
- Unsaved changes are not in history. Only saved checkpoints can be restored.

## A7. Share for review

1. Make sure the version to share is saved: `workspace_status` shows no unsaved changes, or save first.
2. `deploy_dev` builds that saved version (or an earlier one, with `commit` from `app_history`) once and serves it at its own review address. Later edits do not appear there. To show newer work, save and call `deploy_dev` again; it gets a new release number.
3. Call `deploy_status` until the build is done. `build_not_ready`: it is still building; tell the user it takes a few minutes and check again no more often than every 30 seconds. `build_failed`: explain the build message in plain words, fix it (`check` usually shows the same failure), save, and call `deploy_dev` again.
4. The owner can open the review address at once. To add reviewers, call `access_grant` with `review` set to the release number and `principals` listing the people, by email-style user name or account name. Reviews are for named people, not groups. The response holds a confirmation link. Say: "Please open this link in your browser and confirm. I can't confirm it for you."
5. `confirmation_status` shows whether it was confirmed. A link expires after 15 minutes; `expired` or `superseded` means ask again for a new link.
6. A review ends 72 hours after it starts: its address and its reviewers stop working. To review again, `deploy_dev` again and add the reviewers again.

## A8. Publish

1. Publish the release colleagues reviewed: `release_request` with that release number (from `app_status` `reviews` or `deploy_status`). `not_reviewed`: that release was never served for review; call `deploy_dev` and let the owner look first.
2. The owner confirms in the browser with the link in the response. If the production audience is new or larger, an approver must also accept it (`also_required`), and the approver cannot be the owner. `approval_required`: that acceptance is still missing. Say who must act (a member of the approver group) and that you cannot speed it up.
3. Call `deploy_status` until production serves the release, then give the user the production address (`prod_url`).
4. To let people use the live app, call `access_grant` with `principals` and no `review`. Groups are allowed here. Each addition needs the owner's confirmation, and a new audience also needs an approver.

## A9. Roll back

- `release_rollback` returns production to an earlier release: the previous one that served well, or the release number given as `to`. The owner confirms in the browser.
- A rollback changes what runs, not who can see it. Saved drafts newer than that release are kept. People removed since then are not added back.
- The next edit starts from the healthy release. If there is no newer saved work, the platform adds that release's version to the draft as a new checkpoint. If there is, it asks which to continue from; ask the user. Then `sync` if the workspace is open.

## A10. Who can see this

- `access_list`: the owner, production viewers and each review's reviewers, with expiry dates.
- `access_check` with one `principal` (and `review` for a review release): allowed or not, and why: owner, a direct grant, a group membership, or the reason they are denied.
- `access_revoke` with `principals` (and `review` for a review release) removes access at once, without confirmation. A removed person loses an open page within about two minutes. If the response lists `still_allowed_via`, the person still gets in through a group grant. Say so: removing their own grant does not take them out of the group. To shut them out, remove the group grant, or ask the group's owner to remove them from the group.

## A11. Stop, and held disks

- Save first (A5) and deal with every rejected file. Then call `app_stop` with a `message`: it saves once more and stops the workspace. If that save is partial or refused, the workspace stops anyway and its disk is held. The live app keeps running; only the editing workspace stops. `writer_session_replaced` means another chat has the app now and nothing was stopped.
- A workspace that stops with unsaved changes, or stops on its own when its time runs out, has its disk held. `app_status` lists it under `held` with `held_until`, 14 days after it was held. Only a platform administrator can return the disk to the owner, keep it longer, or discard it, and the platform deletes it after `held_until`. Say: "Your unsaved changes from <held_at> are kept until <held_until>. If you need them, ask the platform team to return them before then. Otherwise we carry on from your last saved version."

## A12. Requests outside the pilot

The pilot runs read-only apps over synthetic data. It does not support saving or editing data, file uploads, app databases, scheduled jobs or emails, connections to other systems or the internet, sharing outside the firm, or real and personal data. When asked for one of these:

1. Say plainly that the pilot does not support it.
2. Offer the nearest supported thing: a read-only view, a filter, a calculated column, a printable page, sample data shaped like theirs.
3. Never fake it. No local files, no data kept in the browser presented as saved, no hidden copies.
4. If they need it for real, they raise it with the platform team.

| Problem | Who to send the user to |
| --- | --- |
| Tools missing, sign-in fails, workspace will not start, build service broken, held disks, paused apps, template upgrades | Platform team |
| Environment access, data access, approver group membership | The user's SBU (their area's devbox environment owners) |
| What the app should do, who should see it | The app owner |

## A13. Reasons

Errors carry a `reason`. Branch on it, not on the message.

| `reason` | Tell the user | Do |
| --- | --- | --- |
| `writer_session_active` | Another chat is editing this app. | Ask to take over (A3). |
| `writer_session_replaced` | Another chat took over this app. | Stop editing; offer to take it back (A3). |
| `app_not_open` | Nothing. | `app_open` with the same `app` (A3). |
| `revision_mismatch` | Nothing, unless it repeats. | Read the file again and redo the edit. |
| `path_outside_project` | Nothing. | Use a path relative to the project root. |
| `dependencies_frozen` | Packages are fixed in the pilot. | Put the file back (A5); offer what the template has. |
| `save_parent_mismatch` | A newer version was saved from elsewhere. | A5. |
| `save_too_large` | The project is too big to save. | Remove generated or large files; save. |
| `workspace_dirty` | The workspace has unsaved changes. | Save, or ask before `sync` with `force`. |
| `workspace_held` | Earlier unsaved work is held until `held_until`. | A11; the platform team decides. |
| `app_paused` | An administrator paused this app. | Nothing to fix here; platform team. |
| `build_not_ready` | It is still building. | Check `deploy_status` again in 30 seconds or more. |
| `build_failed` | The build failed, and why. | `check`, fix, save, `deploy_dev`. |
| `confirmation_pending` | A confirmation is waiting for you. | Give the link again. |
| `approval_required` | An approver must accept the new audience. | Say who; wait. |
| `not_reviewed` | That version was never put up for review. | `deploy_dev`, owner looks, then `release_request`. |
| `stale_revision` | Something changed meanwhile. | `app_status`, then retry once if still wanted. |
| `read_only_pilot` | The pilot does not support that. | A12. |
| `not_found` | I could not find that. | Check the app with `app_list`, the file with `list_files`. |
| `invalid_input` | Nothing. | Fix the arguments; is `app` missing? |
| `timeout` | It is taking longer than expected. | Retry once; a cold start can take minutes. |
| `internal` | Something went wrong on the platform. | Do not retry in a loop; give the message to the platform team. |

Files rejected in a `saved_partial` save carry `secret_detected`, `file_too_large`, `binary_not_allowed`, `path_not_allowed` or `workflow_file`. The files named in a `dependencies_frozen` refusal carry `frozen_file_changed` (A5).

# Part B: developer workspaces (Cursor, VS Code)

`agent-devbox` also manages plain on-demand Linux workspaces in AKS (`adb-sbu-<sbu>`) and connects Cursor or VS Code Remote-SSH over an authenticated HTTPS/1.1 WebSocket tunnel. No `kubectl`, no manual SSH keys, no local checkouts.

Part B runs `agent-devbox` commands in a local shell. If you cannot run local commands (rule 8), give the person each command to run in their own PowerShell window, without `--json`, and read the result they report.

## B1. Installation and health

```sh
agent-devbox --version
agent-devbox doctor --json
```

- If `agent-devbox` is missing or outdated, ask the user to install or update the signed Windows binary from the internal Agent Plugins release channel (PORT: `https://marketplace.contoso.internal`).
- Never ask the user to paste tokens or passwords into chat.
- Never bypass AppLocker, WDAC, Defender ASR rules, or corporate TLS and proxy checks.
- Read every check in `doctor --json` (proxy, TLS, Kerberos/Entra SSO, server reachability, OpenSSH version, editor detection) before continuing.

## B2. Envelope and exit codes

Always pass `--json`. Success is `{ "ok": true, "data": ... }`; an error is `{ "ok": false, "error": { "code", "message", "hint", "details" } }`, with the `reason` from A13 in `details.reason` where one applies.

| Exit | Meaning | Do |
| --- | --- | --- |
| `0` | Success | Read `data` and continue |
| `1` | Internal, runtime or directory unavailable | Show `message` and `hint`; do not retry blindly |
| `2` | Invalid input or usage | Fix flags or names and retry |
| `3` | Setup required, access denied, or workspace stopped | Give the user the exact action (`request_url`, `open`, or the `doctor` fix) |
| `4` | Not found | Check the env ID, workspace or app name with `env list`, `ws list` or `app list` |
| `5` | Conflict or quota exceeded | Show the quota (`running`/`total`); suggest stopping or removing a workspace |
| `7` | Unauthorized | Ask the user to refresh their corporate sign-in (`doctor --json`) |
| `124` | Timed out | Retry once; a cold start from zero can take minutes |

Stdout JSON is capped at 12 KB; if a response is cut, follow the file it points to.

## B3. Identity, quota and access before creating a workspace

```sh
agent-devbox whoami --json
agent-devbox env list --json
agent-devbox env show <sbu>/<env> --json
agent-devbox env check <sbu>/<env> --json
```

- Run `env check` before `ws up`. If it exits `3` (`allowed: false`), stop. Do not try other environments without asking. Give the user every `missing_groups` entry (`name`, `id`), the `request_url` and the `request_instructions`.
- The server enforces at most 2 running and 5 total workspaces per user.

## B4. Workspace lifecycle

```sh
agent-devbox ws up --env <sbu>/<env> --name <name> --json    # create or resume, idempotent
agent-devbox ws list --json
agent-devbox ws show <name> --json                           # status, lease, image_drift
agent-devbox ws upgrade <name> --dry-run --json              # then without --dry-run, on request
agent-devbox open <name> --json                              # SSH config, wake, launch editor
agent-devbox open <name> --editor cursor --json              # cursor | code | ssh | none
agent-devbox ws extend <name> --json
agent-devbox ws stop <name> --json                           # keeps the disk
agent-devbox ws rm <name> --yes --json                       # deletes the workspace and its disk
```

- Names are 1 to 32 lowercase letters, digits or hyphens (`bond-prices`, not `Bond_Prices`).
- Pass `--yes` to `ws rm` only when the user asked to delete that workspace and its disk.
- `ws upgrade` restarts a running workspace and disconnects its sessions; `/work` is kept.
- Warn that waking a workspace on a scaled-to-zero node pool takes minutes; a warm resume takes 15 to 30 seconds.
- Do not run `agent-devbox ssh-cert` or `ssh-proxy` yourself unless debugging SSH; OpenSSH calls them.
- `ssh-proxy` never wakes a stopped workspace. If a reconnect fails with `workspace_stopped` (exit `3`), run `agent-devbox open <name>`.

## B5. Handing off to the editor

- Code lives in the workspace at `/work/repo`. Do not clone or edit the project on Windows.
- The editor's agent reads `/opt/agent-devbox/skills/`, starting with `official/agent-devbox-workspace` and any SBU skill pinned for the environment.
- In the workspace, the agent uses `workspace-ctl` instead of `agent-devbox`.
- Owner-only previews work through the editor's localhost port forwarding when the dev server binds to `127.0.0.1` in the workspace.

# Appendix A: CLI for apps, without the MCP tools

Use this only when the agent-devbox MCP tools are missing. The CLI manages apps but cannot open one: without the MCP tools you cannot edit, check, preview or save an app from the desktop. Tell the user and send them to the platform team.

On a desktop with the managed OpenCode profile you cannot run these yourself (rule 8). If the person wants to check their app meanwhile, give them the command to run in their own PowerShell window, without `--json`.

Every verb takes `--json` and returns the B2 envelope; branch on `error.details.reason` (A13). Run `agent-devbox app --help` (or `deploy`, `release`, `access`, `confirm`) for arguments.

```sh
agent-devbox app list --json
agent-devbox app create --json
agent-devbox app status <app> --json
agent-devbox app history <app> --json
agent-devbox app restore <app> --json
agent-devbox app stop <app> --json
agent-devbox deploy dev <app> --json
agent-devbox deploy status <app> --json
agent-devbox release request <app> --json
agent-devbox release rollback <app> --json
agent-devbox release history <app> --json
agent-devbox access list <app> --json
agent-devbox access check <app> --json
agent-devbox access grant <app> --json
agent-devbox access revoke <app> --json
agent-devbox confirm status <id> --json
```
