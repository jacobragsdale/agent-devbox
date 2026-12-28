# Managed applications

A builder describes a tool to their own AI agent, tries it, shares it with a few colleagues and publishes it. The agent edits ordinary files in a folder on the builder's computer. The service keeps the source, builds it and runs it.

This is the design the code follows. One rule shapes it: **PostgreSQL and the per-target deployer are the only enforcement points. The source host stores source.** No control depends on a branch rule, a pull request, a required reviewer, an environment approval or an attestation.

Wire types are in [`crates/protocol/src/apps.rs`](../crates/protocol/src/apps.rs). The source host contract is in [`crates/source/src/host.rs`](../crates/source/src/host.rs).

## Pieces

```text
Builder's agent ── files in a local folder
      │ create, pull, push
agent-devbox CLI ── management API ── PostgreSQL
                      │        │
                 SourceHost   portal pages (confirm, admin)
                  (GitHub)
                      ▲
                      │ polls: previews, releases to build, what should run
                      │
             agent-devbox-deployer, one per target
                │                 │                  │
       preview pod (dev)   build pod (dev)   app Deployment
       the draft, live     one release       image by digest
                ▲                                    ▲
                └── forward-auth proxy ── Viewer ────┘
                         │
               GET /gateway/v1/authz on the API
```

| Piece | Where | Holds |
| --- | --- | --- |
| Management API | `crates/server` | PostgreSQL and source host credentials. **No cluster or registry credentials.** |
| CLI | `crates/cli` | The user's sign-in. It can revoke access at once, and can only *request* a grant, a release or a rollback. Those wait for a person on the portal page. |
| Deployer | `crates/deployer`, one per target | That target's namespace RBAC and registry push. Polls the API, applies fixed manifests, reports what it observes. On dev it also runs previews and builds releases. |
| Preview runner | [`examples/apps-dashboard/adb-preview`](../examples/apps-dashboard/adb-preview), in each preview and build pod | One app's files and the SHA-256 of its own token. Builds, checks, serves and photographs them. |
| Source host | `crates/source` | `GitHubHost` at work, `LocalHost` for the lab, `MemoryHost` for tests. |
| Gateway | Traefik 3.8 or later, with its stock `forwardAuth` | A shared secret that proves to the API a request came through the proxy. It asks the API for every request. |

The gateway is configuration for a stock proxy plus routes on the API. The portal is two server-rendered pages on the API.

Operator steps are in [apps-operations.md](apps-operations.md), and the starter and build pipeline in [app-template.md](app-template.md).

## Records

One row per thing, no separate draft, candidate or deployment tables.

| Table | Purpose |
| --- | --- |
| `apps` | ID (12 lowercase alphanumerics), unique slug, name, purpose, SBU, env, owner, state (`active`, `paused`), repository ID and name, template and version, **draft pointer** (commit, tree digest, saved-at), `access_revision`, per-target `revision` counters |
| `releases` | App, number, opaque `release_id`, source commit, build status, run ID and attempt, image digest, evidence, and **requested and observed state for dev and for prod** with the revision, expiry and message of each |
| `grants` | App, scope (`prod` or one review release), principal kind and stable directory ID, display name, expiry, who granted it. A row exists only after confirmation. |
| `confirmations` | Single-use, expiring request bound to the actor role and the exact change (kind, payload, access revision, image digest) |
| `adb_control_flags` | Named marks, such as `restore_pending` |
| `operations` | Idempotency and crash recovery: `(actor, kind, request_id)` unique, state, the inputs persisted **before** any source-host call, and the result |

Roles are **owner** (a column), **viewer** (a grant), **approver** and **admin** (two configured directory groups). Audiences are resolved in one directory, set by `--audience-directory`.

## Source

- One private repository per app, in an organization that holds nothing else. Workflows are disabled on it. Three custom properties record the app ID, its slug and its environment ID.
- Saves advance the `draft` branch. **`main` moves only when a release reaches production**, by fast-forward to that release's commit. A rollback never moves it. Production is the observed release, never a branch tip.
- GitHub's Git Data API refuses an empty repository, so provisioning writes one commit on a branch named `adb-init`. `draft` and `main` start absent.
- GitHub App layout at work: a *provisioning* App (administration, custom properties), a *content* App (contents only, **no Workflows permission**, so GitHub itself refuses a pushed workflow file) and a read-only *fetch* App (contents read). The API holds the first two keys. The platform repository holds only the fetch App's key, so a workflow pushed there cannot write to an app repository. All three are installed on all repositories of the dedicated organization. Every content token and every per-app provisioning token is narrowed to one repository, by ID once the ID is known, and reads ask for read permission only. Two calls cannot be narrowed and use an organization-wide provisioning token: creating a repository, and searching the organization by custom property during reconcile.
- No pull requests, candidate branches, protected-branch checks or environment approvals.

### Save

Saves happen when the agent asks. Nothing saves in the background. The app's owner sends them, and must still have access to its environment.

1. The client sends the complete project tree (`SaveRequest`) with the commit it was based on.
2. The server validates it ([`validate_save`](../crates/source/src/validate.rs)). A change to a **frozen dependency file** refuses the whole save with `dependencies_frozen`. Any other refused file (suspected credential, workflow file, generated output, oversize, binary) is **named and left out**, the previous saved version of that path is kept, and the rest is saved as `saved_partial`. A client may leave an oversize file out and list its path as skipped, and the server treats it the same way. One read or save runs per app at a time, and the next waits for its turn. An app whose template version is not installed refuses saves (`template_unknown`) until an administrator fixes it.
3. The server writes the operation row with parent, tree digest, author, message and a **commit timestamp** truncated to the second.
4. It creates the commit on the host from that row, records the commit ID on the operation, advances `draft` without force, then updates the draft pointer and marks the operation done.

A retry with the same `request_id` rebuilds the same commit from the persisted row. If the service died after the ref moved, the retry finds `draft` already at that commit and finishes the bookkeeping. One commit, no conflict. A save based on any other commit than the draft's is refused with `save_parent_mismatch` and nothing moves, so a folder that is behind cannot overwrite newer work.

### Dependencies

Each template version lists its frozen files (both lockfiles and both manifests) with their SHA-256. The server refuses a save when one differs. The build installs offline from the same locks, so an added package could never build. The agent is told to offer a supported alternative or a template upgrade request. The template is scanned once per version, not per app.

## Preview

The builder's agent has no Node, Python or server on its computer, so the service runs the app while it is being changed. `agent-devbox push` saves, then waits for the result: the link, a picture of the page and five checks (page build, types, page tests, API tests, page opens). On the lab's cluster a small change takes about ten seconds and an app's first push about 45, most of that to start its pod.

1. A save marks the app's preview as wanted. The API starts nothing itself.
2. The dev deployer holds a long poll on the API and learns of it at once. It keeps **one pod per app**, from the template's development image, and sends the runner in it the files of the newest commit. The packages are already in the image, so a push builds only the app.
3. The runner builds the pages, starts the backend and reports `ready`, then runs the checks and takes the picture. The deployer passes each report on. A newer push replaces the work on an older one.
4. A build that fails keeps the last good page up, and the report says so with the file, the line and the reason.

The preview's address, `<slug>-preview.<dev domain>`, opens for **the owner only**. It can never be shared: it changes with every push. Sharing makes a release, which does not. The pod stops four hours after the last push and comes back with the next one. One owner has at most five previews running, and everybody together 30: one more stops the one pushed to longest ago. The preview only ever shows the newest saved version, so a push that another computer overtook says that it was not checked.

A pod that is lost twice while it runs an app's work is reported as the app's own problem (too much memory or disk). Any other failure of the pod is reported as the platform's, and is tried again.

The pod runs code nobody has reviewed. It has no egress, no service account token and a read-only root. Only the gateway reaches the app's port and only the deployer reaches the runner's. The runner's token is derived from the deployer's own and the pod's name, and the pod holds only its hash.

## Release

1. **Freeze.** `share` and `publish` write a release row for the newest saved commit.
2. **Build.** Who builds is a setting of the API (`--builds`), and neither way lets the app's code near a registry.
   - `deployer`: the dev deployer starts a **new pod for this release**, sends it that commit and nothing else, and waits for the same five checks. It takes the built pages from the runner, which recorded them before any of the app's own code ran, and the backend's files from the API. It adds them as one layer to the template's shared runtime image and writes `image.tar` and `evidence.json`. A release is a few hundred kilobytes, and every app of a template version runs on the same Python and packages.
   - `pipeline`: the API dispatches the single platform workflow with the app ID, repository ID, commit and `release_id`. It has two jobs, and neither can push an image. *fetch* uses the read-only fetch App to mint a token narrowed to that repository ID, checks the repository's `adb-app-id` property against the input and uploads the tree at that commit. *build* has `permissions: {}`, no checkout, no secrets and no OIDC, and receives the tree and the recipe as artifacts. It runs the central recipe over the tree and uploads `image.tar` and `evidence.json`.
3. **Import.** The dev deployer takes the result of exactly that build (with `pipeline`, the artifact of that run and attempt), checks `evidence.json` against the desired record, pushes the archive under a name taken from the app ID and reports the digest the registry stored.
4. **Review.** The dev deployer serves the image on a fresh origin for this release. The owner sees it first. Named reviewers are added by a confirmed grant and expire with the review after 72 hours.
5. **Publish** (`publish`). The owner confirms in the browser. The confirmation is bound to the release, image digest and access revision, so it ends when someone who can open the live app is added or removed. Only a release whose review was observed serving can be promoted. The API then requests `serve` on prod at a new revision. The prod deployer copies the image by digest, applies it, and reports. The API fast-forwards `main` and stamps the repository once prod is observed serving.
6. **Rollback** is the same confirmation for a release that has already served production. It never restores earlier grants and never moves `main`. The next edit starts from the healthy release: the server appends its tree to the draft as a new checkpoint when the draft has no later work, and otherwise asks.

Every request carries a per-app, per-target **revision**, and every change of what is requested takes a new one: serve, pause, stop, an expired review, and a review whose build has just been recorded. The deployer stamps it on the Deployment and refuses a lower one. Pause sets desired state to `paused` at a new revision and denies at the gateway at once.

The API believes a deployer only about what it asked for. A report counts when its release, commit, image digest and revision equal the request, and a build counts when the API listed that run for import, the run succeeded and every check in its evidence passed.

A deployer removes only what the API explicitly marks absent. A Deployment the API does not mention keeps serving and is reported, so an empty or restored database cannot take an app down. A pass removes at most five running apps, says so loudly when more are waiting, and leaves those to later passes.

### Containment is the control

Review of a first release does not make release 2 safe. Every app Deployment runs with no egress, no service account token, no secrets, non-root, a read-only root filesystem, bounded scratch and resource limits. Only the gateway reaches its port. **Engineering approves the production audience and the data mode, nothing else**: a new production viewer needs the owner's confirmation and an approver's, and the approver cannot be the owner.

A confirmation link works for a day, because the approver usually gets it in a chat message and opens it later. Confirming one share leaves the other waiting ones alone. **Removing someone ends every waiting confirmation of the app**, including one that would let that person in again.

A confirmation is accepted only as a browser form post from the portal page itself. That stops an agent's tools and casual scripts. It does not prove a person was present: a program running as the owner with their Windows sign-in could imitate the browser, and the owner's own agent is such a program. **The second person's confirmation is the real control**: it stands between such a program and a new production audience. Proof of presence (Windows Hello) is a later step. The pilot's only data mode is `synthetic`. To release, roll back, grant or confirm, the owner must still have access to the app's environment. Removing a viewer and status never need it.

## Viewing

- Each app and each review has its own origin under a site that holds nothing but apps. The management site (API, portal) is a different registrable domain.
- The proxy forwards every request to `GET /gateway/v1/authz`. Without a session the browser is sent to `/_adb/login` on the app origin, which sets a short-lived pre-login cookie and redirects to sign-in on the management site. That returns to `/_adb/callback` on the app origin with a single-use code, accepted only together with the pre-login cookie, so a sign-in cannot be completed in a browser that did not start it. The session cookie is `__Host-adb-session`: host-only, `Secure`, `HttpOnly`, `SameSite=Lax`, bound to that origin. An app's script cannot set a cookie for a sibling or for the portal.
- The proxy strips identity headers and **every cookie** before the app, and `Set-Cookie` from app responses. An app keeps interface state in local storage. A request that registers a service worker is refused, so no cached copy outlives a removed viewer. `/_adb/` on each app origin is a second Ingress that routes to the API with no authorization step, so sign-in can complete.
- The API answers the proxy only when the request carries the gateway secret and the forwarded host. Without them it answers 403. For a request with no session it answers a redirect to sign-in.
- A refusal is one page that names nobody, whether the app is unknown, paused or not shared with the viewer. Removing a viewer matches the directory ID, then the sign-in name, then a display name only when it is unique.
- Authorization is re-evaluated on every request against grants and the directory, cached for at most 60 seconds. The proxy cuts any response after 60 seconds, so a removed viewer loses an open stream within **two minutes**. That bound needs a proxy that can cut a response and refuse protocol upgrades, which is why Traefik 3.8 or later is the only gateway.

## Recovery

A nightly `pg_dump` is kept outside the database volume. The mapping also lives outside PostgreSQL: on each repository (app ID, slug, environment) and on each Deployment (app ID, release, commit, digest, revision). The restore script marks the database as restored. While the mark is set the API lets only owners view apps and refuses confirmations, so access removed after the backup does not come back. The deployers keep running: they refuse the older orders of the restored database and report what really runs. Once each has reported, `admin reconcile` rediscovers apps from stamped repositories, advances draft pointers to the host's heads, records the releases and pauses the deployers observe, invalidates every outstanding confirmation, **suspends every grant** until its owner grants it again, and clears the mark. It is refused before that, because the reports in the dump are as old as the dump. For an app the restored database knows, an old deployment task cannot regain authority because its revision is below the stamped one.

## Not in the pilot

Candidate branches, pull requests, protected-main checks and environment approvals. Background autosave. Transfer, deputy takeover, orphan handling and archive (admin pause stays). Portal pages beyond the confirmation page and one admin list. Renewable review expiry, group grants on reviews, rollback compatibility checks, usage metrics and package inventory. Writes, uploads, app databases, jobs and external sharing.
