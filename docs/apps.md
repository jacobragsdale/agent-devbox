# Managed applications

A builder describes a tool in their desktop agent, tries it, shares it with a few colleagues and publishes it. **The application outlives the workspace.** The workspace is where its owner edits it.

This is the design the code follows. One rule shapes it: **PostgreSQL and the per-target deployer are the only enforcement points. The source host stores source and runs builds.** No control depends on a branch rule, a pull request, a required reviewer, an environment approval or an attestation.

Wire types are in [`crates/protocol/src/apps.rs`](../crates/protocol/src/apps.rs). The source host contract is in [`crates/source/src/host.rs`](../crates/source/src/host.rs).

## Pieces

```text
OpenCode on Windows ── agent-devbox mcp (stdio, one SSH session) ── management API ── PostgreSQL
        │                         │                                   │        │
   local write, edit        ssh via tunnel                     SourceHost   portal pages
   and shell denied               │                            (GitHub)     (confirm, admin)
                          workspace-ctl tool-server                  │
                          in the private workspace         one platform workflow
                                                           fetch → build → publish
                                                                     │
Viewer ── forward-auth proxy ── GET /gateway/v1/authz        image by digest
                 │                                                   │
          app Deployment  ◄── agent-devbox-deployer (one per target, polls the API) 
```

| Piece | Where | Holds |
| --- | --- | --- |
| Management API | `crates/server`, `--role api` | PostgreSQL, SSH CA, source host credentials, workspace cluster RBAC. **No app-cluster or registry credentials.** |
| Tunnel | `crates/server`, `--role tunnel` | Unchanged. Relays SSH bytes only. |
| Deployer | `crates/deployer`, one per target | That target's namespace RBAC and registry push. Polls the API, applies fixed manifests, reports what it observes. |
| Source host | `crates/source` | `GitHubHost` at work, `LocalHost` for the lab, `MemoryHost` for tests. |
| Helper | `crates/pod-init`, `workspace-ctl` | Workspace token. Runs the tool server, saves and hydrates the project. Commands the agent runs in the workspace run as the same user and can read that token. It can save and read its own app's draft, and nothing else: it cannot share, release or reach another app. |
| Desktop adapter | `crates/cli`, `agent-devbox mcp` | The user's sign-in. One persistent SSH session per open app. |
| Gateway | A stock forward-auth proxy (Traefik `forwardAuth`, ingress-nginx `auth-url`) | A shared secret that proves to the API a request came through the proxy. It asks the API for every request. |

The two server roles are unchanged. The gateway is configuration for a stock proxy plus routes on the API. The portal is two server-rendered pages on the API.

Operator steps are in [apps-operations.md](apps-operations.md), the desktop profile in [opencode.md](opencode.md), and the starter and build pipeline in [app-template.md](app-template.md).

## Records

Migrations `0002_apps.sql` to `0004`. One row per thing, no separate draft, candidate or deployment tables.

| Table | Purpose |
| --- | --- |
| `apps` | ID (12 lowercase alphanumerics), unique slug, name, purpose, SBU, env, owner, state (`active`, `paused`), repository ID and name, template and version, **draft pointer** (commit, tree digest, saved-at), writer session (ID, holder, expiry), `access_revision`, per-target `revision` counters |
| `releases` | App, number, opaque `release_id`, source commit, build status, run ID and attempt, image digest, evidence, and **requested and observed state for dev and for prod** with the revision, expiry and message of each |
| `grants` | App, scope (`prod` or one review release), principal kind and stable directory ID, display name, expiry, who granted it. A row exists only after confirmation. |
| `confirmations` | Single-use, expiring request bound to the actor role and the exact change (kind, payload, access revision, image digest) |
| `adb_control_flags` | Named marks: `restore_pending`, and one per app whose open workspace must sync |
| `operations` | Idempotency and crash recovery: `(actor, kind, request_id)` unique, state, the inputs persisted **before** any source-host call, and the result |
| `workspaces` (altered) | `app_id`, `disk_state` (`clean`, `dirty`, `unknown`), `held_until`, `held_reason`, `held_at` |

Roles are **owner** (a column), **viewer** (a grant), **approver** and **admin** (two configured directory groups). Audiences are resolved in one directory, set by `--audience-directory`.

## Source

- One private repository per app, in an organization that holds nothing else. Workflows are disabled on it. Two custom properties record the app ID and slug, and three more record the live release.
- Saves advance the `draft` branch. **`main` moves only when a release reaches production**, by fast-forward to that release's commit. A rollback never moves it. Production is the observed release, never a branch tip.
- GitHub's Git Data API refuses an empty repository, so provisioning writes one commit on a branch named `adb-init`. `draft` and `main` start absent.
- GitHub App layout at work: a *provisioning* App (administration, custom properties), a *content* App (contents only, **no Workflows permission**, so GitHub itself refuses a pushed workflow file) and a read-only *fetch* App (contents read). The API holds the first two keys. The platform repository holds only the fetch App's key, so a workflow pushed there cannot write to an app repository. All three are installed on all repositories of the dedicated organization. Every content token and every per-app provisioning token is narrowed to one repository, by ID once the ID is known, and reads ask for read permission only. Two calls cannot be narrowed and use an organization-wide provisioning token: creating a repository, and searching the organization by custom property during reconcile.
- No pull requests, candidate branches, protected-branch checks or environment approvals.

### Save

Saves happen when the agent asks and before a stop. Nothing saves in the background.

1. The helper sends the complete project tree (`SaveRequest`) with the commit it was based on.
2. The server validates it ([`validate_save`](../crates/source/src/validate.rs)). A change to a **frozen dependency file** refuses the whole save with `dependencies_frozen`. Any other refused file (suspected credential, workflow file, generated output, oversize, binary) is **named and left out**, the previous saved version of that path is kept, and the rest is saved as `saved_partial`. The helper does not send an oversize file. It lists the path as skipped and the server treats it the same way. A disk with a refused file differs from the draft, so it counts as unsaved. One read or save runs per app at a time (`app_busy` otherwise). An app whose template version is not installed refuses saves (`template_unknown`) until an administrator fixes it.
3. The server writes the operation row with parent, tree digest, author, message and a **commit timestamp** truncated to the second.
4. It creates the commit on the host from that row, records the commit ID on the operation, advances `draft` without force, then updates the draft pointer and marks the operation done.

A retry with the same `request_id` rebuilds the same commit from the persisted row. If the service died after the ref moved, the retry finds `draft` already at that commit and finishes the bookkeeping. One commit, no conflict. A different head is reported as `save_parent_mismatch` and nothing moves. When the disk already equals the new head, or has no edits of its own, the helper adopts the head and carries on. Only two diverged sides need the person to choose.

### Dependencies

Each template version lists its frozen files (both lockfiles and both manifests) with their SHA-256. The helper refuses `check` and the server refuses `save` when one differs. Workspaces have no egress and the build installs offline from the same locks, so an added package could never build. The agent is told to offer a supported alternative or a template upgrade request. The template is scanned once per version, not per app.

### Disks

A stop keeps the disk. Deleting an app workspace disk is allowed only when `disk_state` is `clean` (the helper reported a tree digest equal to the draft's at stop). A `dirty` or `unknown` disk is **held**: it leaves the builder's quota, shows in `app status` with the date it will be disposed of (`held_until`, 14 days), and an administrator can discard it, extend it or return it. The reconciler disposes of it after `held_until`. Revoking a builder's access stops the workspace and holds a dirty disk. The live app is a separate Deployment and keeps serving.

## Editing from the desktop

`agent-devbox mcp` is a stdio MCP server. For each open app it holds **one** SSH connection (the managed config, short-lived certificate and WebSocket tunnel already used for editors) running `workspace-ctl tool-server`, and speaks one JSON object per line (`ToolRequest`, `ToolReply`). The same connection carries the local preview forward on `127.0.0.1`. It closes after ten idle minutes so an idle chat does not renew the lease.

- Every tool takes `app` explicitly. There is no current app, so a second chat cannot write without naming one.
- OpenCode shares one adapter process between the chats of a folder. The adapter keys every open app, writer session and SSH connection by the chat ID sent with each call, so a second chat starts with nothing open.
- `app open` takes the writer session. A second chat gets `writer_session_active` and must ask to take over, which cuts the first chat's SSH connection before the new session is issued. The first chat's next call gets `writer_session_replaced`. A tunnel ticket for an app workspace carries the session ID, and the relay checks it is still the live one when the connection opens. Status shows who holds the session and until when, never the ID.
- Writes and edits carry the file revision last read. A mismatch is `revision_mismatch` and changes nothing.
- A screenshot is a size-limited MCP image, never a CLI JSON field.
- The managed OpenCode profile denies local `edit`, `write` and every local shell command, `agent-devbox` included: the adapter's tools cover the whole app journey, and an allowed command prefix can be escaped through PowerShell's argument syntax. That is desktop policy. The server-side rules above hold when it is absent.
- The agent's tools can revoke access at once, and can only *request* a grant, a release or a rollback. Those wait for a person on the portal page.

## Release

1. **Freeze and build** (`deploy dev`). A release row is written for one saved commit and the API dispatches the single platform workflow with the app ID, repository ID, commit and `release_id`.
2. **The workflow** has three jobs. *fetch* uses the read-only fetch App to mint a token narrowed to that repository ID, checks the repository's `adb-app-id` property against the input and uploads the tree at that commit. *build* has `permissions: {}`, no checkout, no secrets and no OIDC, and receives the tree and the recipe as artifacts. It runs the central recipe over the tree (install from frozen locks, typecheck, tests, image smoke test) and uploads `image.tar` and `evidence.json`. *publish* never checks out or runs app code, derives the image name from the app ID and pushes by digest. At home *publish* is skipped and the dev deployer imports the artifact.
3. **Import.** The dev deployer downloads the artifact of exactly that run and attempt, checks `evidence.json` against the desired record, pushes `apps/<app-id>` by digest and reports the digest.
4. **Review.** The dev deployer serves the image on a fresh origin for this release. The owner sees it first. Named reviewers are added by a confirmed grant and expire with the review after 72 hours.
5. **Promote** (`release request`). The owner confirms in the browser. The confirmation is bound to the release, image digest and access revision. Only a release whose review was observed serving can be promoted. The API then requests `serve` on prod at a new revision. The prod deployer copies the image by digest, applies it, and reports. The API fast-forwards `main` and stamps the repository once prod is observed serving.
6. **Rollback** is the same confirmation for a release that has already served production. It never restores earlier grants and never moves `main`. The next edit starts from the healthy release: the server appends its tree to the draft as a new checkpoint when the draft has no later work, and otherwise asks. An open workspace picks that checkpoint up at its next sync.

Every request carries a per-app, per-target **revision**, and every change of what is requested takes a new one: serve, pause, stop, an expired review, and a review whose build has just been recorded. The deployer stamps it on the Deployment and refuses a lower one. Pause sets desired state to `paused` at a new revision and denies at the gateway at once.

The API believes a deployer only about what it asked for. A report counts when its release, commit, image digest and revision equal the request, and a build counts when the API listed that run for import, the run succeeded and every check in its evidence passed.

A deployer removes only what the API explicitly marks absent. A Deployment the API does not mention keeps serving and is reported, so an empty or restored database cannot take an app down. A pass that would remove more than five running apps removes nothing and fails loudly.

### Containment is the control

Review of a first release does not make release 2 safe. Every app Deployment runs with no egress, no service account token, no secrets, non-root, a read-only root filesystem, bounded scratch and resource limits. Only the gateway reaches its port. **Engineering approves the production audience and the data mode, nothing else**: a new production viewer needs the owner's confirmation and an approver's, and the approver cannot be the owner.

A confirmation is accepted only as a browser form post from the portal page itself. That stops an agent's tools and casual scripts. It does not prove a person was present: a program running as the owner with their Windows sign-in could imitate the browser. The desktop profile's shell deny is what keeps the agent from doing that, and the approver's confirmation is what stands between such a program and a new production audience. Proof of presence (Windows Hello) is a later step. The pilot's only data mode is `synthetic`. To release, roll back, grant or confirm, the owner must still have access to the app's environment. Removing a viewer, status and stop never need it.

## Viewing

- Each app and each review has its own origin under a site that holds nothing but apps. The management site (API, portal) is a different registrable domain.
- The proxy forwards every request to `GET /gateway/v1/authz`. Without a session the browser is sent to `/_adb/login` on the app origin, which sets a short-lived pre-login cookie and redirects to sign-in on the management site. That returns to `/_adb/callback` on the app origin with a single-use code, accepted only together with the pre-login cookie, so a sign-in cannot be completed in a browser that did not start it. The session cookie is `__Host-adb-session`: host-only, `Secure`, `HttpOnly`, `SameSite=Lax`, bound to that origin. An app's script cannot set a cookie for a sibling or for the portal.
- The proxy strips identity headers and **every cookie** before the app, and `Set-Cookie` from app responses. An app keeps interface state in local storage. A request that registers a service worker is refused, so no cached copy outlives a removed viewer. `/_adb/` on each app origin is a second Ingress that routes to the API with no authorization step, so sign-in can complete.
- The API answers the proxy only when the request carries the gateway secret and the forwarded host. Without them it answers 403. For a request with no session it answers a redirect (Traefik) or 401 (ingress-nginx, which redirects by itself), set by `--gateway-unauthenticated`.
- A refusal is one page that names nobody, whether the app is unknown, paused or not shared with the viewer. Removing a viewer matches the directory ID, then the sign-in name, then a display name only when it is unique.
- Authorization is re-evaluated on every request against grants and the directory, cached for at most 60 seconds. The proxy cuts any response after 60 seconds, so a removed viewer loses an open stream within **two minutes**. That bound needs a proxy that can cut a response and refuse protocol upgrades (Traefik 3.8 or later). ingress-nginx can do neither without snippets: behind it a new request is denied within 60 seconds, and a response already open stays open until the app ends it.

## Recovery

A nightly `pg_dump` is kept outside the database volume. The mapping also lives outside PostgreSQL: on each repository (app ID, slug, live release, commit, digest) and on each Deployment (app ID, release, commit, digest, revision). The restore script marks the database as restored. While the mark is set the API lets only owners view apps and refuses confirmations, so access removed after the backup does not come back. `admin reconcile --after-restore` then rediscovers apps from stamped repositories, advances draft pointers to the host's heads, records the releases and pauses the deployers observe, invalidates every outstanding confirmation, **suspends every grant** until its owner grants it again, and clears the mark. Deployers stay stopped until it has run, and a second plain reconcile after their first pass records what they report. For an app the restored database knows, an old deployment task cannot regain authority because its revision is below the stamped one.

## Not in the pilot

Candidate branches, pull requests, protected-main checks and environment approvals. Background autosave. Transfer, deputy takeover, orphan handling and archive (admin pause stays). Portal pages beyond the confirmation page and one admin list. Renewable review expiry, group grants on reviews, rollback compatibility checks, usage metrics and package inventory. Writes, uploads, app databases, jobs and external sharing.
