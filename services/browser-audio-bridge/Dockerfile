# syntax=docker/dockerfile:1.7
# Browser Audio Bridge (multi-arch Debian Trixie, Chromium/Brave/Chrome + Xtigervnc/DRI3/noVNC + Playwright + PulseAudio + FFmpeg)
FROM --platform=$TARGETPLATFORM python:3.12-slim-trixie

ARG INSTALL_BROWSERS=chromium,brave,chrome

ENV DEBIAN_FRONTEND=noninteractive \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PIP_NO_CACHE_DIR=1 \
    BRIDGE_HOST=0.0.0.0 \
    BRIDGE_PORT=8098 \
    BROWSER_CDP_PORT=9222 \
    BROWSER_CDP_INTERNAL_PORT=9223 \
    PULSE_SINK=engram_browser \
    CHROMIUM_BIN=/usr/bin/chromium \
    BROWSER_PROFILES_DIR=/var/lib/engram/browser-profiles \
    NOVNC_WEB_DIR=/usr/share/novnc \
    DISPLAY=:99

# Base audio, Xtigervnc (DRI3), GPU/Mesa + VA-API + llvmpipe fallback, lightweight WM, noVNC, and D-Bus utilities
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    dbus-x11 \
    ffmpeg \
    fonts-dejavu-core \
    fonts-liberation \
    fonts-noto-color-emoji \
    gnupg \
    libatomic1 \
    libegl-mesa0 \
    libgbm1 \
    libgl1-mesa-dri \
    libvulkan1 \
    mesa-va-drivers \
    mesa-vulkan-drivers \
    novnc \
    openbox \
    pulseaudio \
    pulseaudio-utils \
    tigervnc-standalone-server \
    va-driver-all \
    vainfo \
    x11-xkb-utils \
    xsel \
    && rm -rf /var/lib/apt/lists/*

# Install selected browsers (chromium, brave, chrome)
RUN set -eux; \
    ARCH="$(dpkg --print-architecture)"; \
    IFS=','; \
    for b in ${INSTALL_BROWSERS}; do \
      b_trim="$(echo "$b" | tr -d '[:space:]')"; \
      case "$b_trim" in \
        chromium) \
          apt-get update && apt-get install -y --no-install-recommends chromium; \
          rm -rf /var/lib/apt/lists/*; \
          ;; \
        brave) \
          curl -fsSLo /usr/share/keyrings/brave-browser-archive-keyring.gpg \
            https://brave-browser-apt-release.s3.brave.com/brave-browser-archive-keyring.gpg; \
          echo "deb [signed-by=/usr/share/keyrings/brave-browser-archive-keyring.gpg arch=${ARCH}] https://brave-browser-apt-release.s3.brave.com/ stable main" \
            > /etc/apt/sources.list.d/brave-browser-release.list; \
          if apt-get update && apt-get install -y --no-install-recommends brave-browser; then \
            echo "Installed brave-browser (${ARCH})"; \
          else \
            echo "WARNING: brave-browser installation failed on ${ARCH}; continuing." >&2; \
          fi; \
          rm -rf /var/lib/apt/lists/*; \
          ;; \
        chrome) \
          CHROME_URL="https://dl.google.com/linux/direct/google-chrome-stable_current_${ARCH}.deb"; \
          if curl -fsSL -o /tmp/google-chrome.deb "${CHROME_URL}"; then \
            apt-get update && apt-get install -y --no-install-recommends /tmp/google-chrome.deb || \
              echo "WARNING: google-chrome .deb install failed on ${ARCH}; continuing." >&2; \
            rm -rf /var/lib/apt/lists/*; \
          else \
            echo "WARNING: Google Chrome .deb not available at ${CHROME_URL} (${ARCH}); continuing without chrome." >&2; \
          fi; \
          rm -f /tmp/google-chrome.deb; \
          ;; \
        "") ;; \
        *) \
          echo "WARNING: Unknown browser in INSTALL_BROWSERS: ${b_trim}" >&2; \
          ;; \
      esac; \
    done

RUN groupadd --gid 1000 bridge \
    && useradd --uid 1000 --gid bridge --create-home --shell /bin/bash bridge \
    && mkdir -p /app /tmp/pulse-engram /var/lib/engram/browser-profiles /var/lib/engram/credentials \
    && chown -R bridge:bridge /app /tmp/pulse-engram /var/lib/engram/browser-profiles /var/lib/engram/credentials \
    && chmod 700 /var/lib/engram/browser-profiles

WORKDIR /app

RUN pip install --no-cache-dir "aiohttp>=3.9,<4.0" "playwright>=1.48" "pychromecast>=14.0,<15.0" "pyyaml>=6.0,<7.0"

COPY bridge_server.py /app/bridge_server.py
COPY cast_controller.py /app/cast_controller.py
COPY cdp_proxy.py /app/cdp_proxy.py
COPY config_yaml.py /app/config_yaml.py
COPY credentials_vault.py /app/credentials_vault.py
COPY entrypoint.sh /app/entrypoint.sh

RUN chmod +x /app/entrypoint.sh && chown -R bridge:bridge /app

USER bridge

EXPOSE 8098 9222

HEALTHCHECK --interval=15s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:${BRIDGE_PORT:-8098}/healthz || exit 1

ENTRYPOINT ["/app/entrypoint.sh"]
