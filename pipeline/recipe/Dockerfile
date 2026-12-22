# syntax=docker/dockerfile:1.7@sha256:a57df69d0ea827fb7266491f2813635de6f17269be881f696fbfdf2d83dda33e
# The release recipe for every app made from templates/dashboard. The platform owns it; nothing in the app's tree
# decides how the app is built. pipeline/recipe/build.sh runs it one target at a time, in this order:
#
#   verify          the frozen dependency files match the template version, and the Basis UI tarball its SHA-256
#   frontend-deps   pnpm installs the frozen lockfile (network on; no app code present, no install scripts run)
#   typecheck, frontend-tests, frontend-build    the app's own code, with no network
#   backend-deps    uv installs the frozen uv.lock into a test environment and a runtime environment (network on)
#   backend-tests   pytest, with no network
#   runtime         a slim Python image: no Node, no build tools, UID 10001, port 8000, read-only root filesystem
#
# Contexts:
#   (default)  the app's source tree at the release's commit. Dockerfile.dockerignore beside this file replaces any
#              .dockerignore in it.
#   recipe     written by build.sh: frozen.sha256 (from templates/<template>/template.toml), vendor.sha256 and the
#              Basis UI tarball.
#
# The project is built at /work/repo, where the development image keeps it: the pnpm lockfile names the Basis UI tarball by a
# path relative to frontend/, /opt/adb/vendor/basis-ui-<version>.tgz.
#
# PORT: the three images and NPM_REGISTRY / UV_INDEX_URL point at internal mirrors at work.
# The syntax line pins the Dockerfile frontend by digest: it is what honours RUN --network=none.
# PORT: mirror docker/dockerfile:1.7 (by this digest) into the internal registry and point the syntax line at it.

ARG NODE_IMAGE=node:26.15.1-bookworm-slim@sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214
ARG PYTHON_IMAGE=python:3.12.15-slim-bookworm@sha256:6a0e06f5ba0b373d051aabd3fffb9b873f27f9a2a3a14bcbe37dee6f0e3bbc70
ARG UV_IMAGE=ghcr.io/astral-sh/uv:0.13.1@sha256:4a1f3666816dafadd20ceb71eac9a7d56d7ef30279f7d64048519ab901ada336

FROM ${UV_IMAGE} AS uv

# --- verify -------------------------------------------------------------------------------------------------------
FROM ${PYTHON_IMAGE} AS verify
COPY --from=recipe frozen.sha256 vendor.sha256 /recipe/
COPY --from=recipe basis-ui-*.tgz /opt/adb/vendor/
WORKDIR /work/repo
COPY frontend/package.json frontend/pnpm-lock.yaml frontend/pnpm-workspace.yaml frontend/
COPY backend/pyproject.toml backend/uv.lock backend/
RUN sha256sum --check --strict /recipe/frozen.sha256 \
 && cd /opt/adb/vendor && sha256sum --check --strict /recipe/vendor.sha256

# --- frontend -----------------------------------------------------------------------------------------------------
FROM ${NODE_IMAGE} AS frontend-deps
ARG PNPM_VERSION=12.18.0
ARG NPM_REGISTRY=https://registry.npmjs.org/
RUN npm install --global --no-fund --no-audit --registry "${NPM_REGISTRY}" "pnpm@${PNPM_VERSION}" \
 && mkdir -p /checks /work/repo && chown node:node /checks /work/repo
COPY --from=verify /opt/adb/vendor/ /opt/adb/vendor/
COPY --from=verify --chown=node:node /work/repo/frontend/ /work/repo/frontend/
USER node
WORKDIR /work/repo/frontend
RUN pnpm install --frozen-lockfile --ignore-scripts --registry "${NPM_REGISTRY}"

FROM frontend-deps AS frontend-src
COPY --chown=node:node frontend/ /work/repo/frontend/

FROM frontend-src AS typecheck
RUN --network=none node_modules/.bin/tsc --noEmit && touch /checks/typecheck

FROM frontend-src AS frontend-tests
RUN --network=none node_modules/.bin/vp test run && touch /checks/frontend-tests

FROM frontend-src AS frontend-build
RUN --network=none node_modules/.bin/vp build && test -f dist/index.html

# --- backend ------------------------------------------------------------------------------------------------------
FROM ${PYTHON_IMAGE} AS backend-deps
ARG UV_INDEX_URL=https://pypi.org/simple
COPY --from=uv /uv /usr/local/bin/uv
ENV UV_PYTHON_DOWNLOADS=never \
    UV_PYTHON=/usr/local/bin/python3 \
    UV_COMPILE_BYTECODE=1 \
    UV_LINK_MODE=copy \
    UV_NO_CACHE=1
COPY --from=verify /work/repo/backend/ /work/repo/backend/
WORKDIR /work/repo/backend
# The test environment (with the dev group) beside the project, and the runtime one (without it) at /app/.venv.
RUN UV_INDEX_URL="${UV_INDEX_URL}" uv sync --frozen --no-install-project \
 && UV_INDEX_URL="${UV_INDEX_URL}" UV_PROJECT_ENVIRONMENT=/app/.venv uv sync --frozen --no-dev --no-install-project \
 && useradd --uid 10001 --user-group --no-create-home --shell /usr/sbin/nologin app \
 && mkdir -p /checks && chown -R app:app /checks /work/repo/backend

FROM backend-deps AS backend-tests
COPY --chown=app:app backend/ /work/repo/backend/
USER app
RUN --network=none PYTHONDONTWRITEBYTECODE=1 .venv/bin/python -m pytest -q -p no:cacheprovider \
 && touch /checks/backend-tests

# --- runtime ------------------------------------------------------------------------------------------------------
FROM scratch AS checked
COPY --from=typecheck /checks/typecheck /
COPY --from=frontend-tests /checks/frontend-tests /
COPY --from=backend-tests /checks/backend-tests /

FROM ${PYTHON_IMAGE} AS runtime
ARG APP_ID
ARG RELEASE_ID
ARG SOURCE_COMMIT
ARG RECIPE_VERSION
# The image is built only from a tree whose checks passed, and carries no pip.
RUN --mount=type=bind,from=checked,target=/run/checked \
    test -f /run/checked/typecheck && test -f /run/checked/frontend-tests && test -f /run/checked/backend-tests \
 && rm -rf /usr/local/lib/python3.12/site-packages/pip /usr/local/lib/python3.12/site-packages/pip-* /usr/local/bin/pip* \
 && groupadd --gid 10001 app && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin app
COPY --from=backend-deps /app/.venv /app/.venv
COPY backend/app/ /app/backend/app/
COPY --from=frontend-build /work/repo/frontend/dist/ /app/frontend/dist/
RUN python -m compileall -q /app/backend/app
ENV PATH=/app/.venv/bin:/usr/local/bin:/usr/bin:/bin \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    APP_STATIC_DIR=/app/frontend/dist
LABEL org.opencontainers.image.revision="${SOURCE_COMMIT}" \
      io.agent-devbox.app-id="${APP_ID}" \
      io.agent-devbox.release-id="${RELEASE_ID}" \
      io.agent-devbox.recipe-version="${RECIPE_VERSION}"
USER 10001:10001
WORKDIR /app/backend
EXPOSE 8000
CMD ["/app/.venv/bin/python", "-m", "uvicorn", "app.main:app", "--host", "0.0.0.0", "--port", "8000"]
