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
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ${FEATURES:+libkrb5-3 libgssapi-krb5-2} && apt-get clean
COPY --from=build /server /usr/local/bin/agent-devbox-server
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/agent-devbox-server"]
