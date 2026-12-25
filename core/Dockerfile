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
    OPENCODE_HOME=/var/lib/engram/opencode \
    OPENCODE_WORKDIR=/workspace \
    OBSIDIAN_VAULT_PATH=/var/lib/engram/vault \
    QDRANT_URL=http://engram-qdrant:6333 \
    QDRANT_COLLECTION=engram_memory \
    HF_HOME=/var/lib/engram/models/hf \
    XDG_CACHE_HOME=/var/lib/engram/models/xdg \
    ML_WORKER_URL=http://engram-ml-worker:8093 \
    BROWSER_CDP_ENDPOINT=http://browser-audio-bridge:9222 \
    AGENT_BROWSER_ENABLED=true \
    AGENT_BROWSER_NO_XVFB=1 \
    AGENT_BROWSER_NO_VERSION_CHECK=1

ARG OPENCODE_CLI_SPEC=@opencode/cli@latest
ARG AGENT_BROWSER_VERSION=0.45.1

# Runtime utilities, Node.js 22 LTS, OpenCode CLI, pinned agent-browser native CLI, and standalone yt-dlp
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    git \
    gnupg \
    libcap2-bin \
    procps \
    ripgrep \
    && curl -fsSL https://deb.nodesource.com/setup_22.x | bash - \
    && apt-get install -y --no-install-recommends nodejs \
    && npm install -g "${OPENCODE_CLI_SPEC}" \
    && npm cache clean --force \
    && arch="$(uname -m)" \
    && if [ "$arch" = "aarch64" ]; then \
         yt_asset="yt-dlp_linux_aarch64"; \
         ab_asset="agent-browser-linux-arm64"; \
         ab_sha256="dfb777dc8730ed24ddbb9f832265307d3027c302660a04bd6c83f60fc7dc78c3"; \
       elif [ "$arch" = "x86_64" ]; then \
         yt_asset="yt-dlp_linux"; \
         ab_asset="agent-browser-linux-x64"; \
         ab_sha256="02a8212b11c45807eea77cee4dd3cd394f5b7574106d3b7f9d289fc23b934603"; \
       else \
         echo "Unsupported architecture for agent-browser: $arch" >&2; exit 1; \
       fi \
    && curl -fsSL "https://github.com/vercel-labs/agent-browser/releases/download/v${AGENT_BROWSER_VERSION}/${ab_asset}" -o /usr/local/bin/agent-browser \
    && echo "${ab_sha256}  /usr/local/bin/agent-browser" | sha256sum -c - \
    && chmod 0755 /usr/local/bin/agent-browser \
    && agent-browser --version \
    && curl -fsSL "https://github.com/yt-dlp/yt-dlp/releases/latest/download/${yt_asset}" -o /usr/local/bin/yt-dlp \
    && chmod +x /usr/local/bin/yt-dlp \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --gid 1000 engram \
    && useradd --uid 1000 --gid engram --create-home --shell /bin/bash engram \
    && mkdir -p /app/web /app/core/config /workspace /var/lib/engram/opencode /var/lib/engram/data /var/lib/engram/vault /var/lib/engram/skills /var/lib/engram/models/hf /var/lib/engram/models/xdg /home/engram/.cache /usr/local/share/engram/skills \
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

RUN chown -R engram:engram /app && (setcap cap_net_bind_service=+ep /usr/local/bin/engram-core || true)

USER engram

COPY --chown=engram:engram core/skills/ /usr/local/share/engram/skills/

EXPOSE 8095 8099

HEALTHCHECK --interval=15s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:${ENGRAM_TTS_HTTP_PORT:-8095}/healthz || exit 1

CMD ["engram-core"]
