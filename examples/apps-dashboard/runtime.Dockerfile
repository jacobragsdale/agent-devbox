# syntax=docker/dockerfile:1.7@sha256:a57df69d0ea827fb7266491f2813635de6f17269be881f696fbfdf2d83dda33e
# The runtime image every released app of templates/dashboard shares: Python and the template's own packages, as UID 10001,
# with no Node, no build tools, no pip and no app. The dev deployer adds the app as one layer (crates/deployer/src/image.rs):
#
#   /app/backend/app      the backend, as saved
#   /app/frontend/dist    the built pages
#
# Build it once for each template version, together with the development image, and pin both by digest.
#
# Build contexts (docker-bake.hcl wires them): template is templates/dashboard.
#
# PORT: the images and UV_INDEX_URL point at internal mirrors at work.

ARG PYTHON_IMAGE=python:3.12.15-slim-bookworm@sha256:6a0e06f5ba0b373d051aabd3fffb9b873f27f9a2a3a14bcbe37dee6f0e3bbc70
ARG UV_IMAGE=ghcr.io/astral-sh/uv:0.13.1@sha256:4a1f3666816dafadd20ceb71eac9a7d56d7ef30279f7d64048519ab901ada336

FROM ${UV_IMAGE} AS uv

FROM ${PYTHON_IMAGE} AS packages
ARG UV_INDEX_URL=https://pypi.org/simple
COPY --from=uv /uv /usr/local/bin/uv
COPY --from=template project/backend/pyproject.toml project/backend/uv.lock /src/
RUN cd /src && UV_INDEX_URL="${UV_INDEX_URL}" UV_PROJECT_ENVIRONMENT=/app/.venv UV_PYTHON=/usr/local/bin/python3 \
      UV_PYTHON_DOWNLOADS=never UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy UV_NO_CACHE=1 \
      uv sync --frozen --no-dev --no-install-project

FROM ${PYTHON_IMAGE}
RUN rm -rf /usr/local/lib/python3.12/site-packages/pip /usr/local/lib/python3.12/site-packages/pip-* /usr/local/bin/pip* \
 && groupadd --gid 10001 app && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin app \
 && mkdir -p /app/backend/app /app/frontend/dist
COPY --from=packages /app/.venv /app/.venv
ENV PATH=/app/.venv/bin:/usr/local/bin:/usr/bin:/bin \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    APP_STATIC_DIR=/app/frontend/dist
USER 10001:10001
WORKDIR /app/backend
EXPOSE 8000
CMD ["/app/.venv/bin/python", "-m", "uvicorn", "app.main:app", "--host", "0.0.0.0", "--port", "8000"]
