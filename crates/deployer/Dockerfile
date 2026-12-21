FROM rust:1-bookworm AS build
ENV CARGO_BUILD_JOBS=2
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p agent-devbox-deployer && \
    cp target/release/agent-devbox-deployer /deployer

# trixie for a current skopeo (--preserve-digests, --retry-times, --no-tags). The binary
# links only glibc, which stays compatible with the older bookworm build stage.
# Images are bound by digest and build evidence, not signatures, hence the default policy.
FROM debian:trixie-slim
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates skopeo && \
    apt-get clean && rm -rf /var/lib/apt/lists/* && \
    mkdir -p /etc/containers && \
    if [ ! -f /etc/containers/policy.json ]; then \
      printf '%s\n' '{"default":[{"type":"insecureAcceptAnything"}]}' > /etc/containers/policy.json; \
    fi && \
    mkdir -p /var/tmp/agent-devbox-deployer && chown 1000:1000 /var/tmp/agent-devbox-deployer
COPY --from=build /deployer /usr/local/bin/agent-devbox-deployer
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/agent-devbox-deployer"]
