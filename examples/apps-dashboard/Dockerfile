# syntax=docker/dockerfile:1.7@sha256:a57df69d0ea827fb7266491f2813635de6f17269be881f696fbfdf2d83dda33e
# Development image for apps made from templates/dashboard: it previews, checks and screenshots a project.
#
# It runs with no outbound network, so it carries everything the template's lockfiles name, twice over: installed at
# /opt/perch-deps, where `perch-preview` uses it as it is, and as the pnpm store and the uv cache, from which
# `perch-app-install` installs it into a project folder mounted at /work/repo. Also the Basis UI tarball at its fixed path,
# Node, pnpm, Python and a headless Chromium.
#
# To run previews, start it with the command `perch-preview` as the container's first process, a read-only root, and /work
# and /tmp writable; `perch-preview --help` has the rest.
#
# Build contexts (docker-bake.hcl wires them for a local build):
#   .          this directory: perch-app-install, perch-preview, perch-screenshot, preview/
#   template   templates/dashboard: template.toml, vendor.sha256 and the project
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

ENV PERCH_TEMPLATE=dashboard \
    HOME=/work/.home \
    UV_SYSTEM_CERTS=1 \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt \
    NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt \
    PERCH_PNPM_STORE=/opt/perch/pnpm-store \
    PERCH_PNPM_CACHE=/opt/perch/pnpm-cache \
    UV_CACHE_DIR=/opt/perch/uv-cache \
    UV_PYTHON_INSTALL_DIR=/opt/python \
    UV_PYTHON_DOWNLOADS=never \
    UV_LINK_MODE=copy \
    UV_NO_PROGRESS=1 \
    PLAYWRIGHT_BROWSERS_PATH=/opt/perch/ms-playwright \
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
 && python3 -m compileall -q -j 2 -x '/(test|idlelib|tkinter|turtledemo|ensurepip|site-packages)/' "$(python3 -c 'import sysconfig; print(sysconfig.get_path("stdlib"))')" \
 && python3 --version

# The Basis UI tarball at the fixed path the template's lockfile names. It is a build input, never committed.
COPY --from=template vendor.sha256 /opt/perch/vendor/vendor.sha256
COPY --from=vendor basis-ui-${BASIS_UI_VERSION}.tgz /opt/perch/vendor/
RUN cd /opt/perch/vendor && sha256sum --check --strict vendor.sha256 \
 && chmod 0444 "basis-ui-${BASIS_UI_VERSION}.tgz" vendor.sha256

# Install the template's own lockfiles at /opt/perch-deps, which fills the pnpm store, pnpm's metadata cache (its
# supply-chain check reads it, offline too) and the uv cache on the way. The lockfile names the tarball by a path relative
# to frontend/, so that folder is three levels deep, as /work/repo/frontend is. node_modules is hard links into the store,
# made in the same layer, so it takes no room of its own.
RUN mkdir -p /opt/perch/pnpm-store /opt/perch/pnpm-cache /opt/perch/uv-cache /opt/perch/node-cache /opt/perch/ms-playwright \
      /opt/perch/tools /opt/perch-deps \
 && chown -R 1000:1000 /opt/perch/pnpm-store /opt/perch/pnpm-cache /opt/perch/uv-cache /opt/perch/node-cache /opt/perch-deps
COPY --from=template template.toml /opt/perch-deps/
COPY --from=template --chown=1000:1000 project/frontend/package.json project/frontend/pnpm-lock.yaml project/frontend/pnpm-workspace.yaml /opt/perch-deps/frontend/
COPY --from=template --chown=1000:1000 project/backend/pyproject.toml project/backend/uv.lock /opt/perch-deps/backend/
USER 1000:1000
RUN cd /opt/perch-deps/frontend \
 && pnpm install --frozen-lockfile --ignore-scripts --store-dir "${PERCH_PNPM_STORE}" --cache-dir "${PERCH_PNPM_CACHE}" --registry "${NPM_REGISTRY}" \
 && cd /opt/perch-deps/backend \
 && UV_INDEX_URL="${UV_INDEX_URL}" UV_COMPILE_BYTECODE=1 uv sync --frozen --python "${PYTHON_VERSION}"
USER root

# Chromium for screenshots and browser tests: the build Basis UI's Playwright pins, with its system libraries.
RUN cd /opt/perch-deps/frontend \
 && playwright_cli="$(ls -d node_modules/.pnpm/playwright@"${PLAYWRIGHT_VERSION}"/node_modules/playwright)/cli.js" \
 && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD= PLAYWRIGHT_DOWNLOAD_HOST="${PLAYWRIGHT_DOWNLOAD_HOST}" \
      node "$playwright_cli" install --with-deps --only-shell chromium \
 && apt-get clean && rm -rf /var/lib/apt/lists/* \
 && chmod -R a+rX /opt/perch/ms-playwright \
 && ln -s "$(find /opt/perch/ms-playwright -type f -name chrome-headless-shell | head -n 1)" /usr/local/bin/chrome-headless-shell \
 && chrome-headless-shell --version

# The screenshot tool's one dependency, at the version Basis UI pins.
RUN cd /opt/perch/tools \
 && npm install --no-fund --no-audit --no-save --registry "${NPM_REGISTRY}" "playwright-core@${PLAYWRIGHT_VERSION}" \
 && chmod -R a+rX /opt/perch/tools

COPY perch-app-install perch-preview perch-screenshot /usr/local/bin/
COPY preview/ /usr/local/lib/perch-preview/
RUN rm -rf /work/.home/.cache /work/.home/.local \
 && chmod 0755 /usr/local/bin/perch-app-install /usr/local/bin/perch-preview /usr/local/bin/perch-screenshot \
 && chmod -R a+rX /usr/local/lib/perch-preview \
 && perch-preview --help > /dev/null

# Prove, with no network, that the caches are enough: install the template's lockfiles as a first `perch-app-install`
# does, with an empty HOME so nothing outside the store and the cache can help. Then prove that a preview shows what a
# release serves: the pages built from that install and by perch-preview's settings and packages are the same files, but for
# the compressed copies the backend never serves. On the way Node's compile cache fills, which each preview starts from.
USER 1000:1000
COPY --from=template --chown=1000:1000 project/ /work/repo/
RUN --network=none HOME=/tmp/offline-home XDG_CACHE_HOME=/tmp/offline-home/.cache perch-app-install /work/repo \
 && test -x /work/repo/frontend/node_modules/.bin/vp \
 && /work/repo/backend/.venv/bin/python -c "import fastapi, uvicorn" \
 && cd /work/repo/frontend && node_modules/.bin/vp build --outDir /tmp/release \
 && rm -rf node_modules && mkdir node_modules \
 && ln -s /opt/perch-deps/frontend/node_modules/{.bin,.pnpm,*} node_modules/ \
 && export NODE_COMPILE_CACHE=/opt/perch/node-cache TMPDIR=/tmp/offline-home \
 && node_modules/.bin/vp build --config /usr/local/lib/perch-preview/vite.config.mjs --configLoader native --outDir /tmp/preview \
 && diff -r --exclude='*.br' --exclude='*.gz' /tmp/release /tmp/preview && test -f /tmp/preview/index.html \
 && node_modules/.bin/vp test run \
 && cd / && find /work/repo -mindepth 1 -delete && rm -rf /tmp/offline-home /tmp/release /tmp/preview

# No setuid or setgid programs, and UID 1000 at run time.
USER root
RUN find / -xdev \( -perm -4000 -o -perm -2000 \) -type f -exec chmod a-s {} + || true
USER 1000:1000
WORKDIR /work/repo
