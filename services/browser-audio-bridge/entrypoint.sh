#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PYTHON_BIN="${PYTHON_BIN:-python3}"

# Apply defaults from engram.yaml (if present) before starting Xvfb/bridge
if [ -f "${SCRIPT_DIR}/config_yaml.py" ]; then
  eval "$("${PYTHON_BIN}" "${SCRIPT_DIR}/config_yaml.py" --export-shell)"
fi

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/pulse-engram}"
mkdir -p "${XDG_RUNTIME_DIR}"
chmod 700 "${XDG_RUNTIME_DIR}"

PROFILES_DIR="${BROWSER_PROFILES_DIR:-/var/lib/engram/browser-profiles}"
mkdir -p "${PROFILES_DIR}"
chmod 700 "${PROFILES_DIR}"

# Credentials vault folder (host ./secrets bind mount, mounted only into this container).
# A bind mount may be owned by the host user, so never abort startup here.
CREDENTIALS_FILE="${BROWSER_CREDENTIALS_FILE:-/var/lib/engram/credentials/credentials.toml}"
CREDENTIALS_DIR="$(dirname "${CREDENTIALS_FILE}")"
mkdir -p "${CREDENTIALS_DIR}" 2>/dev/null || true
if [ ! -w "${CREDENTIALS_DIR}" ]; then
  echo "WARNING: credentials folder ${CREDENTIALS_DIR} is not writable by uid $(id -u); saving passwords from the admin UI will fail (run 'make secrets-dir' or chown the host ./secrets folder)." >&2
fi

PULSE_SOCK="${XDG_RUNTIME_DIR}/native"
PULSE_SINK_NAME="${PULSE_SINK:-engram_browser}"
INTERNAL_CDP_PORT="${BROWSER_CDP_INTERNAL_PORT:-9223}"
DISPLAY_NUM="${DISPLAY:-:99}"
export DISPLAY="${DISPLAY_NUM}"

# Start PulseAudio daemon on a local unix socket with virtual null-sink (fail explicitly on error)
pulseaudio --daemonize=yes \
  --exit-idle-time=-1 \
  --disallow-exit=yes \
  --log-target=stderr \
  --use-pid-file=no \
  --load="module-native-protocol-unix socket=${PULSE_SOCK} auth-anonymous=1" \
  --load="module-null-sink sink_name=${PULSE_SINK_NAME} rate=48000 channels=2 format=s16le sink_properties=device.description=ENGRAM_Browser_Sink"

export PULSE_SERVER="unix:${PULSE_SOCK}"
export PULSE_SINK="${PULSE_SINK_NAME}"

# Wait briefly for PulseAudio unix socket to become ready
for _ in $(seq 1 20); do
  if [ -S "${PULSE_SOCK}" ]; then
    break
  fi
  sleep 0.1
done

if [ ! -S "${PULSE_SOCK}" ]; then
  echo "ERROR: PulseAudio socket ${PULSE_SOCK} did not appear." >&2
  exit 1
fi

# Prevent PulseAudio from suspending the virtual sink during pauses/track changes
pactl unload-module module-suspend-on-idle >/dev/null 2>&1 || true

pactl set-default-sink "${PULSE_SINK_NAME}"
if ! pactl list short sources | grep -q "${PULSE_SINK_NAME}\.monitor"; then
  echo "ERROR: PulseAudio monitor source ${PULSE_SINK_NAME}.monitor not found." >&2
  exit 1
fi

# Detect usable DRM render node for DRI3 / VA-API GPU acceleration (CPU llvmpipe fallback when absent/disabled)
GPU_MODE="$(printf '%s' "${BROWSER_GPU:-auto}" | tr '[:upper:]' '[:lower:]')"
RENDER_NODE=""
if [ "${GPU_MODE}" != "disabled" ] && [ "${GPU_MODE}" != "0" ] && [ "${GPU_MODE}" != "false" ] && [ "${GPU_MODE}" != "off" ]; then
  PREFERRED_NODE="${BROWSER_RENDER_NODE:-/dev/dri/renderD128}"
  if [ -r "${PREFERRED_NODE}" ] && [ -w "${PREFERRED_NODE}" ]; then
    RENDER_NODE="${PREFERRED_NODE}"
  else
    for candidate in /dev/dri/renderD*; do
      if [ -r "${candidate}" ] && [ -w "${candidate}" ]; then
        RENDER_NODE="${candidate}"
        break
      fi
    done
  fi
fi
export BROWSER_RENDER_NODE="${RENDER_NODE}"

# Parse XVFB_RESOLUTION (e.g. 1920x1080x24 -> GEOM=1920x1080, DEPTH=24)
XVFB_RESOLUTION="${XVFB_RESOLUTION:-1920x1080x24}"
IFS='x' read -r RES_W RES_H RES_D <<< "${XVFB_RESOLUTION}"
if [[ "${RES_W:-}" =~ ^[0-9]+$ ]] && [[ "${RES_H:-}" =~ ^[0-9]+$ ]]; then
  GEOM="${RES_W}x${RES_H}"
else
  GEOM="1920x1080"
fi
if [[ "${RES_D:-}" =~ ^[0-9]+$ ]]; then
  DEPTH="${RES_D}"
else
  DEPTH="24"
fi

# Start Xtigervnc (:99, DRI3 GPU when render node available, loopback RFB on :5900),
# falling back to legacy Xvfb + x11vnc only when Xtigervnc is not installed.
DISPLAY_INDEX="${DISPLAY_NUM#:}"
DISPLAY_INDEX="${DISPLAY_INDEX%%.*}"
rm -f "/tmp/.X${DISPLAY_INDEX}-lock" "/tmp/.X11-unix/X${DISPLAY_INDEX}"
USE_XTIGERVNC=0
DRI3_ACTIVE=0

_wait_x11_socket() {
  local pid="$1"
  for _ in $(seq 1 30); do
    if [ -S "/tmp/.X11-unix/X${DISPLAY_INDEX}" ]; then
      return 0
    fi
    if ! kill -0 "${pid}" 2>/dev/null; then
      return 1
    fi
    sleep 0.1
  done
  [ -S "/tmp/.X11-unix/X${DISPLAY_INDEX}" ]
}

if command -v Xtigervnc >/dev/null 2>&1; then
  USE_XTIGERVNC=1
  # Disable RFB cut-text / clipboard sync so Latin-1 ClientCutText cannot overwrite xsel UTF-8.
  XTIGERVNC_BASE_ARGS=(
    "${DISPLAY_NUM}"
    -geometry "${GEOM}"
    -depth "${DEPTH}"
    -localhost
    -rfbport 5900
    -SecurityTypes None
    -UseBlacklist=0
    -AlwaysShared
    -AcceptSetDesktopSize=0
    -AcceptCutText=0
    -SendCutText=0
    -SendPrimary=0
    -SetPrimary=0
    -ac
    -noreset
    -quiet
  )
  XTIGERVNC_TRY_DRI3=0
  if [ -n "${RENDER_NODE}" ]; then
    XTIGERVNC_HELP="$(Xtigervnc -help 2>&1 || true)"
    if grep -q -- '-rendernode' <<< "${XTIGERVNC_HELP}"; then
      XTIGERVNC_TRY_DRI3=1
    else
      echo "WARNING: Xtigervnc does not support -rendernode; starting without DRI3." >&2
    fi
  fi
  if [ "${XTIGERVNC_TRY_DRI3}" -eq 1 ]; then
    Xtigervnc "${XTIGERVNC_BASE_ARGS[@]}" -rendernode "${RENDER_NODE}" >"${XDG_RUNTIME_DIR}/xtigervnc.log" 2>&1 &
    XVNC_PID=$!
    if _wait_x11_socket "${XVNC_PID}"; then
      DRI3_ACTIVE=1
    elif ! kill -0 "${XVNC_PID}" 2>/dev/null; then
      wait "${XVNC_PID}" 2>/dev/null || true
      echo "WARNING: Xtigervnc exited early with -rendernode ${RENDER_NODE}; retrying once without -rendernode." >&2
      rm -f "/tmp/.X${DISPLAY_INDEX}-lock" "/tmp/.X11-unix/X${DISPLAY_INDEX}"
      Xtigervnc "${XTIGERVNC_BASE_ARGS[@]}" >"${XDG_RUNTIME_DIR}/xtigervnc.log" 2>&1 &
      XVNC_PID=$!
      _wait_x11_socket "${XVNC_PID}" || true
    fi
  else
    Xtigervnc "${XTIGERVNC_BASE_ARGS[@]}" >"${XDG_RUNTIME_DIR}/xtigervnc.log" 2>&1 &
    XVNC_PID=$!
    _wait_x11_socket "${XVNC_PID}" || true
  fi
else
  Xvfb "${DISPLAY_NUM}" -screen 0 "${XVFB_RESOLUTION}" -ac +extension GLX +render -noreset >"${XDG_RUNTIME_DIR}/xvfb.log" 2>&1 &
  XVFB_PID=$!
  _wait_x11_socket "${XVFB_PID}" || true
fi

if [ ! -S "/tmp/.X11-unix/X${DISPLAY_INDEX}" ]; then
  echo "ERROR: X11 display socket /tmp/.X11-unix/X${DISPLAY_INDEX} did not appear." >&2
  exit 1
fi

# Only expose DRI3 GPU to Chromium when X11 actually initialized DRI3; Cast VA-API still probes /dev/dri directly.
if [ "${DRI3_ACTIVE}" -eq 1 ]; then
  export BROWSER_RENDER_NODE="${RENDER_NODE}"
  export CHROMIUM_DRI3_ENABLED="1"
else
  export BROWSER_RENDER_NODE=""
  export CHROMIUM_DRI3_ENABLED="0"
fi

# Configure US/RU XKB layouts so Latin and Cyrillic keysyms work consistently
if command -v setxkbmap >/dev/null 2>&1; then
  setxkbmap -display "${DISPLAY_NUM}" -layout us,ru >/dev/null 2>&1 || \
    echo "WARNING: setxkbmap failed on ${DISPLAY_NUM}; continuing with default keymap." >&2
fi

# Lightweight window manager so browser windows maximize cleanly
openbox >"${XDG_RUNTIME_DIR}/openbox.log" 2>&1 &

if [ "${USE_XTIGERVNC}" -eq 0 ]; then
  # Legacy host-mode fallback: loopback-only x11vnc server (proxied over WebSocket by bridge_server.py)
  # Disable x11vnc clipboard/primary writes so Latin-1 ClientCutText cannot overwrite xsel UTF-8.
  x11vnc -display "${DISPLAY_NUM}" -localhost -nopw -forever -shared -rfbport 5900 -wait 10 -defer 10 -xdamage -nosetclipboard -nosetprimary -quiet >"${XDG_RUNTIME_DIR}/x11vnc.log" 2>&1 &
fi

export BROWSER_CDP_URL="http://127.0.0.1:${INTERNAL_CDP_PORT}"
export BROWSER_AUTO_START="${BROWSER_AUTO_START:-1}"

exec "${PYTHON_BIN}" "${SCRIPT_DIR}/bridge_server.py"
