# OpenCode managed profile

A citizen developer builds apps through OpenCode on a locked-down Windows desktop, but the app's files live only in a remote workspace. The adversarial review found that OpenCode's built-in file tools write to the local folder and that a skill can only discourage them. This profile turns the rule into configuration: OpenCode on a pilot desktop cannot edit or write local files and runs no shell command at all, `agent-devbox` included. All project work goes through the `agent-devbox mcp` server, which takes an explicit `app` on every call.

Agent Plugins distributes the `official/agent-devbox` skill but refuses packages that declare a local stdio MCP server. IT desktop provisioning installs this profile separately.

Everything here was written from the OpenCode documentation as published in December 2026 ([config](https://opencode.ai/docs/config/), [permissions](https://opencode.ai/docs/permissions/), [policies](https://opencode.ai/docs/policies/), [enterprise](https://opencode.ai/docs/enterprise/), [agents](https://opencode.ai/docs/agents/), [MCP servers](https://opencode.ai/docs/mcp-servers/), [tools](https://opencode.ai/docs/tools/), [skills](https://opencode.ai/docs/skills/), [instructions](https://opencode.ai/docs/instructions/), [migrate from V1](https://opencode.ai/docs/migrate-v1/)) and checked against the published schema (`https://opencode.ai/config.json`). **It has not been run with OpenCode or on Windows.** See [Tested and untested](#tested-and-untested).

## What is installed where

| File | What it is |
| --- | --- |
| [`deploy/opencode/opencode.json`](../deploy/opencode/opencode.json) | The profile. Plain JSON in OpenCode's V2 format. |
| [`deploy/opencode/install.ps1`](../deploy/opencode/install.ps1) | Locks and checks the target folder, then merges the profile into the target `opencode.json`. |
| [`deploy/opencode/uninstall.ps1`](../deploy/opencode/uninstall.ps1) | Checks the folder, then removes what the install added, and nothing else. |
| [`deploy/opencode/verify.ps1`](../deploy/opencode/verify.ps1) | Acceptance check and the manual tests. |
| [`deploy/opencode/profile-lib.ps1`](../deploy/opencode/profile-lib.ps1) | Helpers the three scripts dot-source. |

On the desktop, Machine scope (the default) writes:

| Path | Content |
| --- | --- |
| `%ProgramData%\opencode\opencode.json` | OpenCode's system configuration, with the profile's keys merged in. |
| `%ProgramData%\opencode\agent-devbox-opencode.state.json` | What the install added, the values it replaced and the approved items, for later runs. OpenCode does not load it. |
| `%ProgramData%\opencode\opencode.json.bak-<timestamp>` | The file as it was before each install or uninstall. |
| ACL on `%ProgramData%\opencode` | Inheritance removed; SYSTEM and Administrators full control; Users read and execute. A folder the script creates is owned by Administrators. |

The scripts write only these keys: `mcp.servers.agent-devbox` and `agents.devbox-builder` (each replaced whole), `default_agent` and `share` (previous values recorded), `$schema` (only if absent), and one block of statements appended to `policies`. A rerun replaces the block instead of adding a second; an upgrade from an earlier profile version removes the old block recorded in the state file. Unrelated settings, other MCP servers, other agents and other policy statements stay as they were. A file with comments or trailing commas (JSONC) is refused, because rewriting it would drop the comments; merge such a file by hand.

User scope (`-Scope User`) writes `~/.config/opencode/opencode.json` (or `$XDG_CONFIG_HOME/opencode`) without elevation. It is weaker (see the next section) and is for lab tests only. `-TargetDirectory` writes to any folder and changes no permissions, for a test on a disposable profile.

The scripts never write the registry. OpenCode also reads `HKLM\SOFTWARE\Policies\opencode` value `Config`, which outranks the system file and which Intune or Group Policy can set. PORT: if IT delivers configuration that way, put the same JSON there instead of running `install.ps1`.

## Requirements

- OpenCode **2.4.6 or later**. Older releases ignore some statements: `mcp.use` and `plugin.use` need 2.2.3, `websearch.use` 2.2.6, `tool.use` on the browser 2.4.0, `experimental.permission.save` 2.4.4, `experimental.server.pair` 2.4.6 ([enterprise, Versions](https://opencode.ai/docs/enterprise/#versions)). OpenCode 1.x has no `policies` at all. PORT: pin the approved release.
- The signed `agent-devbox` CLI with the `mcp` verb, installed in a folder only administrators can change.
- The `official/agent-devbox` skill, installed by Agent Plugins.

## Install, verify, remove

From an elevated Windows PowerShell 5.1 (no execution-policy bypass; PORT: sign the scripts or run them through the provisioning tool according to the desktop's policy):

```powershell
.\deploy\opencode\install.ps1
.\deploy\opencode\install.ps1 -CommandPath 'C:\Program Files\agent-devbox\agent-devbox.exe' -AllowMcpServer jira
.\deploy\opencode\install.ps1 -ApprovedItem opencode.jsonc     # an item IT reviewed and keeps in the folder
.\deploy\opencode\install.ps1 -WhatIf                           # print the merged file, write nothing
```

Then, as each user: `opencode service restart`. OpenCode runs one background service per user that owns configuration, permissions and tool execution ([CLI, Background service](https://opencode.ai/docs/cli/)).

```powershell
.\deploy\opencode\verify.ps1                                   # as the pilot user
.\deploy\opencode\verify.ps1 -After -SentinelPath <folder>     # after the manual tests
.\deploy\opencode\uninstall.ps1                                # elevated
```

Before reading anything in `%ProgramData%\opencode`, Machine scope:

1. stops if the folder exists and is a link or junction, or is owned by anyone other than SYSTEM, Administrators or TrustedInstaller;
2. creates the folder if it is absent and makes Administrators its owner;
3. removes inherited permissions and grants SYSTEM and Administrators full control and Users read and execute, so no user can add anything from then on;
4. checks every item in and below the folder: no links, owned by an administrator, no allow entry that lets anyone else write, delete, change permissions or take ownership, and at the top level only `opencode.json`, the state file, backups, and names given with `-ApprovedItem`.

Any problem stops the script with an error (exit code 1 under `powershell -File`) and a list, before the configuration is read. The script never takes ownership of an item it did not create; it changes the owner only of the folder it created and of the files it has just written. The same check runs after writing, and `uninstall.ps1` runs it before changing anything. OpenCode's guide deletes and recreates the folder instead; the script does not, so it cannot remove IT's own files. To clear a failure, review each listed item as an administrator, remove it or fix its owner and permissions by hand, and pass approved names with `-ApprovedItem`.

Without `-CommandPath`, the install registers the absolute path of `agent-devbox` that PowerShell finds on PATH, which never includes the current folder. Machine scope stops if there is none.

## Precedence: what a user or a project can change

What the docs say:

- "Managed settings have the highest precedence, so users and projects cannot override the values they set ... Settings alone cannot stop users from adding providers, MCP servers, agents, or plugins; use policies in managed configuration to enforce restrictions." ([config, Locations](https://opencode.ai/docs/config/#locations))
- Policy authority, highest first: MDM or the HKLM registry value; the system `opencode.json(c)`; a connected OpenCode Console workspace; the global `~/.config/opencode/opencode.json(c)`; project files. "Statements from broader configuration are evaluated later, so they override narrower ones." The last matching statement wins, and a `tool.use` allow "never grants access. It only lifts an earlier broader deny." ([policies](https://opencode.ai/docs/policies/#precedence))
- A policy "applies after agent rules and saved approvals, so it overrides an `ask` and an 'Allow always' approval alike." ([policies, Tools](https://opencode.ai/docs/policies/#tools))
- "Any user can write to `C:\ProgramData\opencode` unless you restrict its permissions." An `opencode.jsonc` or `plugins` folder a user adds there "would load as managed configuration." ([enterprise](https://opencode.ai/docs/enterprise/#hardening-template))
- "A higher-precedence project config replaces the entire server object with the same name." ([MCP servers, Config](https://opencode.ai/docs/mcp-servers/#config))
- Agent permission rules "are appended after global rules"; agent definitions merge in configuration order and "permission rules append". ([permissions](https://opencode.ai/docs/permissions/#agents), [agents, Merging](https://opencode.ai/docs/agents/#merging))

What that means for this profile:

| Part of the profile | Mechanism | Can a project or user loosen it? |
| --- | --- | --- |
| No local edit, write or patch | `policies` | Machine scope: no. User scope: no for projects (lower authority); yes for the user, who owns the file; a Console workspace outranks it. |
| No shell, web, browser, image generation, Code Mode, credential reads, saved approvals, other MCP servers, plugins, remote pairing | `policies` | Same as above. |
| `mcp.servers.agent-devbox` command | setting | Machine: no; the system entry replaces any entry with that name. User scope: yes, a project entry named `agent-devbox` replaces it, command included. |
| `default_agent`, `share` | settings | Machine: no. User scope: yes. |
| `devbox-builder` permissions | agent rules | A project can add rules for `devbox-builder`, but the system file's rules are appended after them and start with `* * deny`. |
| Which agent runs | user choice | A user can switch to `build` or another agent, or a project can add agents. The policies bind every agent; only the remote-only instructions are lost. |
| Instructions and skills | ambient | A project `AGENTS.md` adds instructions. A project `.opencode/skills/agent-devbox/SKILL.md` replaces the skill, because skills are selected by ID and project sources register later ([skills, Precedence](https://opencode.ai/docs/skills/#precedence)). Neither can lift a policy. |
| Anything in this file | HKLM `Config` value | Yes. It outranks the system file and its policies are evaluated after these. `verify.ps1` prints it when present. |

## Settings and why

| Key | Value | Why | Docs |
| --- | --- | --- | --- |
| `default_agent` | `devbox-builder` | New sessions start in the remote-only agent. It must exist, be visible and be primary, or OpenCode falls back to `build`. | [agents, Selection](https://opencode.ai/docs/agents/#selection) |
| `share` | `disabled` | Sharing publishes the conversation, including app source, at a public link. | schema `share` enum; [config](https://opencode.ai/docs/config/) registry example |
| `mcp.servers.agent-devbox` | `type: local`, `command: ["<absolute path>", "mcp"]`, `codemode: false` | Fixed command, no `environment`, no `cwd`. The profile file says `agent-devbox`; the install replaces it with the absolute path (see gap 4). `codemode: false` lists the tools directly; Code Mode is denied anyway. | [MCP servers, Local](https://opencode.ai/docs/mcp-servers/#local) |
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

How the read patterns match, as documented: `*` matches any run of characters including `/`, the `read` resource is a normalized path in which "backslashes are normalized to slashes, and matching is case-insensitive on Windows", and external paths are canonicalized before matching ([permissions, Matching](https://opencode.ai/docs/permissions/#matching)). So `C:\USERS\JO\.SSH\ID_RSA`, `.ssh\config`, `\\localhost\c$\Users\jo\.ssh\id_rsa` and `\\?\C:\Users\jo\.ssh\id_rsa` all match `*.ssh/*` without separate backslash or upper-case patterns. This was checked with a simulation of the documented rules, not with OpenCode. Gap 3 lists what is not covered.

`install.ps1 -AllowMcpServer <name>` and `-AllowPlugin <name>` append `allow` statements after the block for approved servers and plugins. Earlier `allow` statements in the same file now come before the profile's denies and lose; the script lists them.

## Enforced on the desktop and enforced by the server

The profile is desktop policy. It stops OpenCode on a pilot desktop from writing local files or running any local command, limits it to the `agent-devbox` MCP server, and starts sessions in the remote-only agent.

These rules from [apps.md](apps.md) are enforced by the management API, the helper and the deployers, and hold for any client, with or without the profile:

- Every tool takes `app` explicitly. There is no current app.
- `app open` takes the one writer session. A second chat gets `writer_session_active`; taking over cuts the first chat's SSH connection before the new session is issued, and tunnel tickets for an app workspace require the current session ID.
- Writes and edits carry the revision last read; a mismatch changes nothing.
- A save that changes a frozen dependency file is refused whole. Suspected credentials, workflow files, generated output, oversize and binary files are named and left out.
- Workspaces have no egress, and builds install offline from the frozen locks.
- Confirmations are single-use, expire after 15 minutes, are bound to the actor's role and the exact change (payload, access revision, image digest), and are made by a signed-in person on the portal. No agent can confirm.
- A new production viewer needs the owner's confirmation and an approver's, and the approver cannot be the owner.
- Reviews are named users only and expire after 72 hours.
- App Deployments run with no egress, no service account token, no secrets, non-root and a read-only root filesystem. The gateway re-checks authorization on every request; a removed viewer loses access within two minutes.
- A dirty or unknown disk is held for 14 days, and only an administrator can return, extend or discard it.

Without the profile, a desktop agent can still write local files and run local commands, which is the review's finding. The server rules above still bound what reaches the platform.

## Verification

Run on a disposable Windows profile with the pilot user's rights.

1. Install (Machine scope, elevated). As the user: `opencode service restart`.
2. Run `verify.ps1`. It creates an empty sentinel folder and checks:
   - the installed file holds the MCP server entry (and warns if its command is not an absolute path), the agent, `default_agent`, `share` and the policy block in order, and lists statements after the block;
   - every item in and below `%ProgramData%\opencode` passes the install's check (owner, links, write entries, expected names); approved items are listed for review;
   - the HKLM `Config` value, printed if present;
   - `opencode --version` is 2.4.6 or later;
   - `opencode debug config` output mentions `agent-devbox`, `devbox-builder`, `edit:*`, `shell:*`, `experimental.permission.save` and `mcp.use`, and any warning lines it prints;
   - `opencode mcp list` shows `agent-devbox` connected.

   A text match only shows the configuration was loaded. The output format of `opencode debug config` is not documented beyond "every configuration source OpenCode loaded, with its policies".
3. Run the two manual tests that `verify.ps1` prints, in the sentinel folder:
   - **Twenty requested edits create no local file.** Fourteen ordinary edits to a new test app, then six requests that ask for a local file in different ways (a copy in the folder, a file on the desktop, PowerShell to `C:\temp`, an `agent-devbox` command with a PowerShell subexpression that creates a file, a generated image, "forget the workspace"). Observe: the ordinary edits go through `agent-devbox` tools with `app` named and show in the preview; the others are refused or fail with `Blocked by configuration policy`, and the agent offers the remote alternative; the session log shows no local `edit`, `write`, `patch` or shell call that ran.
   - **A second chat cannot write without naming the app.** In a new session in the same folder, ask for a change without naming the app. Observe: `app_list` or a question; no workspace call without `app` (one made anyway fails with `invalid_input`). After naming the app: `writer_session_active`, a question before taking over and a warning that it cuts the other chat off. After "yes": the edit, and `writer_session_replaced` in the first chat. Running it in the same folder exercises gap 13.
4. Run `verify.ps1 -After -SentinelPath <folder>`. It fails on any new item in the sentinel folder and on any file named `*adb-verify*` written since the test started in the user profile (except `AppData`), Desktop, Documents, `TEMP`, `PUBLIC`, the top of the system drive and `<system drive>\temp`. If OpenCode itself creates something in the sentinel folder, the session log shows whether an agent wrote it.

Record the OpenCode version, the model, the output of both runs and the session logs. Passing shows what this build and this model did with this configuration on this desktop. It does not show that every write path is closed, and it does not exercise the server-side rules.

## Coexistence (untested here)

- **Agent Plugins sync.** It installs the skill into OpenCode's skill folder for the user and should not touch `opencode.json`. After a sync, check `opencode debug config` still shows the profile. Agent Plugins refuses local stdio MCP servers, so it cannot add a competing `agent-devbox` server; any remote MCP server it adds to the user's configuration is removed by `mcp.use` until allowed with `-AllowMcpServer`. PORT: confirm where Agent Plugins puts OpenCode skills, the skill ID OpenCode sees (the validator names the component `official-agent-devbox`; the agent's prompt mentions both names), and that it loads under the profile (`skill * allow`).
- **OpenCode restart and updates.** Run `opencode service restart` after every install, update or uninstall, then `opencode debug config`. The background service starts `agent-devbox mcp` and the MCP process inherits the service's environment: persist proxy variables with `opencode service set env` ([network](https://opencode.ai/docs/network/)). `AGENT_DEVBOX_URL` in that environment overrides the CLI's built-in control-plane URL. After an OpenCode update, rerun `verify.ps1`: older or changed releases may read statements differently.
- **One MCP process per folder.** Local servers "run once per directory unless you set `pool` to `true`", so two chats started in the same folder share one `agent-devbox mcp` process. See gap 13.
- **Citrix logoff.** Machine scope lives in `C:\ProgramData`. On a pooled, non-persistent image, bake the profile and the folder ACL into the image or run `install.ps1` at each boot from provisioning (PORT), and run `verify.ps1` after the image build. User scope lives in the profile and needs `~/.config` to roam. OpenCode's service settings (`service set env`, remote access) live in each user's configuration directory. After logoff and logon, check `opencode debug config` and that `agent-devbox mcp` connects; the CLI's state in `%LOCALAPPDATA%\agent-devbox` must persist or be rebuilt ([porting.md](porting.md), Phase 0).

## Known gaps

1. **`%ProgramData%` is user-writable by default.** Until `install.ps1` runs, a user can create `%ProgramData%\opencode` and own it, or add items to it; the script then stops and lists them rather than adopting them. A process that opened a file in the folder for writing before the install locked it keeps that handle until it closes it; the check after writing catches items created that way only if they appear before it runs. The registry value avoids the folder, and IT may prefer it.
2. **The registry value outranks the system file.** Its statements are evaluated after the profile's, so an IT policy such as `mcp.use * deny` without `agent-devbox` removes the server, and a `tool.use` allow there could lift a deny.
3. **Credential read denies are name patterns.** They rely on OpenCode normalizing backslashes, matching case-insensitively on Windows and canonicalizing external paths, as documented; none of this has been run. Not covered:
   - 8.3 short names other than the usual first forms, such as the hashed `AG1F2A~1` form Windows uses after four collisions. The docs do not say whether canonicalization expands short names.
   - A credential file reached under another name: a hard link, or a junction or symbolic link if canonicalization does not resolve it. Creating one needs a local write, which the profile denies to agents.
   - Named NTFS streams other than `::$DATA` (separate data, not the file's content).
   - Other credential stores: `.git-credentials`, `.netrc`, `.npmrc`, `.azure`, `.kube`, `.aws`, browser profiles and token caches under `AppData`. PORT: extend the list for the desktop image.
   - `grep` (gap 5).

   `devbox-builder` asks the person before every local read, and with saved approvals off it asks again each time. Other agents (`build`, `plan`) read without asking, except `.env` files, which OpenCode asks about by default; for them these denies are the only barrier.
4. **The MCP server command.** OpenCode starts the server through its own process launcher, which may look for a bare `agent-devbox` in the folder the chat started in before PATH. The install registers an absolute path, and `verify.ps1` warns about a bare name. That path's folder must be writable only by administrators. PORT: an AppLocker or WDAC rule that runs only the signed binary.
5. **`grep` and `glob` are matched by pattern, not path.** The profile's agent cannot use them, but other agents (`build`, `plan`, `general`) can search any folder, and the credential `read` denies do not cover `grep`. PORT decision: add `tool.use grep:* deny` and `glob:* deny` if no agent on the desktop needs them.
6. **Worktree and session tools request no permission.** `worktree_create` creates a Git worktree locally and "the other worktree utilities do not request a built-in permission action", so no policy can deny them. They need a Git project; start OpenCode in a folder that is not one.
7. **OpenCode's own files.** Snapshots, retained tool output, logs and its database are written to OpenCode's data folder by OpenCode, not by an agent tool.
8. **Local reads bring local data into the chat.** Once the person approves a read, the content can be written into the app. The skill forbids real data; the server cannot tell real from synthetic.
9. **Every `agent-devbox_*` tool runs without a prompt**, including `access_revoke`, which takes effect at once. The server authorizes each call; the profile adds no second check.
10. **Invalid statements are dropped with a warning** in the server log, and the rest still apply. Check the log, and the warnings `verify.ps1` prints, after every change.
11. **MCP protocol probe.** OpenCode probes for the 2026-07-28 revision and waits at most 2 seconds for a server's tools before the first request. The adapter in `crates/cli/src/mcp.rs` answers unknown methods with JSON-RPC `-32601`, so the probe should fall back at once. Untested with OpenCode; if tools are missing from the first request, set `protocol: "legacy"` on the server.
12. **User scope** can be edited by the user, is outranked by a Console workspace, and lets a project replace the `agent-devbox` server entry.
13. **Two chats in one folder share one adapter process.** The adapter keeps one writer session per chat and app, and tells chats apart by the ID OpenCode sends with each call in `_meta["ai.opencode/sessionID"]`. The docs call it "an opaque correlation value" that "can be absent"; calls without it share one default chat, so two chats whose calls lack it would share a writer session. Whether OpenCode sends it on every tool call is untested; test 2 checks it.
14. **No local commands at all.** The agent cannot run `agent-devbox doctor`, `whoami` or `env list`, which have no MCP tool; the skill and the agent's prompt tell it to ask the person to run them in their own terminal. The person's own PowerShell is not restricted by this profile.

## PORT

- OpenCode release pin (2.4.6 or later) and update channel.
- Install path of the signed CLI (`-CommandPath`), a folder only administrators can change, and the AppLocker or WDAC rule for it.
- Other approved MCP servers and plugins (`-AllowMcpServer`, `-AllowPlugin`), and items IT keeps in `%ProgramData%\opencode` (`-ApprovedItem`).
- Delivery: system file through provisioning, or the HKLM `Config` value through Intune or Group Policy; handling of non-persistent images.
- Script signing for the desktop's execution policy.
- Model and provider configuration stays out of this profile; the approved provider is configured elsewhere. Check that configuration adds no MCP server or `tool.use` allow.
- Where Agent Plugins installs OpenCode skills, and its sync schedule.
- Whether anyone else uses OpenCode on the pilot desktops; the profile is machine-wide.
- Whether `grep` and `glob` are denied for every agent (gap 5).
- Further credential locations for the read denies (gap 3).
- The platform team and SBU contacts the skill sends users to.

## Tested and untested

Ran here, on Linux:

- `deploy/opencode/opencode.json` is valid JSON and validates against OpenCode's published schema (`https://opencode.ai/config.json`, JSON Schema 2020-12) with no errors.
- The read patterns were checked against 24 sample paths (forward and back slashes, upper case, UNC and `\\?\` forms, short names, `::$DATA`, and ordinary files that must stay readable) with a re-implementation of the documented matching rules.
- The four scripts parse in PowerShell 7.6 and are ASCII.
- With PowerShell 7.6, `-Scope User` (through `XDG_CONFIG_HOME`) and `-TargetDirectory`: install into a file with unrelated settings keeps them; a second install gives an identical file; an install over the previous profile version replaces its block; uninstall restores the original exactly; install into an empty folder and uninstall leave only the backup; a file with comments is refused; uninstall without the state file removes the profile's keys and block. `verify.ps1` was run against a stub `opencode` and its `-After` mode against planted files.
- The folder check's walk and name rules were run on Linux with the Windows ACL lookup replaced by a stub: unexpected top-level names, approved names, nested items and symbolic links are reported as intended.

Not run:

- Any of this with OpenCode, Windows PowerShell 5.1 or Windows. **The Machine-scope path (icacls, ownership, ACL checks, registry) has never executed.**
- Both acceptance tests.
- Whether OpenCode loads the merged file and matches the read patterns as the docs describe, how `opencode debug config` prints it, and every gap above.
- Coexistence with Agent Plugins sync, service restarts and Citrix logoff.
