# syntax=docker/dockerfile:1.7
#
# LMForge — CPU/llama.cpp container image.
#
# This image ships:
#   - the lmforge orchestrator binary (built from this repo)
#   - llama-server (binary build) for chat / embed / rerank inference
#
# It does NOT ship oMLX (Apple-only) or SGLang (CUDA-only). For NVIDIA hosts
# build the SGLang image separately with `Dockerfile.cuda` (planned).
#
# Build:   docker build -t lmforge:cpu .
# Run:     docker run --rm -p 11430:11430 -v lmforge-data:/root/.lmforge lmforge:cpu
# Health:  curl http://localhost:11430/health

# ─────────────────────────────────────────────────────────────────────────────
# Stage 1a — build the SvelteKit dashboard (static)
# ─────────────────────────────────────────────────────────────────────────────
FROM node:26-bookworm-slim AS ui-builder
WORKDIR /ui
COPY ui/package.json ui/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY ui/ ./
# The bundle for /ui goes to /ui/build-web
RUN npm run build:web

# ─────────────────────────────────────────────────────────────────────────────
# Stage 1b — build the lmforge binary
# ─────────────────────────────────────────────────────────────────────────────
# Same version as rust-toolchain.toml; scripts/util/test-docker-image.sh checks it.
FROM rust:1.100.1-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    libssl-dev \
    pkg-config \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# The desktop shell is a workspace member, so cargo needs its manifest and a
# target to exist, though it is not built here.
COPY ui/src-tauri/Cargo.toml ui/src-tauri/Cargo.toml
RUN mkdir -p ui/src-tauri/src && touch ui/src-tauri/src/lib.rs \
 && echo 'fn main() {}' > ui/src-tauri/src/main.rs

COPY Cargo.toml Cargo.lock build.rs ./
COPY data ./data
COPY src ./src
COPY --from=ui-builder /ui/build-web ui/build-web

# The cache mounts keep compiled dependencies between builds.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin lmforge --features dashboard \
 && cp target/release/lmforge /usr/local/bin/lmforge

# ─────────────────────────────────────────────────────────────────────────────
# Stage 1c — fetch llama.cpp (CPU build)
# ─────────────────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim AS engine

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*

# The same list the daemon verifies its downloads against. It names the file,
# and the file name carries the release tag, so no version is repeated here.
COPY data/engines/llamacpp/SHA256SUMS /tmp/SHA256SUMS
RUN set -eu; cd /tmp; \
    grep -E '  llama-b[0-9]+-bin-ubuntu-x64\.tar\.gz$' SHA256SUMS > engine.sha256; \
    file=$(cut -d' ' -f3 engine.sha256); \
    tag=$(echo "$file" | cut -d- -f2); \
    curl -fsSLO "https://github.com/ggml-org/llama.cpp/releases/download/$tag/$file"; \
    sha256sum -c engine.sha256; \
    mkdir /opt/llamacpp; \
    tar -xzf "$file" -C /opt/llamacpp --strip-components=1

# ─────────────────────────────────────────────────────────────────────────────
# Stage 2 — runtime
# ─────────────────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim AS runtime

# Runtime deps:
#   - ca-certificates: HuggingFace HTTPS pulls + image preflight
#   - libgomp1, libssl3: llama.cpp
#   - lsof, procps: startup cleanup and orphan kill paths in start.rs
#   - curl: health check
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libgomp1 \
    libssl3 \
    lsof \
    procps \
 && rm -rf /var/lib/apt/lists/*

# llama-server finds its libraries next to itself. The variable makes the
# daemon use this copy instead of downloading one into the volume, so a new
# image always runs its own engine.
COPY --from=engine /opt/llamacpp /opt/llamacpp
ENV LMFORGE_LLAMACPP_BIN=/opt/llamacpp/llama-server

COPY --from=builder /usr/local/bin/lmforge /usr/local/bin/lmforge

# The daemon opens a network port and reads files from the internet, so it does
# not run as root. HOME stays /root: volumes of earlier images are mounted there.
# Files in such a volume belong to root; README, "Docker", has the one command
# that gives them to this user.
RUN useradd --uid 10001 --no-create-home --home-dir /root --shell /usr/sbin/nologin lmforge \
 && mkdir -p /root/.lmforge && chown -R lmforge:lmforge /root && chmod 755 /root
ENV HOME=/root
USER lmforge

# Persistent state mount point. Models, logs, hardware probe, models.json,
# and the `engines/` PID files all live here. Host should bind a volume.
VOLUME ["/root/.lmforge"]

# 11430: API server. Map it to another host port with `docker run -p`.
EXPOSE 11430
# 11443: the same with https, when [tls] is enabled in config.toml.
EXPOSE 11443

# Bind 0.0.0.0 so requests from outside the container reach the daemon.
# Auth defaults still apply: trusted_networks covers RFC1918 + loopback,
# so adjacent docker network traffic is allowed without a token. Set
# `LMFORGE_REFUSE_UNSAFE_BIND=1` to refuse startup when no api_key/CIDR is
# configured (recommended for production deployments).
ENV LMFORGE_BIND=0.0.0.0

HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:11430/health || exit 1

ENTRYPOINT ["lmforge"]
# --foreground: the container lives as long as its first process.
CMD ["start", "--foreground", "--port", "11430"]
