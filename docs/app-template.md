# The dashboard app template

`templates/dashboard` is the starting point for a managed app (see [apps.md](apps.md)): a read-only, stateless
dashboard with a React and TypeScript frontend on Basis UI and a FastAPI backend, shipped as one container. This page
covers what the template gives an app, how its dependencies stay fixed, the development image its workspaces run, the
release recipe and workflow that build it, the checks that hold all of it together, and what was measured.

## What an app gets

A new app's repository is `templates/dashboard/project/` with `{{app_name}}`, `{{app_slug}}` and `{{app_purpose}}`
filled in (by the server, `crates/server/src/apps/templates.rs`; `templates/render.py` does the same for checks). It
runs as it is: a "Milestone Monitor" over synthetic data, with overdue milestones by owner, a team filter, a searchable
table, a detail page per milestone and one chart. The owner's agent changes it from there.

- **Frontend**: Vite (through Basis UI's `vite-plus`), React 19, TanStack Router and Query, zod. The app shell,
  navigation, stat cards, filter, table, chart and loading, empty and error states are Basis UI components the
  package exports. The page signs in with `anonymousSignIn()`; it has no second token and no fixture fallback.
- **Backend**: FastAPI. `/healthz` for probes; every API route under `/api` (also in development, where Vite proxies
  `/api` to FastAPI without stripping the prefix); an unknown `/api/...` path answers a JSON problem 404; any other path
  serves the built frontend, with `index.html` for client-side routes. Data is generated in code from a fixed seed.
- **Placeholders** land in `PROJECT.md`, `AGENTS.md` and two JSON files, `frontend/src/app.json` and
  `backend/app/app.json`, which the code reads. The server escapes values in `.json` files, so a name with quotes,
  backslashes or angle brackets cannot break code.

### File map

| Path | What it is |
| --- | --- |
| `PROJECT.md` | The brief: purpose, decisions, limitations, unfinished work. The agent keeps it current. |
| `AGENTS.md` | How to work on the app: where things are, the preview-check-save loop, common changes, the rules. |
| `devbox.toml` | Preview, screenshot and check commands for the workspace helper. |
| `scripts/dev.sh` | The preview: installs on first open, runs FastAPI and Vite, stops both on SIGTERM. |
| `.gitignore` | `SAVE_IGNORED_DIRS`, screenshots and `.env` files. |
| `frontend/package.json`, `pnpm-lock.yaml`, `pnpm-workspace.yaml` | Frozen. |
| `frontend/vite.config.ts`, `tsconfig.json`, `index.html` | Basis UI's preset, Vite on `0.0.0.0:5173`, the `/api` proxy. |
| `frontend/src/` | `main.tsx`, `router.ts`, `routes.tsx` (shell and routes), `api/client.ts` (typed API client), `pages/`, `dashboard.test.tsx` (Vitest), `app.json`. |
| `backend/pyproject.toml`, `uv.lock` | Frozen. |
| `backend/app/` | `main.py` (routes, static files), `data.py` (synthetic data), `app.json`. |
| `backend/tests/test_api.py` | pytest with FastAPI's TestClient. |

The rendered project is 30 files and 236 KiB; the largest file is `pnpm-lock.yaml` at 169 KiB. Saves allow 600 files
of 512 KiB each.

Platform-side files: `templates/dashboard/template.toml` (`id`, `version`, `description`, `frozen`),
`templates/dashboard/vendor.sha256` (the Basis UI tarball's SHA-256), `templates/dashboard/relock.sh`,
`templates/render.py`, the development image in `examples/apps-dashboard/`, the recipe in `pipeline/`, the workflow in
`.github/workflows/app-release.yml`, and the checks in `scripts/`.

## Frozen dependencies

Five files are frozen: `frontend/package.json`, `frontend/pnpm-lock.yaml`, `frontend/pnpm-workspace.yaml`,
`backend/pyproject.toml` and `backend/uv.lock`. They carry no placeholders, so every app on a template version has them
byte for byte.

- **Save** refuses a change to one (the server hashes them from `template.toml` of the app's template version).
- **Check**: the helper's built-in `dependencies` check compares them too, before the project's own checks.
- **Workspace**: the development image holds every package the lockfiles name; `adb-app-install` installs offline,
  with install scripts off. A workspace has no network, so `pnpm add` or `uv add` cannot fetch anything.
- **Release**: the recipe recomputes the hashes from `templates/dashboard/template.toml` in the pipeline's own copy
  and refuses the tree before installing anything. The install steps see only the five frozen files (and the Basis UI
  tarball); app code is copied in afterwards and runs with no network.

**Basis UI** is not on a registry: `package.json` names `file:/opt/adb/vendor/basis-ui-0.1.0.tgz`, and pnpm records it
in the lockfile as a path relative to `frontend/`, with its integrity hash. So the project must sit at
`/work/repo/frontend` and the tarball at `/opt/adb/vendor/basis-ui-0.1.0.tgz` wherever it installs: the development
image, the recipe and `relock.sh` all use those paths. The tarball is not committed. Its SHA-256 is in
`vendor.sha256` (`9c1e4822…6cda` for 0.1.0, Basis UI commit 4521f79); every consumer checks it.

Basis UI 0.1.0's README describes `DataTable`, `FilterBar`, `Sparkline` and chart drawing tools that the package does
not export. The template uses only exported names, and `AGENTS.md` tells the agent to check `dist/index.d.mts`.

### Cutting a template version

1. Change what the version changes. For a new Basis UI, change the `file:` path in `frontend/package.json` and
   `BASIS_UI_VERSION` in `examples/apps-dashboard/Dockerfile`.
2. Bump `version` in `template.toml`.
3. `templates/dashboard/relock.sh /path/to/basis-ui-<version>.tgz` rewrites both lockfiles in containers with the pinned
   Node, pnpm 12.18.0, Python 3.12.15 and uv 0.13.1, and rewrites `vendor.sha256`. It keeps every resolution the
   manifests did not change; `--fresh` resolves everything again.
4. `scripts/template-check.sh` rebuilds the development image and a release from the new version and runs every check.
5. Publish the development image and scan it, and the release image the check built, once (PORT: the image scanner).
6. Update `catalog/` to the new development image digest.

The pipeline builds one template version: `build.sh` refuses an app whose `template_version` differs from
`template.toml`. Moving the template moves every app's next release with it, so an app on the old version needs its
frozen files upgraded (the server's job) or a pipeline commit that still has the old version.

## devbox.toml

The workspace helper reads it; every command runs with `bash -lc` in `/work/repo`. The schema the helper accepts:

```toml
[preview]                 # optional; command is required when the section exists
command = "scripts/dev.sh"
port = 5173               # default 5173; PORT and ADB_PREVIEW_PORT are set to it
health_path = "/"         # default "/"; healthy is a 2xx or 3xx from 127.0.0.1

[screenshot]              # optional; gets ADB_SCREENSHOT_URL, _OUT, _WIDTH and _HEIGHT
command = 'adb-screenshot "$ADB_SCREENSHOT_URL" "$ADB_SCREENSHOT_OUT" --width "$ADB_SCREENSHOT_WIDTH" --height "$ADB_SCREENSHOT_HEIGHT"'

[[check]]                 # up to 20, run in order
name = "typecheck"        # 1-64 characters, unique; `dependencies` is reserved for the helper's own check
command = "cd frontend && node_modules/.bin/tsc --noEmit"
timeout_secs = 300        # default 120, 1-900
```

Unknown keys are ignored; the file is at most 64 KiB. The template's checks are `install`, `typecheck`,
`frontend tests`, `frontend build` and `backend tests`, the same steps the recipe runs.

The template sets `[screenshot]` because the page renders after `load` and the chart draws in a worker. Chromium's
own `--screenshot` with the helper's flags captured a blank page at 1 CPU and loading placeholders at 2 CPUs;
`adb-screenshot` waits until no request has been in flight for 750 ms and captured the finished page every time.

## The development image

`examples/apps-dashboard/Dockerfile`, built on `base-image/` (Debian 12, user `dev`, UID 1000, `HOME=/work/.home`).
`docker-bake.hcl` builds it locally with the base image in the same session.

| Path | What |
| --- | --- |
| `/usr/local/bin/node`, `npm`, `pnpm` | Node 26.15.1 (from the pinned official image), pnpm 12.18.0 |
| `/usr/local/bin/python3`, `uv` | CPython 3.12.15 managed by uv 0.13.1 |
| `/opt/adb/vendor/` | `basis-ui-0.1.0.tgz` and `vendor.sha256`, checked at build |
| `/opt/adb/pnpm-store`, `/opt/adb/pnpm-cache` | Every package `pnpm-lock.yaml` names, and pnpm's metadata cache (its supply-chain check reads it, offline too) |
| `/opt/adb/uv-cache` | Every wheel `uv.lock` names |
| `/opt/adb/ms-playwright`, `/usr/local/bin/chrome-headless-shell` | Playwright 1.65.0's headless shell (Chrome for Testing 158), with its libraries and fonts |
| `/usr/local/bin/adb-app-install` | Installs `frontend/node_modules` and `backend/.venv` offline from the store and cache |
| `/usr/local/bin/adb-screenshot` | One screenshot with Playwright; prints `{elapsed_ms, height, page_errors, path, width}` |

Everything a command needs is in `/usr/local/bin` or `/usr/bin`, because `bash -lc` resets `PATH` from
`/etc/profile`. The build proves the offline install: its last step runs `adb-app-install` with `--network=none`.
The image is 1.81 GB uncompressed.

## The release recipe

`pipeline/recipe/` builds any app made from this template, from the app's tree alone.

```text
pipeline/recipe/build.sh SRC_DIR APP_ID RELEASE_ID REPO_ID SOURCE_COMMIT RUN_ID RUN_ATTEMPT PIPELINE_COMMIT OUT_DIR
```

Environment: `ADB_BASIS_UI_TGZ` (required), `ADB_TEMPLATE_VERSION` (the app's; must equal `template.toml`),
`ADB_BUILDX_BUILDER` (else a fresh docker-container builder is created and removed: no shared cache),
`ADB_BUILD_MEMORY` and `ADB_BUILD_CPUS` for that builder (4g, 2), `ADB_NPM_REGISTRY`, `ADB_UV_INDEX_URL`,
`ADB_BUILDKIT_IMAGE`, and for checks `ADB_IMAGE_TAG`, `ADB_KEEP_IMAGE`, `ADB_SMOKE_CONTAINER`.

Steps, each a BuildKit target and a check in the evidence:

| Check | Target | Network |
| --- | --- | --- |
| `frozen_files` | `verify`: `sha256sum --check` of the frozen files and the Basis UI tarball | none needed |
| `frontend_install` | `pnpm install --frozen-lockfile --ignore-scripts`, frozen files only | registry |
| `typecheck`, `frontend_tests`, `frontend_build` | the app's frontend code | **none** |
| `backend_install` | `uv sync --frozen` into a test and a runtime environment, frozen files only | index |
| `backend_tests` | pytest, as UID 10001 | **none** |
| `image` | `runtime`: exported with `type=docker,oci-mediatypes=true` | none |
| `smoke` | the archive loaded and run as the deployer runs it | **none** |

The app tree is the default build context; `Dockerfile.dockerignore` replaces any `.dockerignore` in it and drops
`SAVE_IGNORED_DIRS`. A symlink or special file in the tree is refused before the build.

The **runtime image**: `python:3.12.15-slim-bookworm` with the runtime virtualenv at `/app/.venv`, the backend at
`/app/backend`, the built frontend at `/app/frontend/dist`; no Node, pnpm, uv, pip, compiler, git or curl; user
`10001:10001`; `EXPOSE 8000`; `CMD uvicorn app.main:app --host 0.0.0.0 --port 8000`; bytecode compiled at build and
`PYTHONDONTWRITEBYTECODE=1`, so it runs with a read-only root filesystem and only `/tmp` writable.

The **smoke test** runs `docker run --read-only --tmpfs /tmp --network none --user 10001:10001 --cap-drop ALL`, waits
for `/healthz`, then checks `/` and a deep link serve the app, the first parameterless GET route under `/api` in the
app's OpenAPI document answers JSON, and an unknown `/api` path is a JSON 404 (through `docker exec` and Python's
urllib, since the container has no network).

**Outputs** in `OUT_DIR`:

- `image.tar`: an OCI image layout archive (`oci-layout`, `index.json` with one manifest, `blobs/sha256/…`, gzip
  layers) that also carries Docker's `manifest.json`, so `docker load` reads it as well as `skopeo copy oci-archive:`.
- `evidence.json`: `BuildEvidence` (`crates/protocol/src/apps.rs`): `app_id`, `release_id`, `repo_id`,
  `source_commit`, `recipe_version` (from `recipe.toml`), `pipeline_commit`, `run_id`, `run_attempt`,
  `image_tar_sha256`, and `checks` (`name`, `passed`, `detail`). Written on failure too, with `image_tar_sha256` empty
  and the failed check last.
- `build-<check>.log` for each step.

`pipeline/local-build.sh BUILDS_DIR/<release_id>/request.json` is the home lab's `build_command` for the local source
host. It reads `LocalBuildRequest`, writes `status.json` (`running`, then `succeeded` or `failed` with a `message`) by
rename, takes the commit with `git archive` into a scratch directory beside the request, and runs `build.sh` with its
output in the request's directory, where the dev deployer's `DirArtifacts` looks. `pipeline_commit` is this checkout's
HEAD, or `local` when `pipeline/` or `templates/` has uncommitted changes.

## The release workflow

`.github/workflows/app-release.yml`, dispatched by the server with `release_id`, `app_id`, `repo_id`, `source_commit`
and `template_version`. `run-name` is `adb-release <release_id>`, so the server finds its run; top-level permissions are
`{}`; runs of one release are serialized; every action is pinned to a commit SHA; inputs reach shell only through
`env:` and are checked against strict patterns first in every job.

It reads app repositories with the **fetch App**: a third GitHub App, separate from the content App the server writes
with, that has contents read and nothing else, installed on the apps organization. Its key is the only secret this
workflow reads. The content App's key never appears in the platform repository: the fetch job narrows its own token,
but a workflow pushed to any branch could rewrite that script, so no key that can write may be reachable from one.

Only the fetch job checks out the platform repository, and only it has a token scope (`contents: read`, which a
private repository needs for the checkout). The build job gets the recipe as an artifact instead.

| Job | Holds | Does |
| --- | --- | --- |
| `fetch` | the fetch App's `ADB_FETCH_APP_ID` and `ADB_FETCH_APP_KEY`; `permissions: contents: read` | Checks out the platform repository at the workflow's own commit and packs the recipe with `pipeline/recipe-bundle.sh` (`PIPELINE_COMMIT`, `pipeline/recipe/`, `pipeline/source-tree.py`, `template.toml`, `vendor.sha256` and the frozen files). Signs a fetch App JWT with openssl, mints an installation token for `repository_ids: [repo_id]` with `contents: read`, checks the repository is in `vars.ADB_APPS_ORG` and its `adb-app-id` custom property is `app_id`, downloads the commit's tarball, and `pipeline/source-tree.py` checks git's commit ID in it, refuses links, special files and paths outside the tree, and writes a normalized `source.tar`. Uploads `recipe-<release_id>` and `source-<release_id>` (1 day). Runs nothing from the tree. |
| `build` | nothing: `permissions: {}`, no checkout, no secrets, no id-token, no registry login, no cache | Downloads `recipe-<release_id>` and `source-<release_id>`, checks the recipe's `PIPELINE_COMMIT` is `GITHUB_SHA`, unpacks the tree, fetches the Basis UI tarball from `vars.ADB_BASIS_UI_URL` and checks it, runs the recipe's `build.sh` with the run's ID, attempt and `GITHUB_SHA` (recorded as `pipeline_commit`). Uploads `image-<release_id>` holding exactly `image.tar` and `evidence.json` (3 days), and `build-logs-<release_id>`. |
| `publish` | `id-token: write`; no environment | Only when `vars.ADB_PUBLISH == 'acr'`. No checkout, no recipe and no source artifact: downloads only `image-<release_id>`, checks it holds only the two files, the evidence matches the inputs, run, attempt and commit, every check passed and the archive's SHA-256; signs in with `azure/login` (OIDC); `skopeo copy --preserve-digests` to `<vars.ADB_REGISTRY>/apps/<app_id>@<digest>`; checks the pushed manifest's digest; writes it to the job summary and `published-<release_id>`. |

Without `ADB_PUBLISH`, the dev deployer imports `image-<release_id>` itself (`crates/deployer/src/artifacts.rs`).

The publish job's OIDC subject is `repo:<org>/<platform repository>:ref:refs/heads/<branch>`, so one federated
credential covers it. GitHub's default subject does not name the workflow; to tie the credential to this workflow too,
customize the repository's OIDC subject to include `job_workflow_ref`.

## Checks

| Script | What |
| --- | --- |
| `scripts/template-check.sh [--keep]` | Real builds, one at a time on one builder (`adb-template-check-builder`, 4 GiB, 2 CPUs): the development image; (a) render and hold the tree to the save rules; (b) `workspace-resource-test.sh` at 1 CPU and 1536 MiB; (c) commit to a scratch bare repository and build through `local-build.sh`, then check `status.json`, `evidence.json` and the OCI layout blob by blob; (d) run the image read-only with no network; (e) a changed frozen file is refused; (f) a probe as a postinstall script and in app code. Scratch: `target-scratch/template-check/`. Removes what it creates by exact name. Needs the Basis UI tarball (`ADB_BASIS_UI_TGZ`). |
| `scripts/workspace-resource-test.sh [--cpus N] [--memory-mib N]` | A workspace's loop in the development image with no network: cold start, a page and an API value through Vite, a screenshot, stopping the preview, every check; memory and CPU per phase from the container's cgroup. |
| `scripts/pipeline-check.py` | The workflow's rules: top-level and job keys from an allowlist (no top-level `env` or `defaults`, no job-level `uses`, `secrets`, `environment` or `container`), the expected `runs-on` per job, exact permissions per job (`id-token` only in publish), `secrets` only in fetch, no `github.token`, no content App secret names, the input check first in every job, an allowlist of SHA-pinned actions per job (so no checkout in build or publish), exactly the artifact names each job may download or upload, no expressions in `run:`, no YAML anchors and no flow collections. Then it runs 39 rule-breaking copies of the workflow and fails unless each is refused for its rule, then actionlint if it is installed. |

## Measured

On the home server (Docker 29.9, cgroup v2, shared with about 20 other containers), 2026-12-20, template 1.0.0.

| What | Result |
| --- | --- |
| Development image build, empty builder | 109 s; 1.81 GB; offline install inside the build 10-11 s |
| Workspace at 1 CPU, 1536 MiB, no network: cold start (first-open install, then Vite and FastAPI healthy) | 5.2-5.9 s (install 2 s) |
| Screenshot with `[screenshot]` (`adb-screenshot`) | 2.6-3.3 s |
| Checks: install, typecheck, frontend tests, frontend build, backend tests | 0.2, 1.4, 2.8, 5.2, 0.9 s; 10.1-10.5 s in all |
| Peak process memory (anon) | 841-866 MiB, while Vite, FastAPI and Chromium all ran; 519 MiB in `vp build` |
| `memory.peak` | 1532-1536 MiB, the limit: page cache fills it and is reclaimed. No OOM kill in any run. |
| Shared memory | peak 13-14 MiB `shmem` during the screenshot; `/dev/shm` itself stays empty (`--disable-dev-shm-usage`) |
| Same loop at 1 CPU, 1024 MiB | passed: cold start 5.5 s, screenshot 3.0 s, checks 10.2 s; peak anon 873 MiB, no OOM kill (little headroom) |
| Same loop at 2 CPUs, 2048 MiB | passed: cold start 3.4 s, screenshot 2.0 s, checks 6.4 s; peak anon 947 MiB |
| Release build (recipe, warm base images, fresh stages) | 30-33 s through `local-build.sh` |
| Release build from `recipe-bundle.sh`'s tar, unpacked as the build job does, on a new builder | 60 s, all 9 checks passed, frontend resolved by digest |
| Release image | 149 MB; `image.tar` 53 MiB; ready 0.3 s after start; 34 MiB of memory after the probes |
| Refusal of a changed frozen file | 1.2 s, at `frozen_files`, before any install |
| An app `.dockerignore` excluding `frontend` and `backend` | ignored: the build passed with the recipe's own ignore file |
| `skopeo` 1.25.1 on `image.tar` | `inspect oci-archive:` reads it; `copy --preserve-digests` keeps the manifest digest in `index.json` |

What app code saw during the recipe build (the probe in `vite.config.ts` and a pytest hook): only the `lo` interface;
DNS failed (`EAI_AGAIN`); TCP to a public address, the Docker bridge gateway and the cloud metadata address failed
with "network unreachable"; no Docker socket, no `/run/secrets`, no BuildKit socket, no `.npmrc`; no secret-like
environment variable except the Python image's public `GPG_KEY` (its release-signing key ID); UID 1000 (`node`) for
frontend steps and 10001 for backend tests. As a `postinstall` script it never ran: adding it changes `package.json`,
so the recipe refused the tree at `frozen_files`.

Not measured here: a workspace pod on the cluster (the numbers are from `docker run` with the same limits), GitHub
Actions runs of the workflow (checked statically and with actionlint only), the publish job against a registry, and
loading `image.tar` into a containerd image store.

## PORT

- Internal mirrors: `NPM_REGISTRY` / `ADB_NPM_REGISTRY` / `vars.ADB_NPM_REGISTRY`, `UV_INDEX_URL` /
  `ADB_UV_INDEX_URL` / `vars.ADB_UV_INDEX_URL`, `UV_PYTHON_INSTALL_MIRROR`, `PLAYWRIGHT_DOWNLOAD_HOST`, the Debian
  mirror, and the images `node`, `python`, `ghcr.io/astral-sh/uv` and `moby/buildkit` (`ADB_BUILDKIT_IMAGE`,
  `vars.ADB_BUILDKIT_IMAGE`).
- Lockfiles: `uv.lock` records the URL of every wheel it names (here `files.pythonhosted.org`), and `uv sync --frozen`
  downloads from those URLs. At work, run `relock.sh --fresh` with `UV_INDEX_URL` set to the internal mirror, so the
  lock names the mirror, then cut a template version. `pnpm-lock.yaml` names no registry and follows `NPM_REGISTRY`.
- Base image: `BASE_IMAGE` in `examples/apps-dashboard/Dockerfile` (`contoso.azurecr.io/agent-devbox/base`).
- Basis UI tarball source: the internal feed or artifact store that publishes it; `vars.ADB_BASIS_UI_URL` for the
  workflow (reachable without credentials from the build job), the `vendor` build context for the development image.
- Registry: `vars.ADB_REGISTRY` (login server) and `vars.ADB_REGISTRY_NAME`; image name `apps/<app_id>`; keep untagged
  manifests from retention purges, since releases are pushed by digest.
- OIDC: `vars.ADB_AZURE_CLIENT_ID`, `vars.ADB_AZURE_TENANT_ID`, `vars.ADB_AZURE_SUBSCRIPTION_ID`, one federated
  credential for the platform repository's branch (optionally the subject template with `job_workflow_ref`),
  `AcrPush` on the registry; `vars.ADB_PUBLISH = acr` to turn the publish job on.
- Fetch App: a third GitHub App with repository contents read only, installed on `vars.ADB_APPS_ORG`; its client ID
  and private key as `ADB_FETCH_APP_ID` and `ADB_FETCH_APP_KEY` in the platform repository. The content App's key is
  never stored there. If the plan allows, also keep the two secrets in an environment limited to the dispatch ref
  (hardening on top; nothing relies on it). The `adb-app-id` custom property on app repositories.
- Runners: ephemeral (just-in-time) runners only, since buildx's docker-container builder runs privileged on the
  runner; a separate pool for the build job, which runs app code, apart from fetch (which holds the fetch App key)
  and publish (which holds the OIDC token); the publish pool needs `az` and `skopeo`. Set the labels in `runs-on` and
  in `RUNS_ON` in `scripts/pipeline-check.py`.
- Dispatch: run the workflow from a dedicated protected ref (branch protection or a ruleset on it), and have the
  server dispatch only that ref, so the OIDC subject and the code that runs are the reviewed ones.
- Dockerfile frontend: both Dockerfiles pin `docker/dockerfile:1.7@sha256:a57df69d…a33e` in their syntax line (it
  is what honours `RUN --network=none`); mirror that digest internally and point the syntax lines at the mirror.
- Image scanning when a template version is cut.
