#!/bin/sh
# CamillaDSP + room-calibrator startup & watchdog for Yandex Station 2 (/data/camilladsp/watchdog.sh)
set -u

BASE=/data/camilladsp
BIN=$BASE/camilladsp
CAL_BIN=$BASE/room-calibrator
CFG=$BASE/config.yml
LOG=/tmp/camilladsp.log
CAL_LOG=/tmp/room-calibrator.log
LOCK=/tmp/camilladsp-watchdog.lock
PIDFILE=/tmp/camilladsp.pid
CAL_PIDFILE=/tmp/room-calibrator.pid
KO=/lib/modules/4.9.68/kernel/sound/drivers/snd-aloop.ko

ensure_aloop() {
  if ! grep -q 'Loopback' /proc/asound/cards 2>/dev/null; then
    insmod "$KO" index=1 pcm_substreams=1 >/dev/null 2>&1 || return 1
  fi
  grep -q 'Loopback' /proc/asound/cards 2>/dev/null
}

rotate_log() {
  f=$1
  if [ -f "$f" ] && [ "$(wc -c < "$f" 2>/dev/null || echo 0)" -gt 524288 ]; then
    mv -f "$f" "${f}.1" 2>/dev/null || true
  fi
}

# Single-instance guard
if ! mkdir "$LOCK" 2>/dev/null; then
  if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE" 2>/dev/null)" 2>/dev/null; then
    exit 0
  fi
  if [ -f "$CAL_PIDFILE" ] && kill -0 "$(cat "$CAL_PIDFILE" 2>/dev/null)" 2>/dev/null; then
    exit 0
  fi
  pidof camilladsp >/dev/null 2>&1 && exit 0
  pidof room-calibrator >/dev/null 2>&1 && exit 0
  rmdir "$LOCK" 2>/dev/null || true
  mkdir "$LOCK" 2>/dev/null || exit 0
fi

CAL_SUP_PID=""
cleanup() {
  [ -n "$CAL_SUP_PID" ] && kill "$CAL_SUP_PID" 2>/dev/null || true
  if [ -f "$CAL_PIDFILE" ]; then
    kill "$(cat "$CAL_PIDFILE" 2>/dev/null)" 2>/dev/null || true
    rm -f "$CAL_PIDFILE" 2>/dev/null || true
  fi
  rmdir "$LOCK" 2>/dev/null || true
  rm -f "$PIDFILE" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# Start room-calibrator before ensure_aloop so dynamic LED scripting and /led/stream
# stay available even when snd-aloop.ko / CamillaDSP is disabled.
if [ -x "$CAL_BIN" ]; then
  "$CAL_BIN" sync-config --state-dir "$BASE" >> "$CAL_LOG" 2>&1 || true

  # Supervise room-calibrator serve in background subshell
  (
    while true; do
      [ -x "$CAL_BIN" ] || { sleep 5; continue; }
      rotate_log "$CAL_LOG"
      echo "=== room-calibrator serve start $(date)" >> "$CAL_LOG"
      ALSA_CONFIG_PATH="$BASE/asound.conf" \
      LD_LIBRARY_PATH="/system/vendor/quasar/libs${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" \
        "$CAL_BIN" serve --listen 0.0.0.0:1235 --ws ws://127.0.0.1:1234 --state-dir "$BASE" </dev/null >> "$CAL_LOG" 2>&1 &
      spid=$!
      echo "$spid" > "$CAL_PIDFILE"
      wait "$spid"
      rc=$?
      rm -f "$CAL_PIDFILE"
      echo "=== room-calibrator serve exit rc=$rc $(date)" >> "$CAL_LOG"
      sleep 1
    done
  ) &
  CAL_SUP_PID=$!
fi

aloop_warned=0
while true; do
  [ -x "$BIN" ] && [ -f "$CFG" ] || { sleep 5; continue; }
  if ! ensure_aloop; then
    if [ "$aloop_warned" -eq 0 ]; then
      echo "=== camilladsp watchdog: snd-aloop.ko unavailable; room-calibrator stays up $(date)" >> "$LOG"
      aloop_warned=1
    fi
    sleep 5
    continue
  fi
  aloop_warned=0
  rotate_log "$LOG"
  echo "=== camilladsp start $(date)" >> "$LOG"
  "$BIN" -a 127.0.0.1 -p 1234 -o "$LOG" "$CFG" </dev/null >> "$LOG" 2>&1 &
  cpid=$!
  echo "$cpid" > "$PIDFILE"
  wait "$cpid"
  rc=$?
  rm -f "$PIDFILE"
  echo "=== camilladsp exit rc=$rc $(date)" >> "$LOG"
  sleep 1
done
