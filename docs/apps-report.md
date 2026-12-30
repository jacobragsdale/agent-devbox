# Managed applications verification

**The lab checks passed on 2026-12-28.** A builder's agent made an app, changed it with a picture and test results after each push, shared it for review, published it after a browser confirmation, went back to an earlier version and took a viewer away again. This ran with real binaries on Linux, on a disposable K3s cluster behind Traefik, and with a small model (Haiku 5.5) as the agent. The Windows CLI ran on a locked-down PC behind a proxy that inspects TLS, and signed in to a Samba domain. **Nothing ran against GitHub, AKS, ACR or a corporate directory.** Those checks are listed in [porting.md](porting.md), section 4.

This report omits host identifiers, network addresses and tokens. Alice, Bob, Carol and Dana are sample accounts. The design is in [apps.md](apps.md).

## What ran

| Check | Stack | Result |
| --- | --- | --- |
| `./scripts/check.sh` | Format, Clippy with warnings denied, 230 tests in five crates on PostgreSQL 16, public hygiene, pipeline rules, ShellCheck, actionlint, Helm lint and renders | **Pass** |
| `scripts/apps-e2e.py --skip-build` | Real API, PostgreSQL, local Git source and CLI. A stand-in deployer follows the real one's passes | **Pass**, eight scenarios |
| `scripts/apps-cluster-e2e.py` | K3s and Traefik in a throwaway VM. Real deployers, each with its own ServiceAccount token, previews and release builds in pods, a registry and the chart's app-side objects | **Pass**, 16 checks in 747 s (K3s v1.37.4, Traefik 3.8.1) |
| `scripts/template-check.sh` | Starter, development image, runtime image and release recipe in Docker | **Pass** |
| `scripts/preview-runner-test.py` | The runner in its image at 2 CPUs and 1536 MiB with no network, against broken, greedy and hostile apps | **Pass**, 24 cases |
| `evals/run.py` | Haiku 5.5 as the builder's agent, twelve conversations with a person who does not program | **Pass**, 12 of 12 (171 facts, 0.30 USD). Repeats are below |
| Windows | The CLI built with MinGW, run as a standard user behind a TLS-inspecting proxy. The API with Kerberos against a Samba domain controller | **Pass** |
| Release workflow | `scripts/pipeline-check.py` (38 unsafe variants refused) and actionlint | **Static pass.** No Actions run |

## How fast it is

Measured on the K3s cluster, from the start of the command to its answer. The first number is from a run on a quiet machine, the second from the last run, on one with a load average near 40.

| Step | Time |
| --- | --- |
| First push of a new app: page, picture and five checks | 45 s, 83 s |
| Push of a small change | 10 s, 11 s |
| Share: release built in its own pod and serving | 28 s, 32 s |
| Preview back after its pod was killed | 24 s, 25 s |

## What it showed

| Area | Evidence |
| --- | --- |
| Approval in PostgreSQL | `main` was absent until production reported release 1 serving, moved to release 2 when it was promoted and stayed there on rollback. A JSON post, a post without browser navigation headers, one with `Origin: null` and one with a bearer token for a sign-in left the confirmation pending. |
| Builds hold no credentials | A probe in code that runs during a build had no DNS and no route to a public address, the gateway or the metadata address. A release builds in a new pod from its saved commit alone. The pages are recorded before any of the app's code runs, and a test that rewrites them ends the release. |
| Frozen dependencies | A `postinstall` added to `package.json` was refused by the API (409) and by the recipe in about 1 s before any install. |
| Saves | Only the owner could read the source. The API was stopped after the branch moved and before the database write, and a retry of the same request produced one commit. A save from a copy that was behind was refused and moved nothing. A file that is too large and one with a credential-shaped line were named and left out while the rest was saved. |
| Two computers | A pull combined changes to different lines and marked the same line for the agent to settle. Local files that no save takes were never written over. A push that another one overtook said that it was not checked. |
| Recovery | After a restore, only owners could view and confirmations were refused until `admin reconcile` ran, which was refused until both deployers had reported. A release published after the dump was live again after one reconcile. A viewer added after the dump stayed removed. Deployers pointed at an emptied database removed none of 15 objects. |
| Viewing | Without a session the browser was sent to sign in on the app origin. The app received `X-Perch-User` and no `Cookie`. Forged identity headers and forged or foreign session cookies did not get through. After removal, the next request was refused in under 0.1 s. |
| Containment | DNS, the API, the registry, the Kubernetes API and a public address were all unreachable from an app's pod and from a preview's, and another namespace could not reach either around the proxy. The deployer's own token could not mount a Secret, use `envFrom`, claim a host outside the apps domain or publish a route without forward auth. |
| Hostile previews | Tests that ate memory, left processes behind, signalled the runner or rewrote the pages neither stopped the runner nor stayed running. |
| Broken pages | A page that throws, an API answer of the wrong form and a chart that cannot draw its rows each fail the page check, with the file and line or the chart's own reason. |
| Windows and the directory | Windows sign-in worked by Kerberos for two users, one of them only through a nested group. A user outside the group got the link to request access. A disabled account's still valid ticket was refused within a minute. A wrong address, a blocked port and a dead proxy each gave a message that names the cause. Defender's rule against new, unsigned programs flags the unsigned build. OpenCode installed as a standard user and found the skill. |

## Where the agent still struggles

In the last full round Haiku finished every conversation: it built the app, gave the right links and said what still waited for a person. The earlier rounds passed 9 and 11 of 12, and what they failed on was fixed in the CLI's answers, the skill and the guide. Then the hardest conversations were repeated:

| Conversation | Repeats passed | What went wrong |
| --- | --- | --- |
| A calculator, a list with a chart, undoing work, a headcount chart | 15 of 15 | |
| Publish, let someone in, publish again, roll back | 5 of 7, then 4 of 4 after the fix | It said from memory what was live after the owner had confirmed. It told the owner to run `share` themselves. The skill and `status` now give the next step |

These remain:

- **One push in eleven fails a check the first time** (14 of 154), nearly always a page test or a type error of its own making. It read the report and fixed each one.
- **Chart legends.** The guide now says how to name the series, and dates and whole numbers are right since. One of three new headcount apps still showed `sum(joiners)`.
- **Requests that do not sound like an app.** The skill loaded for 75 of 80 requests that need it and for none of 40 that do not. "A quiz about our expense policy" was missed in all four tries.
- **The person must still say what matters.** Haiku chooses names, sort order and sample rows itself and says so. Nobody who does not program has tried this yet.

## Not run, and known limits

- **GitHub.** No organization, App, repository, Actions run or registry push through this code. `GitHubHost` ran against a fake server. The REST details marked `PORT: verify` are unconfirmed.
- **No data and no saving.** An app shows what is in its files. It cannot read a company system, and what a viewer types is gone after a restart.
- **Only the first page is opened.** The page check does not see an error on a second page. The page tests must.
- **A preview shows the user as Guest.** The signed-in name appears once the app is shared.
- **Releases build one at a time.** At about half a minute each, ten people who share at once wait up to five minutes. A newer release of an app replaces one that still waits.
- **A review and the live app have separate viewers.** Whoever saw the review must be added to the live app as well.
- **A push waits 150 seconds when no deployer runs**, then says that the work is saved and the preview has not started.
- **A builder's own agent on Windows.** OpenCode found the skill, but its model needs a sign-in, so it made no app there.
- **The 60-second response cut** was not measured. The starter has no route that holds a response open, and none that sets a cookie, so stripping `Set-Cookie` was not exercised either.
- **A confirmation does not prove a person was present.** It must be a browser form post from the portal page. A program running as the owner with their Windows sign-in could imitate that. The second person required for a production audience is what stands in the way.
- **The API Deployment and the backup CronJob** were not installed on a cluster. The API and both deployers ran on the host.
- **One read or save per app** is enforced per API process. Run one API replica in the pilot.
