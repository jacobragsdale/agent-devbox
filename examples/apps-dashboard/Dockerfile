# syntax=docker/dockerfile:1.7@sha256:a57df69d0ea827fb7266491f2813635de6f17269be881f696fbfdf2d83dda33e
# Development image for apps made from templates/dashboard: it previews, checks and screenshots a project folder
# mounted at /work/repo.
#
# It runs with no outbound network, so it carries everything the template's lockfiles name: the pnpm store, the uv
# cache, the Basis UI tarball at its fixed path, Node, pnpm, Python and a headless Chromium. `adb-app-install`
# installs the project's dependencies offline from them.
#
# Build contexts (docker-bake.hcl wires them for a local build):
#   .          this directory: adb-app-install, adb-screenshot
#   template   templates/dashboard: the frozen dependency files and vendor.sha256
#   vendor     a directory holding basis-ui-<BASIS_UI_VERSION>.tgz, checked against template/vendor.sha256.
#              PORT: at work it comes from the internal package feed or artifact store that publishes Basis UI.
#
# PORT: BASE_IMAGE, UV_IMAGE, NODE_IMAGE, NPM_REGISTRY, UV_INDEX_URL, UV_PYTHON_INSTALL_MIRROR, PLAYWRIGHT_DOWNLOAD_HOST
#       and the Debian mirror point at internal mirrors at work. None of them is reachable at run time.
# The syntax line pins the Dockerfile frontend by digest: it is what honours RUN --network=none.
# PORT: mirror docker/dockerfile:1.7 (by this digest) into the internal registry and point the syntax line at it.

ARG BASE_IMAGE=debian:bookworm-slim
ARG UV_IMAGE=ghcr.io/astral-sh/uv:0.13.1
ARG NODE_IMAGE=node:26.15.1-bookworm-slim@sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214

FROM ${NODE_IMAGE} AS node

FROM ${UV_IMAGE} AS uv

FROM ${BASE_IMAGE}
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

ARG PNPM_VERSION=12.18.0
ARG PYTHON_VERSION=3.12.15
ARG BASIS_UI_VERSION=0.1.0
ARG PLAYWRIGHT_VERSION=1.65.0
# PORT: internal npm and PyPI mirrors, python-build-standalone mirror, Playwright browser mirror.
ARG NPM_REGISTRY=https://registry.npmjs.org/
ARG UV_INDEX_URL=https://pypi.org/simple
ARG UV_PYTHON_INSTALL_MIRROR=
ARG PLAYWRIGHT_DOWNLOAD_HOST=

# The project's owner in the container, with no password, sudo or setuid programs.
RUN groupadd --gid 1000 dev \
 && useradd --password '*' --uid 1000 --gid 1000 --home-dir /work/.home --no-create-home --shell /bin/bash dev \
 && mkdir -p /work/repo /work/.home \
 && chown -R 1000:1000 /work

ENV ADB_TEMPLATE=dashboard \
    HOME=/work/.home \
    UV_SYSTEM_CERTS=1 \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt \
    NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt \
    ADB_PNPM_STORE=/opt/adb/pnpm-store \
    ADB_PNPM_CACHE=/opt/adb/pnpm-cache \
    UV_CACHE_DIR=/opt/adb/uv-cache \
    UV_PYTHON_INSTALL_DIR=/opt/python \
    UV_PYTHON_DOWNLOADS=never \
    UV_LINK_MODE=copy \
    UV_NO_PROGRESS=1 \
    PLAYWRIGHT_BROWSERS_PATH=/opt/adb/ms-playwright \
    PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1

# Node from the official image (it needs libatomic1), and pnpm. procps: the preview script finds its servers' children.
# PORT: copy the corporate root CA into /usr/local/share/ca-certificates/ and run update-ca-certificates after this.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git libatomic1 procps \
 && apt-get clean && rm -rf /var/lib/apt/lists/*
COPY --from=uv /uv /uvx /usr/local/bin/
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/npm
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
 && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
 && npm install --global --no-fund --no-audit --registry "${NPM_REGISTRY}" "pnpm@${PNPM_VERSION}" \
 && node --version && pnpm --version

# Python, managed by uv.
RUN UV_PYTHON_DOWNLOADS=automatic UV_PYTHON_INSTALL_MIRROR="${UV_PYTHON_INSTALL_MIRROR}" \
      uv python install "${PYTHON_VERSION}" \
 && chmod -R a+rX /opt/python \
 && ln -sf "$(uv python find --managed-python "${PYTHON_VERSION}")" /usr/local/bin/python3 \
 && python3 --version

# The Basis UI tarball at the fixed path the template's lockfile names. It is a build input, never committed.
COPY --from=template vendor.sha256 /opt/adb/vendor/vendor.sha256
COPY --from=vendor basis-ui-${BASIS_UI_VERSION}.tgz /opt/adb/vendor/
RUN cd /opt/adb/vendor && sha256sum --check --strict vendor.sha256 \
 && chmod 0444 "basis-ui-${BASIS_UI_VERSION}.tgz" vendor.sha256

# Fill the pnpm store, pnpm's metadata cache (its supply-chain check reads it, offline too) and the uv cache from the
# template's own lockfiles. The install runs where the
# project is mounted, /work/repo, because the lockfile names the tarball by a path relative to frontend/.
RUN mkdir -p /opt/adb/pnpm-store /opt/adb/pnpm-cache /opt/adb/uv-cache /opt/adb/ms-playwright /opt/adb/tools \
 && chown -R 1000:1000 /opt/adb/pnpm-store /opt/adb/pnpm-cache /opt/adb/uv-cache /work/repo
COPY --from=template --chown=1000:1000 project/frontend/package.json project/frontend/pnpm-lock.yaml project/frontend/pnpm-workspace.yaml /work/repo/frontend/
COPY --from=template --chown=1000:1000 project/backend/pyproject.toml project/backend/uv.lock /work/repo/backend/
USER 1000:1000
RUN cd /work/repo/frontend \
 && pnpm install --frozen-lockfile --ignore-scripts --store-dir "${ADB_PNPM_STORE}" --cache-dir "${ADB_PNPM_CACHE}" --registry "${NPM_REGISTRY}" \
 && cd /work/repo/backend \
 && UV_INDEX_URL="${UV_INDEX_URL}" uv sync --frozen --python "${PYTHON_VERSION}"
USER root

# Chromium for screenshots and browser tests: the build Basis UI's Playwright pins, with its system libraries.
RUN cd /work/repo/frontend \
 && playwright_cli="$(ls -d node_modules/.pnpm/playwright@"${PLAYWRIGHT_VERSION}"/node_modules/playwright)/cli.js" \
 && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD= PLAYWRIGHT_DOWNLOAD_HOST="${PLAYWRIGHT_DOWNLOAD_HOST}" \
      node "$playwright_cli" install --with-deps --only-shell chromium \
 && apt-get clean && rm -rf /var/lib/apt/lists/* \
 && chmod -R a+rX /opt/adb/ms-playwright \
 && ln -s "$(find /opt/adb/ms-playwright -type f -name chrome-headless-shell | head -n 1)" /usr/local/bin/chrome-headless-shell \
 && chrome-headless-shell --version

# The screenshot tool's one dependency, at the version Basis UI pins.
RUN cd /opt/adb/tools \
 && npm install --no-fund --no-audit --no-save --registry "${NPM_REGISTRY}" "playwright-core@${PLAYWRIGHT_VERSION}" \
 && chmod -R a+rX /opt/adb/tools

# Drop the installed copies; the project is mounted over /work at run time.
RUN rm -rf /work/repo/frontend /work/repo/backend /work/.home/.cache /work/.home/.local/share/pnpm

COPY adb-app-install adb-screenshot /usr/local/bin/
RUN chmod 0755 /usr/local/bin/adb-app-install /usr/local/bin/adb-screenshot

# Prove the caches are enough: install the template's lockfiles with no network, as a first preview does,
# with an empty HOME so nothing outside the store and the cache can help.
USER 1000:1000
COPY --from=template --chown=1000:1000 project/frontend/package.json project/frontend/pnpm-lock.yaml project/frontend/pnpm-workspace.yaml /work/repo/frontend/
COPY --from=template --chown=1000:1000 project/backend/pyproject.toml project/backend/uv.lock /work/repo/backend/
RUN --network=none HOME=/tmp/offline-home XDG_CACHE_HOME=/tmp/offline-home/.cache adb-app-install /work/repo \
 && test -x /work/repo/frontend/node_modules/.bin/vp \
 && /work/repo/backend/.venv/bin/python -c "import fastapi, uvicorn" \
 && rm -rf /work/repo/frontend /work/repo/backend /tmp/offline-home

# No setuid or setgid programs, and UID 1000 at run time.
USER root
RUN find / -xdev \( -perm -4000 -o -perm -2000 \) -type f -exec chmod a-s {} + || true
USER 1000:1000
WORKDIR /work/repo
