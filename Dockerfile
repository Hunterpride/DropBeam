# syntax=docker/dockerfile:1
#
# DropBeam — production image for Render / Koyeb / Fly / any Docker host.
#   docker build -t dropbeam .
#   docker run -p 3000:3000 -e PORT=3000 dropbeam
#
# The builder uses the *bookworm* variant of rust:1-slim on purpose: the runtime
# stage is debian:bookworm-slim, and matching the two keeps the glibc symbol
# versions compatible (a trixie-built binary would fail on bookworm with
# "GLIBC_2.38 not found").

# ───────────────────────────── builder ─────────────────────────────
FROM rust:1-slim-bookworm AS builder

# rust:slim carries the toolchain but no linker — install one for the Rust build.
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_TERM_COLOR=never \
    CARGO_INCREMENTAL=0

WORKDIR /usr/src/app

# Dependency layer: compile the crate graph against a stub main so the heavy
# dependencies stay cached in this layer and only rebuild when Cargo.toml or
# Cargo.lock changes. The stub references the direct dependencies so cargo does
# not emit "unused dependency" warnings for this throwaway build.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && printf 'fn main() { let _ = axum::Router::<()>::new(); let _ = tower_http::services::ServeDir::new("."); let _ = serde_json::json!({"stub": true}); let _ = futures_util::future::ready(1); }\n' > src/main.rs \
    && cargo build --release \
    && rm -rf src

# Real sources + the served static/ tree.
COPY src ./src
COPY static ./static
RUN touch src/main.rs && cargo build --release \
    && strip target/release/dropbeam || true

# ───────────────────────────── runtime ─────────────────────────────
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --uid 10001 dropbeam

WORKDIR /app

# Only the binary and the assets — no toolchain, no sources, no build cache.
COPY --from=builder /usr/src/app/target/release/dropbeam /usr/local/bin/dropbeam
COPY --from=builder /usr/src/app/static /app/static

# Render and Koyeb inject PORT; 3000 is the local/default.
ENV PORT=3000 \
    RUST_BACKTRACE=1

USER dropbeam
EXPOSE 3000

# Container health probe → GET /healthz, exit 0 on 200.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/dropbeam", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/dropbeam"]
