# Managed applications verification

**The lab checks passed on 2026-12-21.** A builder's agent created an app from the starter, edited and saved it, built a release with no credentials in reach of app code, served it for review, published it after a browser confirmation, rolled it back, shared it with a named viewer and removed that viewer. This ran with real binaries on Linux, and again on a disposable K3s cluster behind Traefik. **Nothing ran against GitHub, AKS, ACR, Windows or OpenCode.** Those checks are listed in [porting.md](porting.md), section 6.

This report omits host identifiers, network addresses and tokens. Bob, Carol and Dana are sample accounts. **Live pass** means the check ran on the named stack. The design is in [apps.md](apps.md).

## What ran

| Check | Stack | Result |
| --- | --- | --- |
| `./scripts/check.sh` | Format, Clippy with warnings denied, 332 tests in six crates on PostgreSQL 16, the server's again with Kerberos, public hygiene, pipeline rules, ShellCheck, Helm lint and renders | **Pass.** The container test and three test helpers are ignored there |
| PostgreSQL stores | PostgreSQL 16.16, fresh and upgraded from version 3 | **Live pass.** Migration 0004 applied to a seeded database and kept its rows |
| `scripts/apps-e2e.py` | Real API, PostgreSQL, local Git source, helper, CLI, MCP adapter and release build. A stand-in deployer follows the real one's passes | **Live pass**, eight scenarios in 135 s with real image builds, and nine with `--skip-build`, which adds the build script's own offline case |
| `scripts/apps-cluster-e2e.py` | K3s v1.37.4 and Traefik 3.8.1 in a throwaway VM. Real deployers, each with its own ServiceAccount token, real `skopeo`, a registry and the chart's app-side objects | **Live pass**, eleven groups of checks in 302 s from no cached images |
| `scripts/template-check.sh` | Starter, workspace image and release recipe in Docker | **Live pass**, twice from an empty builder |
| Backup and restore | The chart's `files/backup.sh` and `restore.sh`, PostgreSQL 16 | **Live pass**, including a password with reserved characters |
| Admission policy rules | The K3s API server, with the deployer's own token. A CEL library, 296 cases, before the Ingress annotation rule was tightened | **Live pass** for the cases below. The 296 cases were not repeated for the tightened rule |
| OpenCode profile | Published schema, `install.ps1` in Linux PowerShell 7 with stubbed permission calls | **Pass with fixtures.** Never run in OpenCode or on Windows |
| Release workflow | `scripts/pipeline-check.py` (38 unsafe variants refused) and actionlint | **Static pass.** No Actions run |

## By review finding

| Finding | Evidence |
| --- | --- |
| 1 · One platform workflow, approval in PostgreSQL | **Live pass on local Git.** `main` was absent until production reported release 1 serving, moved to release 2 when it was promoted and stayed there on rollback. The app answered its owner as soon as the rollback was done. A JSON post, a post without browser navigation headers, one with `Origin: null` and one with a bearer token for a sign-in left the confirmation pending. |
| 2 · Build holds no credentials | **Live pass in Docker.** A probe in code that runs during the build saw one loopback interface, no DNS, no route to a public address or the metadata address, no Docker socket and no secrets. The build job has no checkout, token or secret, checked by the rules script. The dev deployer imported the archive with `skopeo` and the registry held the digest. |
| 3 · Frozen dependencies | **Live pass.** A `postinstall` added to `package.json` was refused by the helper, by the API (409) and by the recipe in 1.2 s before any install. |
| 4 · Remote-only editing | **Live pass for the adapter**, 32 tools over one session per chat. A second chat got `writer_session_active`, a take-over worked and the first chat got `writer_session_replaced`, for its save and for its attempt to stop the workspace. **The desktop profile is untested in OpenCode.** |
| 5 · Crash-safe save | **Live pass.** The API was stopped after the branch moved and before the database write. A retry of the same request produced one commit. An edit made between the crash and the retry was not in it. Status alone also completed it. A 532 KiB file and a file with a credential-shaped line were named and left out while the rest was saved. A disk with unsaved edits was held for 14 days, listed for the administrator and discarded on request. |
| 6 · Recovery | **Live pass.** After a restore, only owners could view and confirmations were refused until `admin reconcile` ran, which was refused until both deployers had reported. A release published after the dump was live again after one reconcile. A viewer added after the dump stayed removed. A pause made after the dump survived. Deployers pointed at an emptied database removed none of 15 objects. |
| 7 · Viewing | **Live pass behind Traefik.** No session redirected to sign-in on the app origin. The app received `X-Adb-User` and no `Cookie`. A forged identity header, its underscore alias and a forged or foreign session cookie did not get through. A protocol upgrade was refused. A missing Middleware answered 404. After removal, the next request was refused in 0.01 s. |
| 8 · Containment | **Live pass on K3s.** The pod ran as a non-root user with a read-only root, no service account token and an image pinned by digest. From inside it, DNS, the API, the registry, the Kubernetes API and a public address were all unreachable. Another namespace could not reach it around the proxy. The deployer's own token could not mount a Secret, use `envFrom`, claim a host outside the apps domain, publish a route without forward auth, add an annotation of its own to a route or delete the default-deny policy. |
| 9 · Workspace size | **Pass in Docker limits.** At 1 CPU and 1536 MiB with no network, the preview, checks and one Chromium screenshot peaked at 864 MiB of process memory with no out-of-memory kill. It also passed at 1024 MiB with little headroom. The catalog entry asks for 2 GiB. Not measured in a pod. |
| 10 · GitHub organization | **Fixture only.** `GitHubHost` ran against a fake server that checks every token is narrowed to one repository except repository creation and the property search. |

## Review of the finished code

Two independent reviews read the code after the first end-to-end run. Neither found a way for app code to reach a credential, the network or another app. They found six defects that mattered, all fixed with a test that failed first:

1. The portal accepted the same credentials as the API, so a script could confirm a release.
2. Rollback accepted any built release, including one never reviewed.
3. The API recorded deployer reports without comparing them with what it had asked for.
4. A deployer would delete live apps that a restored database had forgotten, and a restore brought back access removed after the dump.
5. The build workflow held a GitHub App key that could write every app repository. It now uses a third, read-only App.
6. Reading one commit cost three GitHub calls per file from a budget all apps share.

A seventh would have stopped every real confirmation: the portal sent `Referrer-Policy: no-referrer`, which makes a browser post the form with `Origin: null`. Tests had set the header by hand.

## Not run, and known limits

- **GitHub.** No organization, App, repository, Actions run or registry push. The REST details marked `PORT: verify` are unconfirmed.
- **Windows and OpenCode.** The managed profile, `install.ps1`, the folder permission checks and both acceptance tests. Whether OpenCode sends a chat ID with every tool call comes from its documentation.
- **The 60-second response cut** was not measured. The starter has no route that holds a response open, and none that sets a cookie, so stripping `Set-Cookie` was not exercised either.
- **A confirmation does not prove a person was present.** It must be a browser form post from the portal page. A program running as the owner with their Windows sign-in could imitate that. The desktop profile's shell deny and the second person required for a production audience are what stand in the way.
- **The API Deployment with apps enabled, the tunnel and the backup CronJob** were not installed on a cluster. The API and both deployers ran on the host.
- **One read or save per app** is enforced per API process. Run one API replica in the pilot.
- **The lab's local build** needs Docker and `pipeline/` beside the API. The server image ships neither.
