# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
#
# The image of pacod-bench (the API, the run queue, and the command line). Build from the
# repository root:
#
#   docker build -f deploy/docker/rust.Dockerfile -t pacod-bench .
#
# The build context is narrowed by rust.Dockerfile.dockerignore (next to this file) to the
# Cargo workspace and the vendored crates. The layers follow pacod-gw's rust.Dockerfile: a
# cargo-chef recipe, third-party crates compiled once, then the workspace. The binary is linked
# statically against musl and runs on a distroless base without a shell; mimalloc replaces the
# musl allocator. It is its own health probe (`pacod-bench healthcheck`).

# By digest; the tag is for the reader (pacod-stack's make pins-update renews them).
ARG RUST_IMAGE=lukemathwalker/cargo-chef:0.1.78-rust-1.99.0-slim-trixie@sha256:bcda2cef02bedabfaf433379d82fecd02c0a428fb66fe28ab2d65c25c3db3b5e
ARG RUNTIME_IMAGE=gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5

FROM ${RUST_IMAGE} AS chef

# cargo auditable writes the list of crates into the program, where the scanner of the image's SBOM
# finds it (pacod-stack's README, Publishing the images).
RUN cargo install cargo-auditable --version 0.7.8 --locked

RUN apt-get update \
 && apt-get install -y --no-install-recommends musl-tools \
 && rm -rf /var/lib/apt/lists/*

# Every cargo call below builds for <arch>-unknown-linux-musl, the platform being built: amd64
# and arm64 hosts build their own images.
RUN set -eu; \
    triple="$(uname -m)-unknown-linux-musl"; \
    rustup target add "$triple"; \
    printf '%s' "$triple" > /rust-target; \
    printf '[build]\ntarget = "%s"\n' "$triple" >> "$CARGO_HOME/config.toml"

ENV CARGO_INCREMENTAL=0 \
    CARGO_TERM_COLOR=never \
    CARGO_NET_RETRY=5

WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path /recipe.json

FROM chef AS deps
COPY --from=planner /recipe.json /recipe.json
# The recipe leaves out path dependencies outside the workspace: the vendored crates come as
# they are (they change only when vendored again).
COPY vendor/pacod-gw /src/vendor/pacod-gw
COPY vendor/pacod-id/crates /src/vendor/pacod-id/crates
RUN --mount=type=cache,id=pacod-bench-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=pacod-bench-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    cargo chef cook --release --locked --workspace --recipe-path /recipe.json

FROM deps AS build
COPY . .
RUN --mount=type=cache,id=pacod-bench-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=pacod-bench-cargo-git,target=/usr/local/cargo/git,sharing=locked \
    set -eu; \
    cargo auditable build --release --locked --workspace --bin pacod-bench; \
    install -D "target/$(cat /rust-target)/release/pacod-bench" /out/pacod-bench

# ---------------------------------------------------------------------------------------------
# bench-api: the API on 8190, metrics on 9190.
# ---------------------------------------------------------------------------------------------
FROM ${RUNTIME_IMAGE} AS api
ARG VERSION=dev
ARG VCS_REF=unknown
LABEL org.opencontainers.image.title="pacod-bench" \
      org.opencontainers.image.description="pacod-benchmark: benchmarks of pacod-gw, its proxy mode and other gateways" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${VCS_REF}"
COPY --from=build /out/pacod-bench /usr/local/bin/pacod-bench
USER 65532:65532
WORKDIR /
ENV BENCH_LISTEN=0.0.0.0:8190 \
    BENCH_METRICS_LISTEN=0.0.0.0:9190
EXPOSE 8190 9190
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/pacod-bench"]
CMD ["serve"]
