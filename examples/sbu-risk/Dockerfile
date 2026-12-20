# syntax=docker/dockerfile:1
# Example Tier B (Standard Legacy — Service Account) SBU devbox image for Risk.
# Uses read-only credentials mounted via External Secrets Operator at /run/secrets/sbu/
# (never baked into image layers and never passed via process env).
# PORT: Point BASE_IMAGE, ODBC driver URL, and private PyPI index at internal mirrors.

ARG BASE_IMAGE=contoso.azurecr.io/agent-devbox/base:debian-12
FROM ${BASE_IMAGE}

USER root

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# Install unixODBC runtime libraries (placeholder for vendor ODBC drivers such as SQL Server / Oracle).
# PORT: Install Microsoft msodbcsql18 or Oracle Instant Client from internal package mirror.
RUN apt-get update && apt-get install -y --no-install-recommends \
      unixodbc odbcinst \
      libaio1 \
 && apt-get clean \
 && mkdir -p /run/secrets/sbu \
 && chmod 0555 /run/secrets/sbu

ENV UV_SYSTEM_PYTHON=1 \
    UV_PYTHON_INSTALL_DIR=/opt/python \
    SBU_SECRETS_DIR=/run/secrets/sbu

RUN uv python install 3.12 --install-dir /opt/python \
 && chmod -R a+rX /opt/python \
 && ln -sf "$(uv python find --managed-python 3.12)" /usr/local/bin/python3 \
 && ln -sf "$(uv python find --managed-python 3.12)" /usr/local/bin/python

# PORT: Install internal risk analytics libraries from private PyPI via BuildKit secret.
# RUN --mount=type=secret,id=pypi_netrc,target=/root/.netrc \
#     uv pip install --index-url https://pypi.contoso.internal/simple \
#       risk-analytics pyodbc pandas sqlalchemy
RUN uv pip install --python /usr/local/bin/python3 --break-system-packages \
      pandas sqlalchemy

COPY devbox-smoke.sh /usr/local/bin/devbox-smoke
RUN chmod 0755 /usr/local/bin/devbox-smoke

# Re-verify no setuid/setgid binaries were introduced and drop back to UID 1000.
RUN find / -xdev \( -perm -4000 -o -perm -2000 \) -type f -exec chmod a-s {} + || true

USER 1000:1000
WORKDIR /work/repo
