# Managed applications verification

**The lab checks passed on 2026-12-21**, after the remote workspaces and the MCP adapter were removed. An app was created from the starter, edited in a local folder, saved, built with no credentials in reach of app code, served for review, published after a browser confirmation, rolled back, shared with a named viewer and taken away from that viewer. This ran with real binaries on Linux, and again on a disposable K3s cluster behind Traefik. **Nothing ran against GitHub, AKS, ACR, a corporate directory or Windows.** Those checks are listed in [porting.md](porting.md), section 4.

This report omits host identifiers, network addresses and tokens. Bob, Carol and Dana are sample accounts. The design is in [apps.md](apps.md).

## What ran

| Check | Stack | Result |
| --- | --- | --- |
| `./scripts/check.sh` | Format, Clippy with warnings denied, 190 tests in five crates on PostgreSQL 16, the server's again with Kerberos, public hygiene, pipeline rules, ShellCheck, actionlint, Helm lint and renders | **Pass** |
| Windows cross-check | `cargo check` of the CLI for `x86_64-pc-windows-gnu` with MinGW | **Pass.** Compiled only, never run |
| Database upgrade | PostgreSQL 16, a seeded version 4 database with a workspace and a writer session | **Pass.** Migration 0005 dropped both and kept the app and its audit events |
| `scripts/apps-e2e.py` | Real API, PostgreSQL, local Git source, CLI and release build. The script plays the editing client through the source and save routes. A stand-in deployer follows the real one's passes | **Pass**, seven scenarios in 169 s with real image builds, and eight in 34 s with `--skip-build`, which adds the build script's own offline case |
| `scripts/apps-cluster-e2e.py` | K3s v1.37.4 and Traefik 3.8.1 in a throwaway VM. Real deployers, each with its own ServiceAccount token, real `skopeo`, a registry and the chart's app-side objects | **Pass**, eleven groups of checks in 268 s |
| `scripts/template-check.sh` | Starter, development image and release recipe in Docker | **Pass**, from an empty builder |
| Release workflow | `scripts/pipeline-check.py` (38 unsafe variants refused) and actionlint | **Static pass.** No Actions run |

## What it showed

| Area | Evidence |
| --- | --- |
| Approval in PostgreSQL | `main` was absent until production reported release 1 serving, moved to release 2 when it was promoted and stayed there on rollback. A JSON post, a post without browser navigation headers, one with `Origin: null` and one with a bearer token for a sign-in left the confirmation pending. |
| Build holds no credentials | A probe in code that runs during the build had no DNS and no route to a public address, the Docker gateway or the metadata address. The build job has no checkout, token or secret, checked by the rules script. The dev deployer imported the archive with `skopeo` and the registry held the digest. |
| Frozen dependencies | A `postinstall` added to `package.json` was refused by the API (409) and by the recipe in about 1 s before any install. |
| Saves | Only the owner could read the source. The API was stopped after the branch moved and before the database write, and a retry of the same request produced one commit. Status alone also completed it. A save from a copy that was behind was refused and moved nothing. A 532 KiB file and a file with a credential-shaped line were named and left out while the rest was saved. |
| Recovery | After a restore, only owners could view and confirmations were refused until `admin reconcile` ran, which was refused until both deployers had reported. A release published after the dump was live again after one reconcile. A viewer added after the dump stayed removed. A pause made after the dump survived. Deployers pointed at an emptied database removed none of 15 objects. |
| Viewing | Without a session the browser was sent to sign in on the app origin. The app received `X-Adb-User` and no `Cookie`. A forged identity header, its underscore alias and a forged or foreign session cookie did not get through. A protocol upgrade was refused. A missing Middleware answered 404. After removal, the next request was refused in 0.01 s. |
| Containment | On K3s, DNS, the API, the registry, the Kubernetes API and a public address were all unreachable from the app pod, and another namespace could not reach it around the proxy. The deployer's own token could not mount a Secret, use `envFrom`, claim a host outside the apps domain, publish a route without forward auth or add an annotation of its own to one. |
| Preview size | At 1 CPU and 1536 MiB with no network, the preview, checks and one Chromium screenshot peaked at 825 MiB of process memory with no out-of-memory kill. |

## Not run, and known limits

- **Editing from a builder's computer.** The CLI has no command that reads or saves an app's files, so no agent has built an app this way.
- **GitHub.** No organization, App, repository, Actions run or registry push through this code. `GitHubHost` ran against a fake server. The REST details marked `PORT: verify` are unconfirmed.
- **Windows.** The CLI has not run there, and Windows sign-in has not been tried against a real directory.
- **The 60-second response cut** was not measured. The starter has no route that holds a response open, and none that sets a cookie, so stripping `Set-Cookie` was not exercised either.
- **A confirmation does not prove a person was present.** It must be a browser form post from the portal page. A program running as the owner with their Windows sign-in could imitate that. The second person required for a production audience is what stands in the way.
- **The API Deployment and the backup CronJob** were not installed on a cluster. The API and both deployers ran on the host.
- **One read or save per app** is enforced per API process. Run one API replica in the pilot.
- **The lab's local build** needs Docker and `pipeline/` beside the API. The server image ships neither.
