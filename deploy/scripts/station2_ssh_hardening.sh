#!/bin/sh
# Safe POSIX sh (BusyBox ash compatible) SSH hardening helper for Yandex Station 2
# (Dropbear /etc/init.d/S99zdropbear).
# Defaults to --dry-run (creates ZERO temporary files on disk).
# Removes the `-B` (allow blank password) flag ONLY when:
#   1. A non-empty SSH authorized_keys file with a valid public key is verified.
#   2. Both `--apply` AND `--confirm-key-login-tested` are explicitly passed by the owner.
#
# NEVER run automatically against live hardware without owner confirmation and backup!

set -eu

MODE="dry-run"
CONFIRM_KEY_LOGIN="0"
INIT_SCRIPT="${DROPBEAR_INIT_SCRIPT:-/etc/init.d/S99zdropbear}"
EXPLICIT_AUTH_KEYS=""
BACKUP_DIR="${BACKUP_DIR:-/data/backups/ssh-hardening}"

usage() {
  cat <<'EOF'
Usage: station2_ssh_hardening.sh [--dry-run | --apply --confirm-key-login-tested]
                                 [--init-script PATH] [--authorized-keys PATH]

Options:
  --dry-run                   Check prerequisites and print diff without creating temp files or modifying disk (default).
  --apply                     Create backup, remount / rw, patch & validate S99zdropbear, atomically replace, remount ro.
  --confirm-key-login-tested  Required with --apply: confirms key-only SSH login was already verified.
  --init-script PATH          Path to Dropbear init script (default: /etc/init.d/S99zdropbear).
  --authorized-keys PATH      Explicit path to authorized_keys to verify before hardening.
EOF
}

patch_dropbear_stream() {
  # Remove standalone `-B` flag from dropbear launch lines while keeping other flags intact.
  sed -E \
    -e 's/(dropbear[^#]*)[[:space:]]-B([[:space:]]|$)/\1\2/g' \
    -e 's/(ARGS=["'\''][^"'\'']*)[[:space:]]-B([[:space:]]|["'\''])/\1\2/g' \
    -e 's/(ARGS=["'\''])-B[[:space:]]+/\1/g' \
    -e 's/(ARGS=["'\''])-B(["'\''])/\1\2/g' \
    "$1"
}

check_key_file() {
  cand="$1"
  if [ -s "${cand}" ] && grep -Eq '^(ssh-(ed25519|rsa)|ecdsa-sha2-)' "${cand}"; then
    return 0
  fi
  return 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --dry-run) MODE="dry-run" ;;
    --apply) MODE="apply" ;;
    --confirm-key-login-tested) CONFIRM_KEY_LOGIN="1" ;;
    --init-script)
      shift
      if [ "$#" -eq 0 ]; then
        echo "ERROR: --init-script requires a path" >&2
        exit 2
      fi
      INIT_SCRIPT="$1"
      ;;
    --authorized-keys)
      shift
      if [ "$#" -eq 0 ]; then
        echo "ERROR: --authorized-keys requires a path" >&2
        exit 2
      fi
      EXPLICIT_AUTH_KEYS="$1"
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage
      exit 2
      ;;
  esac
  shift
done

echo "[engram-ssh-hardening] Mode: ${MODE}"

# 1. Verify at least one non-empty authorized_keys file with a valid SSH public key exists
FOUND_KEYS=""
if [ -n "${EXPLICIT_AUTH_KEYS}" ]; then
  if check_key_file "${EXPLICIT_AUTH_KEYS}"; then
    FOUND_KEYS="${EXPLICIT_AUTH_KEYS}"
  fi
else
  for cand in "${AUTHORIZED_KEYS_PATH:-/root/.ssh/authorized_keys}" "/data/dropbear/authorized_keys" "/etc/dropbear/authorized_keys"; do
    if check_key_file "${cand}"; then
      FOUND_KEYS="${cand}"
      break
    fi
  done
fi

if [ -z "${FOUND_KEYS}" ]; then
  echo "ERROR: No valid non-empty authorized_keys file found." >&2
  echo "Refusing to disable blank-password login (-B) to prevent SSH lockout." >&2
  exit 1
fi
echo "[OK] Verified SSH public key(s) in: ${FOUND_KEYS}"

# 2. Verify init script exists
if [ ! -f "${INIT_SCRIPT}" ]; then
  echo "ERROR: Dropbear init script not found at ${INIT_SCRIPT}" >&2
  exit 1
fi

# 3. Compare patched stream directly against INIT_SCRIPT with ZERO temporary files on disk
if patch_dropbear_stream "${INIT_SCRIPT}" | cmp -s "${INIT_SCRIPT}" -; then
  echo "[OK] No '-B' flag detected in ${INIT_SCRIPT}. Already hardened."
  exit 0
fi

echo "--- Proposed diff for ${INIT_SCRIPT} ---"
patch_dropbear_stream "${INIT_SCRIPT}" | diff -u "${INIT_SCRIPT}" - || true
echo "----------------------------------------"

if [ "${MODE}" = "dry-run" ]; then
  echo "[DRY-RUN] No temp files created and no changes written."
  echo "Re-run with --apply --confirm-key-login-tested on Station 2 after verifying key-only SSH login."
  exit 0
fi

if [ "${CONFIRM_KEY_LOGIN}" != "1" ]; then
  echo "ERROR: Refusing --apply without --confirm-key-login-tested." >&2
  echo "First verify you can open a NEW SSH session using only your SSH key, then re-run with:" >&2
  echo "  sh station2_ssh_hardening.sh --apply --confirm-key-login-tested" >&2
  exit 2
fi

# 4. Apply with backup, syntax validation (sh -n), atomic mv, and error rollback
TS="$(date +%Y%m%d-%H%M%S)"
mkdir -p "${BACKUP_DIR}"
BACKUP_FILE="${BACKUP_DIR}/S99zdropbear.${TS}.bak"
cp -p "${INIT_SCRIPT}" "${BACKUP_FILE}"
echo "[OK] Backup saved to: ${BACKUP_FILE}"

TMP_PATCHED="${INIT_SCRIPT}.engram.tmp.$$"
REMOUNTED_RW="0"

rollback_and_fail() {
  reason="$1"
  echo "ERROR: ${reason}" >&2
  rm -f "${TMP_PATCHED}" 2>/dev/null || true
  if [ "${REMOUNTED_RW}" = "1" ]; then
    if [ -f "${BACKUP_FILE}" ]; then
      cp -p "${BACKUP_FILE}" "${INIT_SCRIPT}" 2>/dev/null || true
    fi
    sync 2>/dev/null || true
    mount -o remount,ro / 2>/dev/null || true
  fi
  echo "Rollback completed (backup preserved at ${BACKUP_FILE})." >&2
  exit 1
}

if ! mount -o remount,rw /; then
  rollback_and_fail "Failed to remount / read-write."
fi
REMOUNTED_RW="1"

if ! patch_dropbear_stream "${INIT_SCRIPT}" > "${TMP_PATCHED}"; then
  rollback_and_fail "Failed to generate patched init script."
fi

if ! chmod 755 "${TMP_PATCHED}"; then
  rollback_and_fail "Failed to set permissions on patched init script."
fi

if ! sh -n "${TMP_PATCHED}"; then
  rollback_and_fail "Syntax check (sh -n) failed on patched init script."
fi

if ! mv "${TMP_PATCHED}" "${INIT_SCRIPT}"; then
  rollback_and_fail "Atomic replacement (mv) failed."
fi

sync
if ! mount -o remount,ro /; then
  echo "WARNING: Patched ${INIT_SCRIPT} succeeded, but remounting / read-only failed." >&2
  exit 1
fi
REMOUNTED_RW="0"

echo "[OK] Hardened ${INIT_SCRIPT} (removed -B)."
echo "Next: test a NEW SSH key login BEFORE closing your current session."
echo "Rollback command:"
echo "  mount -o remount,rw / && cp -p '${BACKUP_FILE}' '${INIT_SCRIPT}' && sync && mount -o remount,ro /"
