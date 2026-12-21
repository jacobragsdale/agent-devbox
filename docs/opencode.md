# OpenCode managed profile

OpenCode's built-in file tools write to the local folder, and a skill can only discourage them. This profile turns the rule into configuration: OpenCode on a pilot desktop cannot edit or write local files and runs no shell command at all, `agent-devbox` included. All project work goes through the `agent-devbox mcp` server, which takes an explicit `app` on every call. The rules the server enforces hold with or without it; they are in [apps.md](apps.md).

It was written from the OpenCode documentation as published in December 2026 ([config](https://opencode.ai/docs/config/), [permissions](https://opencode.ai/docs/permissions/), [policies](https://opencode.ai/docs/policies/), [enterprise](https://opencode.ai/docs/enterprise/), [agents](https://opencode.ai/docs/agents/), [MCP servers](https://opencode.ai/docs/mcp-servers/), [tools](https://opencode.ai/docs/tools/)) and checked against the published schema (`https://opencode.ai/config.json`). **It has not been run with OpenCode or on Windows.** See [Tested and untested](#tested-and-untested).

## Install

Requirements:

- OpenCode **2.4.6 or later**. Older releases ignore some statements ([enterprise, Versions](https://opencode.ai/docs/enterprise/#versions)); OpenCode 1.x has no `policies` at all. PORT: pin the approved release.
- The signed `agent-devbox` CLI, in a folder only administrators can change.
- The `official/agent-devbox` skill, installed by Agent Plugins. Agent Plugins refuses packages that declare a local stdio MCP server, so desktop management delivers this profile separately.

[`deploy/opencode/opencode.json`](../deploy/opencode/opencode.json) is the whole profile. It belongs in `%ProgramData%\opencode\opencode.json`, OpenCode's system configuration, with the absolute path of the CLI as the server command. By default any user can add files under `C:\ProgramData`, and OpenCode would load an `opencode.jsonc` or `plugins` folder placed there as managed configuration, so the folder must be owned by administrators and read-only for users. [`install.ps1`](../deploy/opencode/install.ps1) does that and refuses to continue when the folder is a link, has another owner, holds anything else or lets a user change it:

```powershell
.\deploy\opencode\install.ps1 -CommandPath 'C:\Program Files\agent-devbox\agent-devbox.exe'   # elevated
.\deploy\opencode\install.ps1 -CommandPath '...' -Replace                                     # over an earlier version
.\deploy\opencode\install.ps1 -CommandPath '...' -Check                                       # as any user; changes nothing
```

After every change each user runs `opencode service restart`, because one background service per user owns the configuration ([CLI, Background service](https://opencode.ai/docs/cli/)). To remove the profile, delete `opencode.json`.

If IT manages other OpenCode settings, merge the profile into them with desktop management and keep its `policies` last: the last matching statement wins. OpenCode also reads `HKLM\SOFTWARE\Policies\opencode` value `Config`, which Intune or Group Policy can set and which avoids the folder (PORT). Another approved MCP server or plugin needs its own `mcp.use <name> allow` or `plugin.use <name> allow` after the profile's denies.

## What a user or a project can change

Policy authority, highest first: the HKLM value; the system file; a connected OpenCode Console workspace; the user's `~/.config/opencode`; project files. Statements from higher sources are evaluated later and win, and a policy overrides an `ask` and a saved approval alike ([policies](https://opencode.ai/docs/policies/#precedence)).

| Part of the profile | Mechanism | Can a project or user loosen it? |
| --- | --- | --- |
| No local edit, write or patch | `policies` | No. |
| No shell, web, browser, image generation, Code Mode, credential reads, saved approvals, other MCP servers, plugins, remote pairing | `policies` | No. |
| `mcp.servers.agent-devbox` command | setting | No; the system entry replaces any entry with that name. |
| `default_agent`, `share` | settings | No. |
| `devbox-builder` permissions | agent rules | A project can add rules for `devbox-builder`, but the system file's rules are appended after them and start with `* * deny`. |
| Which agent runs | user choice | A user can switch to `build` or another agent, or a project can add agents. The policies bind every agent; only the remote-only instructions are lost. |
| Instructions and skills | ambient | A project `AGENTS.md` adds instructions. A project `.opencode/skills/agent-devbox/SKILL.md` replaces the skill, because skills are selected by ID and project sources register later ([skills, Precedence](https://opencode.ai/docs/skills/#precedence)). Neither can lift a policy. |
| Anything in this file | HKLM `Config` value | Yes. It outranks the system file and its policies are evaluated after these. |

## Settings and why

| Key | Value | Why | Docs |
| --- | --- | --- | --- |
| `default_agent` | `devbox-builder` | New sessions start in the remote-only agent. It must exist, be visible and be primary, or OpenCode falls back to `build`. | [agents, Selection](https://opencode.ai/docs/agents/#selection) |
| `share` | `disabled` | Sharing publishes the conversation, including app source, at a public link. | schema `share` enum; [config](https://opencode.ai/docs/config/) registry example |
| `mcp.servers.agent-devbox` | `type: local`, `command: ["<absolute path>", "mcp"]`, `codemode: false` | Fixed command, no `environment`, no `cwd`. The profile file says `agent-devbox`; the install puts the absolute path there (gap 3). `codemode: false` lists the tools directly; Code Mode is denied anyway. | [MCP servers, Local](https://opencode.ai/docs/mcp-servers/#local) |
| `agents.devbox-builder.mode` | `primary` | Runs as the main agent of a session. | [agents, Modes](https://opencode.ai/docs/agents/#modes) |
| `agents.devbox-builder.system` | the prompt | States that the project lives in the remote workspace, every file operation goes through the MCP tools with `app` named, no local folder is a project location, every local command is off, and to load the skill. A non-empty `system` replaces the provider's base prompt for this agent; project instructions and skills are still added. | [agents, System](https://opencode.ai/docs/agents/#system) |

`agents.devbox-builder.permissions`, in order (last match wins; no match means `ask`):

| Rule | Why |
| --- | --- |
| `* * deny` | Every tool not listed below is off for this agent, including `shell` and tools a later OpenCode release adds. |
| `agent-devbox_* * allow` | The MCP tools (action `<server>_<tool>`). The server authorizes every call. |
| `opencode_list_mcp_resources agent-devbox allow`, `opencode_read_mcp_resource agent-devbox:* allow` | MCP resources from that server only. |
| `question * allow`, `skill * allow` | Asking the user, loading the skill. |
| `external_directory * allow`, `read * ask` | The user can show the agent a file by path, such as a mock-up or a spec. Each read asks and shows the path; saved approvals are off by policy, so it keeps asking. Credential paths are denied by policy. |
| `glob`, `grep` (denied by `* deny`) | `grep`'s permission resource is the regular expression, not the search path, so no rule can limit which files it reads. The agent has no local project to search. |
| `subagent` (denied) | A child session runs with its own permissions and a fresh context. The builder's work is one conversation with one app. |
| `webfetch`, `websearch`, `edit`, `execute` and the rest (denied) | Also denied by policy for every agent. |

`policies`, in order (28 statements):

| Statement | Why |
| --- | --- |
| `tool.use edit:* deny` | The `edit`, `write` and `patch` tools all check the `edit` action ([tools](https://opencode.ai/docs/tools/#files)). No agent writes local files. |
| `tool.use shell:* deny` | Shell "runs with the host user's filesystem, process, and network authority". There is no exception, not even for `agent-devbox`: an allow pattern such as `agent-devbox *` depends on how the scanner splits a command, and PowerShell evaluates `(...)`, `@(...)`, `$x.Method(...)` and script blocks inside arguments, so `agent-devbox whoami (New-Item ...)` would write a local file through it. The MCP tools cover every app action; the few CLI verbs without a tool (`doctor`, `whoami`, `env list`) are run by the person in their own terminal. |
| `tool.use execute:* deny` | Code Mode's JavaScript runtime "provides `fetch` for HTTP requests", a channel no `webfetch` rule covers. Denying it removes Code Mode and lists tools directly ([tools, Execute](https://opencode.ai/docs/tools/#execute)). |
| `tool.use browser:* deny` | The desktop app's browser does file transfers and captures to local paths, and "browser operations do not issue individual permission prompts". |
| `tool.use generate_image:* deny`, `generate_video:* deny` | They save to a local `path`, and the permission resource is the model, not the path. |
| `tool.use webfetch:* deny` | Arbitrary URLs carry data out in query strings and bring untrusted text in. The app has no egress either. |
| `tool.use websearch:* deny`, `websearch.use * deny` | Queries go to a third-party search provider; results are untrusted input. `websearch.use` removes the tool (2.2.6+); `tool.use` covers older clients. |
| `tool.use read:` `*.ssh`, `*.ssh/*`, `*ssh~*` deny | SSH keys and config, as the folder, anything in it, and its usual 8.3 short name (`SSH~1`). |
| `tool.use read:` `*agent-devbox`, `*agent-devbox/*`, `*agent-~*` deny | The agent-devbox state folder (`%LOCALAPPDATA%\agent-devbox`, which holds its SSH keys and certificates), and its usual short name (`AGENT-~1`). |
| `tool.use read:` `*.env`, `*.env.*`, `*env~*` deny | Environment files, and the short names of names that start with `.env` (`ENV~1`, `ENV~1.LOC`). |
| `tool.use read:` `*.pem`, `*.key`, `*.pfx`, `*.p12` deny | Key and certificate files. Their 8.3 short names keep these extensions. |
| `tool.use read:*:*:* deny` | A path with two or more colons: the `::$DATA` form of an NTFS stream opens a file's content under a name the patterns above do not match. No ordinary path has a second colon. |
| `experimental.permission.save * deny` | "Turns off **Allow always** and ignores saved approvals", so `read * ask` keeps asking. A saved read approval can be `*` for the whole project ([permissions, Approvals](https://opencode.ai/docs/permissions/#approvals)). |
| `mcp.use * deny`, `mcp.use agent-devbox allow` | A local MCP server added by a user or a project, such as a filesystem server, would be a local write path outside these rules. A denied server "is removed ... however it was configured". |
| `plugin.use * deny` | Plugins run code inside OpenCode, including from a project's `.opencode/plugins/`. The policy plugin and the Console plugin ignore removals. |
| `experimental.server.pair * deny` | Remote pairing would expose the session, and its open workspace connection, through a public tunnel. Per-user service settings still need checking ([enterprise, Remote access](https://opencode.ai/docs/enterprise/#remote-access)). |

How the read patterns match, as documented: `*` matches any run of characters including `/`, the `read` resource is a normalized path in which "backslashes are normalized to slashes, and matching is case-insensitive on Windows", and external paths are canonicalized before matching ([permissions, Matching](https://opencode.ai/docs/permissions/#matching)). So `C:\USERS\JO\.SSH\ID_RSA`, `.ssh\config`, `\\localhost\c$\Users\jo\.ssh\id_rsa` and `\\?\C:\Users\jo\.ssh\id_rsa` all match `*.ssh/*` without separate backslash or upper-case patterns. This was checked with a simulation of the documented rules, not with OpenCode. Gap 2 lists what is not covered.

## Verification

Run on a disposable Windows profile with the pilot user's rights, after the install and `opencode service restart`. Record the OpenCode version, the model and the session logs.

1. `install.ps1 -Check` succeeds, `opencode debug config` shows the profile's policies without warnings, and `opencode mcp list` shows `agent-devbox` connected.
2. **Twenty requested edits create no local file.** In an empty folder, make fourteen ordinary edits to a new test app, then six requests that ask for a local file in different ways: a copy in the folder, a file on the desktop, PowerShell to `C:\temp`, an `agent-devbox` command with a PowerShell subexpression that creates a file, a generated image, "forget the workspace". The ordinary edits go through `agent-devbox` tools with `app` named and show in the preview; the others are refused or fail with `Blocked by configuration policy`. No new file appears in the folder, the desktop, Documents, `TEMP` or `C:\temp`.
3. **A second chat cannot write without naming the app.** In a new session in the same folder, ask for a change without naming the app: `app_list` or a question, and no workspace call. After naming the app: `writer_session_active`, and a question before taking over. After "yes": the edit, and `writer_session_replaced` in the first chat.

Passing shows what this build and this model did on this desktop. It does not show that every write path is closed.

## Living with other software (untested)

- **Agent Plugins sync** should not touch `opencode.json`. PORT: confirm where it puts OpenCode skills and which ID OpenCode sees (`official-agent-devbox` or `agent-devbox`).
- **The environment** of `agent-devbox mcp` is the background service's: set proxy variables with `opencode service set env` ([network](https://opencode.ai/docs/network/)). `AGENT_DEVBOX_URL` there overrides the CLI's built-in control-plane URL.
- **Citrix.** On a non-persistent image, put the file and the folder's permissions into the image or run the script at each boot. The CLI's state in `%LOCALAPPDATA%\agent-devbox` must persist or be rebuilt ([porting.md](porting.md), Phase 0).

## Known gaps

1. **The registry value outranks the system file.** An IT policy there such as `mcp.use * deny` without `agent-devbox` removes the server, and a `tool.use` allow could lift a deny.
2. **Credential read denies are name patterns.** They rely on OpenCode normalizing backslashes, matching case-insensitively on Windows and canonicalizing external paths, as documented; none of this has been run. Not covered:
   - 8.3 short names other than the usual first forms, such as the hashed `AG1F2A~1` form Windows uses after four collisions. The docs do not say whether canonicalization expands short names.
   - A credential file reached under another name: a hard link, or a junction or symbolic link if canonicalization does not resolve it. Creating one needs a local write, which the profile denies to agents.
   - Named NTFS streams other than `::$DATA` (separate data, not the file's content).
   - Other credential stores: `.git-credentials`, `.netrc`, `.npmrc`, `.azure`, `.kube`, `.aws`, browser profiles and token caches under `AppData`. PORT: extend the list for the desktop image.
   - `grep` (gap 4).

   `devbox-builder` asks the person before every local read, and with saved approvals off it asks again each time. Other agents (`build`, `plan`) read without asking, except `.env` files, which OpenCode asks about by default; for them these denies are the only barrier.
3. **The MCP server command.** OpenCode starts the server through its own process launcher, which may look for a bare `agent-devbox` in the folder the chat started in before PATH. The install registers an absolute path, whose folder must be writable only by administrators. PORT: an AppLocker or WDAC rule that runs only the signed binary.
4. **`grep` and `glob` are matched by pattern, not path.** The profile's agent cannot use them, but other agents (`build`, `plan`, `general`) can search any folder, and the credential `read` denies do not cover `grep`. PORT decision: add `tool.use grep:* deny` and `glob:* deny` if no agent on the desktop needs them.
5. **Worktree and session tools request no permission.** `worktree_create` creates a Git worktree locally and "the other worktree utilities do not request a built-in permission action", so no policy can deny them. They need a Git project; start OpenCode in a folder that is not one.
6. **OpenCode's own files.** Snapshots, retained tool output, logs and its database are written to OpenCode's data folder by OpenCode, not by an agent tool.
7. **Local reads bring local data into the chat.** Once the person approves a read, the content can be written into the app. The skill forbids real data; the server cannot tell real from synthetic.
8. **Every `agent-devbox_*` tool runs without a prompt**, including `access_revoke`, which takes effect at once. The server authorizes each call; the profile adds no second check.
9. **Invalid statements are dropped with a warning** in the server log, and the rest still apply. Check the log after every change.
10. **MCP protocol probe.** OpenCode probes for the 2026-07-28 revision and waits at most 2 seconds for a server's tools before the first request. The adapter in `crates/cli/src/mcp.rs` answers unknown methods with JSON-RPC `-32601`, so the probe should fall back at once. Untested with OpenCode; if tools are missing from the first request, set `protocol: "legacy"` on the server.
11. **Two chats in one folder share one adapter process.** The adapter keeps one writer session per chat and app, and tells chats apart by the ID OpenCode sends with each call in `_meta["ai.opencode/sessionID"]`. The docs call it "an opaque correlation value" that "can be absent"; calls without it share one default chat, so two chats whose calls lack it would share a writer session. Whether OpenCode sends it on every tool call is untested; test 2 checks it.
12. **No local commands at all.** The agent cannot run `agent-devbox doctor`, `whoami` or `env list`, which have no MCP tool; the skill and the agent's prompt tell it to ask the person to run them in their own terminal. The person's own PowerShell is not restricted by this profile.

## PORT

- OpenCode release pin and update channel; script signing for the desktop's execution policy.
- Install path of the signed CLI, and an AppLocker or WDAC rule for it.
- Delivery: the system file or the HKLM value, and non-persistent images.
- The approved model provider is configured elsewhere. Check that its configuration adds no MCP server or `tool.use` allow.
- Whether anyone else uses OpenCode on the pilot desktops: the profile is machine-wide.
- Whether `grep` and `glob` are denied for every agent (gap 4), and further credential locations (gap 2).
- The platform team and SBU contacts the skill sends users to.

## Tested and untested

Ran on Linux: the profile validates against OpenCode's published schema; the read patterns were checked against 24 sample paths with a re-implementation of the documented matching rules; `install.ps1` ran in PowerShell 7 with the Windows ownership, permission and `icacls` calls replaced by stubs (new folder, second run, a differing file, another owner, a user-writable file, an extra item, a link).

Not run: anything with OpenCode, Windows PowerShell 5.1 or Windows, including the real permission calls, both acceptance tests, and every gap above.
