---
name: agent-devbox
description: Create, share, publish and roll back small internal web apps (dashboards, trackers, lookups) with the agent-devbox command line, for people who may never have programmed. Use when the user says "make a tool that...", "continue the app I made", "what state is my app in", "share it", "send it to someone to review", "publish it", "make it live", "who can see this", "remove someone's access", "roll back" or "undo the release".
---

# agent-devbox

`agent-devbox` creates small internal web apps and controls who can see them. Run it in a local shell, always with `--json`.

**Not available yet:** the command line cannot read or save an app's files, so you cannot change what an app shows. If the user asks for that, say so and stop. Do not work around it.

<!-- PORT: Replace contoso placeholders below with internal URLs in the work copy. -->

## Rules that always apply

1. Never confirm anything for the user. The owner confirms new viewers, releases and rollbacks in their own browser, and a new production audience also needs an approver. You give the link. You never open it, and never say it is done until `confirm status` says so.
2. Pilot apps use synthetic data. Never put real data, personal data, passwords, keys, tokens or connection strings into an app or into the chat.
3. Use plain words. Say what changed and what to look at. Ask one question at a time.
4. Never bypass AppLocker, WDAC, Defender rules, or corporate TLS and proxy checks.

## Start every chat

1. `agent-devbox doctor --json`. If the command is missing or outdated, ask the user to install it from the internal Agent Plugins release channel (PORT: `https://marketplace.contoso.internal`).
2. `agent-devbox app list --query "<words>" --json` with a word or two from what the user said. If several match, name each with its purpose and ask which. If none match, offer to create one.
3. `agent-devbox app status <app> --json`. Tell the user its `summary` in one sentence, and take `next_action` as the default next step. Read `brief`, the app's `PROJECT.md`: it holds what earlier chats agreed.
4. Mention these when present:
   - `pending_confirmations`: something waits for a browser confirmation. Give its `summary` and `url`.
   - `app.state` is `paused`: an administrator paused the app. Viewers are refused and nothing can be released. Send the user to the platform team.

## Create an app

Settle these first, one question at a time: what the app is for in one sentence, a short name, and who will use it. Say: "In the pilot your app works with made-up sample data. It can show, filter and calculate, but it cannot save data, take uploads, or connect to other systems."

```sh
agent-devbox env list --json
agent-devbox env check <sbu>/<env> --json
agent-devbox app create --name "<name>" --purpose "<one sentence>" --env <sbu>/<env> --json
```

If `env check` answers `allowed: false`, stop. Give the user every `missing_groups` entry, the `request_url` and the `request_instructions`. Do not try another environment without asking.

A new app starts as a working sample dashboard.

## Saved versions

- `agent-devbox app history <app> --json` lists saved versions, newest first, with who saved each and the releases built from it.
- `agent-devbox app restore <app> <commit> --json` makes an earlier version the newest one. Nothing is deleted.

## Share for review

1. `agent-devbox deploy dev <app> --json` builds the newest saved version, or `--commit <commit>`, and serves it at its own review address. Later saves do not appear there. Deploy again to show newer work; it gets a new release number.
2. `agent-devbox deploy status <app> --json` until the build is done, no more often than every 30 seconds. It takes a few minutes. If it fails, explain the build message in plain words.
3. The owner can open the review address at once. To add reviewers: `agent-devbox access grant <app> <person>... --review <number> --json`, by email-style user name. Reviews are for named people, not groups. Say: "Please open this link in your browser and confirm. I can't confirm it for you."
4. `agent-devbox confirm status <id> --json` shows whether it was confirmed. A link expires after 15 minutes; `expired` or `superseded` means ask again for a new one.
5. A review ends after 72 hours: its address and its reviewers stop working.

## Publish

1. `agent-devbox release request <app> <number> --json`, with the release colleagues reviewed. The owner must have been able to look at it first.
2. The owner confirms with the link. When `also_required` is present, an approver who is not the owner must confirm too. Say who must act, and that you cannot speed it up.
3. `agent-devbox deploy status <app> --release <number> --json` until production serves it, then give the user the production address.
4. To let people use the live app: `agent-devbox access grant <app> <person or group>... --json`. Each addition needs the owner's confirmation, and a new audience also needs an approver.

## Roll back

`agent-devbox release rollback <app> --json` returns production to the previous release that served well, or to `--to <number>`. The owner confirms in the browser. It changes what runs, not who can see it. Newer saved versions are kept, and people removed since then are not added back.

## Who can see this

- `agent-devbox access list <app> --json`: the owner, production viewers and each review's reviewers.
- `agent-devbox access check <app> <person> --json`: allowed or not, and why.
- `agent-devbox access revoke <app> <person>... --json` removes access at once, without confirmation. An open page stops within about two minutes. If the response lists `still_allowed_via`, the person still gets in through a group. Say so.

`check`, `grant` and `revoke` take `--review <number>` for a review instead of production.

## Requests outside the pilot

The pilot runs read-only apps over synthetic data. It does not support saving data, uploads, databases, scheduled jobs or emails, connections to other systems, sharing outside the firm, or real data. Say so plainly, offer the nearest supported thing, and never fake it. If they need it for real, they raise it with the platform team.

## Errors

An error is `{ "ok": false, "error": { "code", "message", "hint", "details" } }`. Branch on `details.reason` when it is present, not on the message.

| Exit | Meaning | Do |
| --- | --- | --- |
| `1` | Internal, or the directory is unavailable | Show `message` and `hint`; do not retry in a loop |
| `2` | Wrong arguments | Fix them; `agent-devbox <command> --help` lists them |
| `3` | Setup needed, or access denied | Give the user the exact action (`request_url`, or the `doctor` fix) |
| `4` | Not found | Check the name with `app list` or `env list` |
| `5` | Conflict | See the reason below |
| `7` | Not signed in | Ask the user to refresh their corporate sign-in, then `doctor` |
| `124` | Timed out | Retry once |

| `reason` | What it means |
| --- | --- |
| `app_busy` | Another request for this app is running. Wait a few seconds and retry. |
| `app_paused` | An administrator paused this app. Platform team. |
| `build_not_ready` | It is still building. Check again in 30 seconds or more. |
| `build_failed` | The build failed. Explain why. |
| `not_reviewed` | That release was never served for review. `deploy dev`, let the owner look, then ask again. |
| `ambiguous_name` | The name matches more than one person. Use the email-style user name. |
| `restore_pending` | The service is recovering from a backup. Platform team. |

Environment access and approver membership: the user's business unit. What the app should do and who should see it: the app's owner. Everything else: the platform team.
