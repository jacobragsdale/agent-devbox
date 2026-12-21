FROM rust:1-bookworm AS build
ARG FEATURES=""
ENV CARGO_BUILD_JOBS=2
WORKDIR /src
RUN if [ -n "$FEATURES" ]; then apt-get update && apt-get install -y --no-install-recommends libkrb5-dev libclang-dev; fi
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p agent-devbox-server --features "$FEATURES" && \
    cp target/release/agent-devbox-server /server

FROM debian:bookworm-slim
ARG FEATURES=""
# git is used only by `--source local` (the home lab's bare repositories).
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git ${FEATURES:+libkrb5-3 libgssapi-krb5-2} && apt-get clean
COPY --from=build /server /usr/local/bin/agent-devbox-server
# App starters, read by `--templates-dir` (Helm value `apps.api.templatesDir`).
COPY templates /opt/agent-devbox/templates
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/agent-devbox-server"]
