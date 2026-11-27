# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder
WORKDIR /app

# Pre-compile dependencies in a cached layer
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && \
    echo "pub fn placeholder() {}" > src/lib.rs && \
    echo "fn main() {}" > src/main.rs && \
    cargo build --release --bin s3-navigator && \
    rm -rf src

# Build the real backend binary
COPY src ./src
RUN touch src/lib.rs src/main.rs && \
    cargo build --release --bin s3-navigator && \
    strip /app/target/release/s3-navigator

FROM debian:bookworm-slim AS runtime

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      ffmpeg \
      ca-certificates \
      tzdata && \
    rm -rf /var/lib/apt/lists/*

RUN groupadd --gid 10001 s3nav && \
    useradd --uid 10001 --gid 10001 --home-dir /config --shell /usr/sbin/nologin --no-create-home s3nav && \
    mkdir -p /config /cache && \
    chown -R 10001:10001 /config /cache

COPY --from=builder /app/target/release/s3-navigator /usr/local/bin/s3-navigator

ENV S3NAV_CONFIG_PATH=/config/config.toml \
    S3NAV_CACHE_DIR=/cache \
    S3NAV_LISTEN_ADDR=0.0.0.0:8080 \
    S3NAV_LOG_FORMAT=json

EXPOSE 8080
VOLUME ["/config", "/cache"]
USER 10001:10001

HEALTHCHECK --interval=15s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/s3-navigator", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/s3-navigator"]
