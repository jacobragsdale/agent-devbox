# The dashboard app template

`templates/dashboard` is the starting point for a managed app (see [apps.md](apps.md)): a read-only, stateless
dashboard with a React and TypeScript frontend on Basis UI and a FastAPI backend, shipped as one container. This page
covers what the template gives an app, how its dependencies stay fixed, the development image that previews it, the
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
| `perch.toml` | Preview, screenshot and check commands. |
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
- **Preview**: the development image has the lockfiles' packages installed at `/opt/perch-deps`, and `perch-preview` uses
  them as they are. It refuses an app whose frozen files differ and names the files. `perch-app-install` installs them into
  a mounted project offline, with install scripts off. There is no network, so `pnpm add` or `uv add` cannot fetch
  anything.
- **Release**: the recipe recomputes the hashes from `templates/dashboard/template.toml` in the pipeline's own copy
  and refuses the tree before installing anything. The install steps see only the five frozen files (and the Basis UI
  tarball); app code is copied in afterwards and runs with no network.

**Basis UI** is not on a registry: `package.json` names `file:/opt/perch/vendor/basis-ui-0.1.0.tgz`, and pnpm records it
in the lockfile as a path relative to `frontend/`, with its integrity hash. So the project must sit at
`/work/repo/frontend` and the tarball at `/opt/perch/vendor/basis-ui-0.1.0.tgz` wherever it installs: the development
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

The pipeline builds one template version: `build.sh` refuses an app whose `template_version` differs from
`template.toml`. Moving the template moves every app's next release with it, so an app on the old version needs its
frozen files upgraded (the server's job) or a pipeline commit that still has the old version.

## perch.toml

The commands that preview, screenshot and check the app, each run with `bash -lc` in `/work/repo`. Only
`scripts/preview-test.sh` reads it; [the preview runner](#the-preview-runner) has its own fixed steps. The schema:

```toml
[preview]                 # optional; command is required when the section exists
command = "scripts/dev.sh"
health_path = "/"         # default "/"; healthy is a 2xx or 3xx from 127.0.0.1

[screenshot]              # optional; gets PERCH_SCREENSHOT_URL, _OUT, _WIDTH and _HEIGHT
command = 'perch-screenshot "$PERCH_SCREENSHOT_URL" "$PERCH_SCREENSHOT_OUT" --width "$PERCH_SCREENSHOT_WIDTH" --height "$PERCH_SCREENSHOT_HEIGHT"'

[[check]]                 # up to 20, run in order
name = "typecheck"        # 1-64 characters, unique
command = "cd frontend && node_modules/.bin/tsc --noEmit"
timeout_secs = 300        # default 120, 1-900
```

The preview must serve port 5173; `PORT` and `PERCH_PREVIEW_PORT` are set to it. Unknown keys are ignored; the file
is at most 64 KiB. The template's checks are `install`, `typecheck`,
`frontend tests`, `frontend build` and `backend tests`, the same steps the recipe runs.

The template sets `[screenshot]` because the page renders after `load` and the chart draws in a worker. Chromium's
own `--screenshot` captured a blank page at 1 CPU and loading placeholders at 2 CPUs;
`perch-screenshot` waits until no request has been in flight for 750 ms and captured the finished page every time.

## The development image

`examples/apps-dashboard/Dockerfile` (Debian 12, user `dev`, UID 1000, `HOME=/work/.home`). `docker-bake.hcl` builds it
locally.

| Path | What |
| --- | --- |
| `/usr/local/bin/node`, `npm`, `pnpm` | Node 26.15.1 (from the pinned official image), pnpm 12.18.0 |
| `/usr/local/bin/python3`, `uv` | CPython 3.12.15 managed by uv 0.13.1 |
| `/opt/perch/vendor/` | `basis-ui-0.1.0.tgz` and `vendor.sha256`, checked at build |
| `/opt/perch/pnpm-store`, `/opt/perch/pnpm-cache` | Every package `pnpm-lock.yaml` names, and pnpm's metadata cache (its supply-chain check reads it, offline too) |
| `/opt/perch/uv-cache` | Every wheel `uv.lock` names |
| `/opt/perch/ms-playwright`, `/usr/local/bin/chrome-headless-shell` | Playwright 1.65.0's headless shell (Chrome for Testing 158), with its libraries and fonts |
| `/usr/local/bin/perch-app-install` | Installs `frontend/node_modules` and `backend/.venv` offline from the store and cache |
| `/usr/local/bin/perch-screenshot` | One screenshot with Playwright; prints `{blank, elapsed_ms, height, page_errors, path, problems, text, width}` |
| `/opt/perch-deps/frontend`, `/opt/perch-deps/backend` | The template's packages, installed. Hard links into the store, so they take little room of their own |
| `/usr/local/bin/perch-preview`, `/usr/local/lib/perch-preview/` | [The preview runner](#the-preview-runner) and its Vite settings, Vitest reporter and source map reader |
| `/opt/perch/node-cache` | Compiled code of the build tools, which each preview starts from |

Everything a command needs is in `/usr/local/bin` or `/usr/bin`, because `bash -lc` resets `PATH` from
`/etc/profile`. The build's last step runs with `--network=none` and proves two things: that `perch-app-install` needs no
network, and that the pages built with the preview runner's settings are byte for byte those of a release-style build.
The image is 1.81 GB uncompressed.

## The preview runner

`perch-preview` shows one app as a release would and checks it, each time a controller sends its files. It is the
container's first process, with no init in front. `perch-preview --help` documents its HTTP API, which this summarizes:

| Port | What |
| --- | --- |
| 8080 | The app: its built pages and API from its own FastAPI process. A new version takes over once it built and answers `/healthz`; until then the last good one stays. |
| 9000 | Control: `POST /v1/apply` takes the complete project, `GET /v1/report` waits for news on a commit, `GET /v1/pages` hands out the commit's built pages, `GET /v1/shot` takes a picture of any page, `GET /healthz` needs no token. |

**Token:** `PERCH_PREVIEW_TOKEN_SHA256` holds the SHA-256 of the control token, so the container holds no secret.
`PERCH_PREVIEW_TOKEN_FILE` names a file with the token itself instead, which app code can read. The checks inform and are no
security control: app code runs as the same user and can misreport its own checks. Containment is the control.

**Pages for a release:** the runner keeps the SHA-256 of every built file in its own memory, from before any backend or
test of the commit starts, and `/v1/pages` hands out only bytes that match. The app's Vite config runs during the build
and is part of it. Code of other commits shown in the same container ran too, so a release needs a new container.

**Writable:** `/work` (about 160 MiB; an empty volume is enough) and `/tmp`. Everything else can be read-only.

**Steps:** build the pages, start the backend and swap (`ready`), then the first page's picture, the type check and both
test suites at once (`finished`). A check that passed is not run again while the files of its side stay the same, so a
change in `backend/` alone skips the build. Each step has a time limit, and its processes are killed at the end of it. A
Python process may hold 640 MiB; a watchdog stops the largest step before the container reaches its limit.

**The checks' texts** are written for a weak model: the app's own lines as `path:line`, the line itself, and the cause.

## The release recipe

`pipeline/recipe/` builds any app made from this template, from the app's tree alone.

```text
pipeline/recipe/build.sh SRC_DIR APP_ID RELEASE_ID REPO_ID SOURCE_COMMIT RUN_ID RUN_ATTEMPT PIPELINE_COMMIT OUT_DIR
```

Environment: `PERCH_BASIS_UI_TGZ` (required), `PERCH_TEMPLATE_VERSION` (the app's; must equal `template.toml`),
`PERCH_BUILDX_BUILDER` (else a fresh docker-container builder is created and removed: no shared cache),
`PERCH_BUILD_MEMORY` and `PERCH_BUILD_CPUS` for that builder (4g, 2), `PERCH_NPM_REGISTRY`, `PERCH_UV_INDEX_URL`,
`PERCH_BUILDKIT_IMAGE`, and for checks `PERCH_IMAGE_TAG`, `PERCH_KEEP_IMAGE`, `PERCH_SMOKE_CONTAINER`.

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
and `template_version`. `run-name` is `perch-release <release_id>`, so the server finds its run; top-level permissions are
`{}`; runs of one release are serialized; every action is pinned to a commit SHA; inputs reach shell only through
`env:`, and the fetch job checks them against strict patterns before anything else runs.

It reads app repositories with the **fetch App**: a third GitHub App, separate from the content App the server writes
with, that has contents read and nothing else, installed on the apps organization. Its key is the only secret this
workflow reads. The content App's key never appears in the platform repository: the fetch job narrows its own token,
but a workflow pushed to any branch could rewrite that script, so no key that can write may be reachable from one.

Only the fetch job checks out the platform repository, and only it has a token scope (`contents: read`, which a
private repository needs for the checkout). The build job gets the recipe as an artifact instead.

| Job | Holds | Does |
| --- | --- | --- |
| `fetch` | the fetch App's `PERCH_FETCH_APP_ID` and `PERCH_FETCH_APP_KEY`; `permissions: contents: read` | Checks out the platform repository at the workflow's own commit and packs the recipe with `pipeline/recipe-bundle.sh` (`PIPELINE_COMMIT`, `pipeline/recipe/`, `pipeline/source-tree.py`, `template.toml`, `vendor.sha256` and the frozen files). Signs a fetch App JWT with openssl, mints an installation token for `repository_ids: [repo_id]` with `contents: read`, checks the repository is in `vars.PERCH_APPS_ORG` and its `perch-app-id` custom property is `app_id`, downloads the commit's tarball, and `pipeline/source-tree.py` checks git's commit ID in it, refuses links, special files and paths outside the tree, and writes a normalized `source.tar`. Uploads `recipe-<release_id>` and `source-<release_id>` (1 day). Runs nothing from the tree. |
| `build` | nothing: `permissions: {}`, no checkout, no secrets, no id-token, no registry login, no cache | Downloads `recipe-<release_id>` and `source-<release_id>`, checks the recipe's `PIPELINE_COMMIT` is `GITHUB_SHA`, unpacks the tree, fetches the Basis UI tarball from `vars.PERCH_BASIS_UI_URL` and checks it, runs the recipe's `build.sh` with the run's ID, attempt and `GITHUB_SHA` (recorded as `pipeline_commit`). Uploads `image-<release_id>` holding exactly `image.tar` and `evidence.json` (3 days), and `build-logs-<release_id>`. |

No job can push an image. The dev deployer imports `image-<release_id>` (`crates/deployer/src/artifacts.rs`).

## Checks

| Script | What |
| --- | --- |
| `scripts/template-check.sh [--keep]` | Real builds, one at a time on one builder (`perch-template-check-builder`, 4 GiB, 2 CPUs): the development image; (a) render and hold the tree to the save rules; (b) `preview-test.sh` at 1 CPU and 1536 MiB; (c) commit to a scratch bare repository and build through `local-build.sh`, then check `status.json`, `evidence.json` and the OCI layout blob by blob; (d) run the image read-only with no network; (e) a changed frozen file is refused; (f) a probe as a postinstall script and in app code. Scratch: `target-scratch/template-check/`. Removes what it creates by exact name. Needs the Basis UI tarball (`PERCH_BASIS_UI_TGZ`). |
| `scripts/preview-test.sh [--cpus N] [--memory-mib N]` | The preview loop in the development image with no network: cold start, a page and an API value through Vite, a screenshot, stopping the preview, every check; memory and CPU per phase from the container's cgroup. |
| `scripts/preview-runner-test.py [--mount] [--details]` | `perch-preview` in the development image under a cluster's limits, with a read-only root and no network: edits to each side, every kind of failure, a newer version overtaking an older one, wrong tokens, paths that escape, tests that hang, eat memory or go for the runner. Prints the seconds to `ready` and to `finished` for each. Builds nothing: `--image` names the image, `--mount` tests this checkout's runner in it. |
| `scripts/pipeline-check.py` | The workflow's rules: top-level and job keys from an allowlist (no top-level `env` or `defaults`, no job-level `uses`, `secrets`, `environment` or `container`), the expected `runs-on` per job, exact permissions per job (`id-token` nowhere), `secrets` only in fetch, no `github.token`, no content App secret names, the input check first in fetch and `needs: fetch` on build, an allowlist of SHA-pinned actions per job (so no checkout in build), exactly the artifact names each job may download or upload, no expressions in `run:`, no YAML anchors and no flow collections. Then it runs 38 rule-breaking copies of the workflow and fails unless each is refused for its rule, then actionlint if it is installed. |

## Measured

On the home server (Docker 29.9, cgroup v2, shared with about 20 other containers), 2026-12-20, template 1.0.0. A rerun on
2026-12-21, after the base image was folded in: image 1.78 GB in 125 s, cold start 5.2 s, screenshot 3.1 s, checks 9.6 s,
peak process memory 976 MiB.

| What | Result |
| --- | --- |
| Development image build, empty builder | 109 s; 1.81 GB; offline install inside the build 10-11 s |
| Preview at 1 CPU, 1536 MiB, no network: cold start (first-open install, then Vite and FastAPI healthy) | 5.2-5.9 s (install 2 s) |
| Screenshot with `[screenshot]` (`perch-screenshot`) | 2.6-3.3 s |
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

Not measured here: a preview on a cluster (the numbers are from `docker run` with the same limits), GitHub
Actions runs of the workflow (checked statically and with actionlint only), and loading `image.tar` into a containerd
image store.

## PORT

- Internal mirrors: `NPM_REGISTRY` / `PERCH_NPM_REGISTRY` / `vars.PERCH_NPM_REGISTRY`, `UV_INDEX_URL` /
  `PERCH_UV_INDEX_URL` / `vars.PERCH_UV_INDEX_URL`, `UV_PYTHON_INSTALL_MIRROR`, `PLAYWRIGHT_DOWNLOAD_HOST`, the Debian
  mirror, and the images `node`, `python`, `ghcr.io/astral-sh/uv` and `moby/buildkit` (`PERCH_BUILDKIT_IMAGE`,
  `vars.PERCH_BUILDKIT_IMAGE`).
- Lockfiles: `uv.lock` records the URL of every wheel it names (here `files.pythonhosted.org`), and `uv sync --frozen`
  downloads from those URLs. At work, run `relock.sh --fresh` with `UV_INDEX_URL` set to the internal mirror, so the
  lock names the mirror, then cut a template version. `pnpm-lock.yaml` names no registry and follows `NPM_REGISTRY`.
- Base images: `BASE_IMAGE` (Debian) and `UV_IMAGE` in `examples/apps-dashboard/Dockerfile`, and the corporate root CA.
- Basis UI tarball source: the internal feed or artifact store that publishes it; `vars.PERCH_BASIS_UI_URL` for the
  workflow (reachable without credentials from the build job), the `vendor` build context for the development image.
- Registry retention: keep untagged manifests from purges, since releases run by digest.
- Fetch App: a third GitHub App with repository contents read only, installed on `vars.PERCH_APPS_ORG`; its client ID
  and private key as `PERCH_FETCH_APP_ID` and `PERCH_FETCH_APP_KEY` in the platform repository. The content App's key is
  never stored there. If the plan allows, also keep the two secrets in an environment limited to the dispatch ref
  (hardening on top; nothing relies on it). The `perch-app-id` custom property on app repositories.
- Runners: ephemeral (just-in-time) runners only, since buildx's docker-container builder runs privileged on the
  runner; a separate pool for the build job, which runs app code, apart from fetch, which holds the fetch App key. Set
  the labels in `runs-on` and in `RUNS_ON` in `scripts/pipeline-check.py`.
- Dispatch: run the workflow from a dedicated protected ref (branch protection or a ruleset on it), and have the
  server dispatch only that ref, so the code that runs is the reviewed one.
- Dockerfile frontend: both Dockerfiles pin `docker/dockerfile:1.7@sha256:a57df69d…a33e` in their syntax line (it
  is what honours `RUN --network=none`); mirror that digest internally and point the syntax lines at the mirror.
- Image scanning when a template version is cut.
