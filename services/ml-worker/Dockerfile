# Thin local CPU/ONNX ML worker (VAD, STT, TTS) for linux/arm64 (Linux server + Apple Silicon), zero CUDA.
FROM --platform=$TARGETPLATFORM python:3.11-slim-bookworm

ARG INSTALL_VOICE_DEPS=1

ENV DEBIAN_FRONTEND=noninteractive \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PIP_NO_CACHE_DIR=1 \
    ML_WORKER_HOST=0.0.0.0 \
    ML_WORKER_PORT=8093 \
    ENGRAM_MODELS_DIR=/var/lib/engram/models \
    HF_HOME=/var/lib/engram/models/hf \
    SUPERTONIC_CACHE_DIR=/var/lib/engram/models/supertonic3

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    espeak-ng \
    libgomp1 \
    libsndfile1 \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --gid 1000 engram \
    && useradd --uid 1000 --gid engram --create-home --shell /bin/bash engram \
    && mkdir -p /app /var/lib/engram/models /var/lib/engram/models/hf /var/lib/engram/models/supertonic3 \
    && chown -R engram:engram /app /var/lib/engram

WORKDIR /app

COPY pyproject.toml /app/pyproject.toml
COPY ml_worker /app/ml_worker

RUN pip install --upgrade pip \
    && if [ "${INSTALL_VOICE_DEPS}" = "1" ]; then \
         pip install --no-cache-dir --extra-index-url https://download.pytorch.org/whl/cpu -e "/app[voice]"; \
       else \
         pip install --no-cache-dir -e "/app" onnxruntime; \
       fi \
    && chown -R engram:engram /app

USER engram

EXPOSE 8093

HEALTHCHECK --interval=15s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:${ML_WORKER_PORT:-8093}/healthz || exit 1

CMD ["engram-ml-worker"]
