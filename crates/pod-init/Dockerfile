FROM rust:1-bookworm AS build
ENV CARGO_BUILD_JOBS=2
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p agent-devbox-pod-init && \
    cp target/release/agent-devbox-pod /pod

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && apt-get clean
COPY --from=build /pod /usr/local/bin/agent-devbox-pod
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/agent-devbox-pod"]
