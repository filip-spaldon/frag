# Multi-stage Dockerfile for frag-server (build context: repository root)
FROM rust:1-bookworm AS builder

WORKDIR /src

# Copy manifests first for better layer caching.
COPY Cargo.toml Cargo.lock ./
COPY crates/frag-privacy/Cargo.toml crates/frag-privacy/Cargo.toml
COPY crates/frag-server/Cargo.toml crates/frag-server/Cargo.toml

# Copy workspace sources (stub root crate so workspace validation succeeds without building desktop frag).
RUN mkdir -p src && printf 'fn main() {}\n' > src/main.rs
COPY crates/frag-privacy/src crates/frag-privacy/src
COPY crates/frag-server/migrations crates/frag-server/migrations
COPY crates/frag-server/assets crates/frag-server/assets
COPY crates/frag-server/src crates/frag-server/src

RUN cargo build --release --locked -p frag-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /var/lib/frag frag

COPY --from=builder /src/target/release/frag-server /usr/local/bin/frag-server

USER frag
EXPOSE 8787

ENV FRAG_BIND=0.0.0.0:8787
ENV RUST_LOG=frag_server=info

ENTRYPOINT ["/usr/local/bin/frag-server"]
