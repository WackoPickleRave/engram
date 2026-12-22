# syntax=docker/dockerfile:1.7
# Multi-stage React + Rust core + MCP servers (linux/arm64 Linux server & Mac Apple Silicon, zero Python ML).

FROM --platform=$BUILDPLATFORM node:22-slim AS web-builder
WORKDIR /web
COPY web/package.json ./
RUN npm install --no-audit --no-fund
COPY web/index.html web/tsconfig.json web/vite.config.ts ./
COPY web/src ./src
COPY docs /docs
RUN npm run build

FROM --platform=$TARGETPLATFORM rust:1.93-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    cmake \
    libopus-dev \
    libprotobuf-dev \
    pkg-config \
    protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY --from=web-builder /web/dist ./web/dist
COPY core/skills ./core/skills

RUN cargo build --release --workspace \
    --bin engram-core \
    --bin engram-media-mcp \
    --bin engram-memory-mcp \
    --bin engram-tasks-mcp \
    --bin engram-t3

FROM --platform=$TARGETPLATFORM debian:trixie-slim

ENV DEBIAN_FRONTEND=noninteractive \
    ENGRAM_HOST=0.0.0.0 \
    ENGRAM_TTS_HTTP_PORT=8095 \
    ENGRAM_ADMIN_HOST=0.0.0.0 \
    ENGRAM_ADMIN_HTTP_PORT=8099 \
    CODEX_HOME=/var/lib/engram/codex \
    CODEX_WORKDIR=/workspace \
    OBSIDIAN_VAULT_PATH=/var/lib/engram/vault \
    QDRANT_URL=http://engram-qdrant:6333 \
    QDRANT_COLLECTION=engram_memory \
    HF_HOME=/var/lib/engram/models/hf \
    XDG_CACHE_HOME=/var/lib/engram/models/xdg \
    ML_WORKER_URL=http://engram-ml-worker:8093 \
    BROWSER_CDP_ENDPOINT=http://browser-audio-bridge:9222 \
    PLAYWRIGHT_CLI_ENABLED=true \
    PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1

ARG CODEX_CLI_SPEC=@openai/codex@latest

# Runtime utilities, Node.js 22 LTS, Codex CLI + Playwright CLI (without browser binaries), and standalone yt-dlp
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    git \
    gnupg \
    libcap2-bin \
    libopus0 \
    procps \
    && curl -fsSL https://deb.nodesource.com/setup_22.x | bash - \
    && apt-get install -y --no-install-recommends nodejs \
    && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm install -g ${CODEX_CLI_SPEC} @playwright/cli \
    && npm cache clean --force \
    && arch="$(uname -m)" \
    && if [ "$arch" = "aarch64" ]; then \
         yt_asset="yt-dlp_linux_aarch64"; \
       else \
         yt_asset="yt-dlp_linux"; \
       fi \
    && curl -fsSL "https://github.com/yt-dlp/yt-dlp/releases/latest/download/${yt_asset}" -o /usr/local/bin/yt-dlp \
    && chmod +x /usr/local/bin/yt-dlp \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --gid 1000 engram \
    && useradd --uid 1000 --gid engram --create-home --shell /bin/bash engram \
    && mkdir -p /app/web /app/core/config /workspace /var/lib/engram/codex /var/lib/engram/data /var/lib/engram/vault /var/lib/engram/skills /var/lib/engram/models/hf /var/lib/engram/models/xdg /home/engram/.cache /usr/local/share/engram/skills \
    && ln -sfn /var/lib/engram/models/hf /home/engram/.cache/huggingface \
    && ln -sfn /var/lib/engram/vault /workspace/vault \
    && chown -R engram:engram /app /workspace /var/lib/engram /home/engram/.cache /usr/local/share/engram

WORKDIR /app

COPY --from=builder /src/target/release/engram-core /usr/local/bin/engram-core
COPY --from=builder /src/target/release/engram-media-mcp /usr/local/bin/engram-media-mcp
COPY --from=builder /src/target/release/engram-memory-mcp /usr/local/bin/engram-memory-mcp
COPY --from=builder /src/target/release/engram-tasks-mcp /usr/local/bin/engram-tasks-mcp
COPY --from=builder /src/target/release/engram-t3 /usr/local/bin/engram-t3
COPY --from=web-builder /web/dist /app/web/dist
COPY core/config/codex_config.toml.template /app/core/config/codex_config.toml.template

RUN chown -R engram:engram /app && (setcap cap_net_bind_service=+ep /usr/local/bin/engram-core || true)

USER engram

RUN cd /home/engram && (playwright-cli install --skills || true)

COPY --chown=engram:engram core/skills/ /usr/local/share/engram/skills/

EXPOSE 8095 8099

HEALTHCHECK --interval=15s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:${ENGRAM_TTS_HTTP_PORT:-8095}/healthz || exit 1

CMD ["engram-core"]
