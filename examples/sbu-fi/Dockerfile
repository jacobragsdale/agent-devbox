# syntax=docker/dockerfile:1
# Example Tier A (Gold — Data API) SBU devbox image for Fixed Income.
# Zero database credentials in pod; accesses FI Data API via Workload Identity.
# PORT: Point BASE_IMAGE and UV_INDEX_URL at internal ACR and private PyPI mirror.

ARG BASE_IMAGE=contoso.azurecr.io/agent-devbox/base:debian-12
FROM ${BASE_IMAGE}

USER root

# PORT: Configure internal PyPI index / credentials at build time (never bake tokens into layers).
ENV UV_SYSTEM_PYTHON=1 \
    UV_PYTHON_INSTALL_DIR=/opt/python \
    FI_DATA_API_URL=https://fi-data-api.contoso.internal

# Install Python 3.12 via uv and pre-install non-secret FI client packages.
# PORT: Replace placeholder packages with real internal packages (e.g. fi-core, fi-datasets)
#       fetched from https://pypi.contoso.internal/simple via BuildKit secrets if required.
RUN uv python install 3.12 --install-dir /opt/python \
 && chmod -R a+rX /opt/python \
 && ln -sf "$(uv python find --managed-python 3.12)" /usr/local/bin/python3 \
 && ln -sf "$(uv python find --managed-python 3.12)" /usr/local/bin/python

# Placeholder FI Data API dependencies (commented internal packages for reference):
# RUN --mount=type=secret,id=pypi_netrc,target=/root/.netrc \
#     uv pip install --index-url https://pypi.contoso.internal/simple \
#       fi-core fi-datasets dash polars pandas duckdb httpx pyarrow
RUN uv pip install --python /usr/local/bin/python3 --break-system-packages \
      httpx pandas polars duckdb

COPY devbox-smoke.sh /usr/local/bin/devbox-smoke
RUN chmod 0755 /usr/local/bin/devbox-smoke

# Re-verify no setuid/setgid binaries were introduced and drop back to UID 1000.
RUN find / -xdev \( -perm -4000 -o -perm -2000 \) -type f -exec chmod a-s {} + || true

USER 1000:1000
WORKDIR /work/repo
