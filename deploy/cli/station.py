"""Yandex Station 2 provisioning, diagnostics, CamillaDSP setup, and rollback (`./engram station`)."""

from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from .config_store import HostInfo, REPO_ROOT, load_yaml_file, update_yaml_scalars
from .system import probe_http, probe_tcp

DEFAULT_SSH_USER = "root"
DEFAULT_SSH_PORT = 2222
PULSAR_RELEASES_API = "https://api.github.com/repos/Morvex885/pulsar/releases/latest"

HOOK_START = "# >>> engram-camilladsp"
HOOK_END = "# <<< engram-camilladsp"

BOOT_HOOK_BLOCK = f"""{HOOK_START}
if [ -x /data/camilladsp/watchdog.sh ]; then
  /data/camilladsp/watchdog.sh >/dev/null 2>&1 &
fi
{HOOK_END}
"""

SUPERVISE_HOOK_BLOCK = f"""{HOOK_START}
if [ -f /data/camilladsp/asound.conf ]; then
  export ALSA_CONFIG_PATH=/data/camilladsp/asound.conf
fi
{HOOK_END}
"""

# Minimal POSIX sh + BusyBox ls/awk shim for /usr/bin/stat (Buildroot 2020.02.1 lacks stat applet).
# Supports -L, -c FORMAT, -Lc FORMAT, and specifiers %d, %i, %u, %a, %s.
STAT_SHIM_SCRIPT = r"""#!/bin/sh
# Minimal POSIX stat shim installed by ENGRAM for Pulsar supervise.sh/ctl.sh on Station 2 BusyBox.
set -eu

DEREF=""
FMT=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    -L) DEREF="-L" ;;
    -c)
      shift
      FMT="${1:-}"
      ;;
    -Lc|-cL)
      DEREF="-L"
      shift
      FMT="${1:-}"
      ;;
    -c*)
      FMT="${1#-c}"
      ;;
    -Lc*)
      DEREF="-L"
      FMT="${1#-Lc}"
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "stat: unsupported option: $1" >&2
      exit 1
      ;;
    *)
      break
      ;;
  esac
  shift
done

if [ "$#" -eq 0 ]; then
  echo "stat: missing operand" >&2
  exit 1
fi

for target in "$@"; do
  if [ -n "$DEREF" ]; then
    line="$(/bin/ls -Lnid -- "$target" 2>/dev/null)" || exit 1
  else
    line="$(/bin/ls -nid -- "$target" 2>/dev/null)" || exit 1
  fi
  dev_id="$(df -P "$target" 2>/dev/null | /usr/bin/awk 'NR==2 { s=0; for(i=1;i<=length($1);i++) s=(s*31+index("0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ/_-.:", substr($1,i,1)))%65535; print s }')"
  [ -n "$dev_id" ] || dev_id=0

  /usr/bin/awk -v fmt="${FMT:-%i %a %u %s}" -v dev="$dev_id" '
    function perm_oct(m,   u, g, o, s) {
      u = (substr(m,2,1)=="r"?4:0) + (substr(m,3,1)=="w"?2:0) + ((substr(m,4,1)=="x"||substr(m,4,1)=="s")?1:0)
      g = (substr(m,5,1)=="r"?4:0) + (substr(m,6,1)=="w"?2:0) + ((substr(m,7,1)=="x"||substr(m,7,1)=="s")?1:0)
      o = (substr(m,8,1)=="r"?4:0) + (substr(m,9,1)=="w"?2:0) + ((substr(m,10,1)=="x"||substr(m,10,1)=="t")?1:0)
      s = ((substr(m,4,1)=="s"||substr(m,4,1)=="S")?4:0) + ((substr(m,7,1)=="s"||substr(m,7,1)=="S")?2:0) + ((substr(m,10,1)=="t"||substr(m,10,1)=="T")?1:0)
      if (s > 0) return sprintf("%d%d%d%d", s, u, g, o)
      return sprintf("%d%d%d", u, g, o)
    }
    {
      ino = $1
      mode = perm_oct($2)
      uid = $4
      sz = $6
      out = fmt
      gsub(/%d/, dev, out)
      gsub(/%i/, ino, out)
      gsub(/%u/, uid, out)
      gsub(/%a/, mode, out)
      gsub(/%s/, sz, out)
      print out
    }
  ' <<EOF
$line
EOF
done
"""


@dataclass(frozen=True)
class StationTarget:
    ip: str
    ssh_port: int = DEFAULT_SSH_PORT
    ssh_user: str = DEFAULT_SSH_USER
    esphome_port: int = 6053
    mac: str = ""

    @property
    def host(self) -> str:
        return f"{self.ssh_user}@{self.ip}"


def ssh_base_cmd(target: StationTarget, *, batch: bool = False, timeout: int = 8) -> list[str]:
    cmd = [
        "ssh",
        "-p",
        str(target.ssh_port),
        "-o",
        f"ConnectTimeout={timeout}",
        "-o",
        "StrictHostKeyChecking=accept-new",
    ]
    if batch:
        cmd.extend(["-o", "BatchMode=yes"])
    cmd.append(target.host)
    return cmd


def ssh_run(
    target: StationTarget,
    remote_cmd: str,
    *,
    input_text: str | None = None,
    capture: bool = True,
    check: bool = False,
    timeout: int = 30,
) -> subprocess.CompletedProcess[str]:
    cmd = ssh_base_cmd(target) + [remote_cmd]
    return subprocess.run(
        cmd,
        input=input_text,
        text=True,
        capture_output=capture,
        check=check,
        timeout=timeout,
    )


def _strip_hook_block(content: str) -> str:
    pattern = re.compile(
        rf"\n?{re.escape(HOOK_START)}\n.*?{re.escape(HOOK_END)}\n?",
        re.DOTALL,
    )
    cleaned = pattern.sub("\n", content)
    return re.sub(r"\n{3,}", "\n\n", cleaned).rstrip() + "\n"


def _insert_after_shebang(content: str, block: str) -> str:
    cleaned = _strip_hook_block(content)
    lines = cleaned.splitlines(keepends=True)
    if lines and lines[0].startswith("#!"):
        shebang = lines[0]
        rest = "".join(lines[1:]).lstrip("\n")
        return f"{shebang}\n{block}\n{rest}" if rest else f"{shebang}\n{block}"
    rest = cleaned.lstrip("\n")
    return f"{block}\n{rest}" if rest else block


def patch_pulsar_boot_sh(content: str) -> str:
    """Idempotently inject CamillaDSP watchdog launch into /data/pulsar/boot.sh."""
    return _insert_after_shebang(content, BOOT_HOOK_BLOCK.rstrip() + "\n")


def unpatch_pulsar_boot_sh(content: str) -> str:
    """Remove ENGRAM CamillaDSP hook block from /data/pulsar/boot.sh."""
    return _strip_hook_block(content)


def patch_pulsar_supervise_sh(content: str) -> str:
    """Idempotently export ALSA_CONFIG_PATH=/data/camilladsp/asound.conf in /data/pulsar/supervise.sh."""
    return _insert_after_shebang(content, SUPERVISE_HOOK_BLOCK.rstrip() + "\n")


def unpatch_pulsar_supervise_sh(content: str) -> str:
    """Remove ENGRAM CamillaDSP hook block from /data/pulsar/supervise.sh."""
    return _strip_hook_block(content)


def set_state_conf_key(content: str, key: str, value: str) -> str:
    """Idempotently set `key=value` in /data/pulsar/state.conf."""
    lines = content.splitlines()
    found = False
    out: list[str] = []
    prefix = f"{key}="
    for line in lines:
        if line.strip().startswith(prefix):
            out.append(f"{key}={value}")
            found = True
        else:
            out.append(line)
    if not found:
        out.append(f"{key}={value}")
    return "\n".join(out).rstrip() + "\n"


def select_pulsar_asset(
    assets: list[dict[str, Any]],
    os_name: str,
    arch: str,
) -> tuple[str, str] | None:
    """Pick the matching Pulsar release tarball (name, download_url) for host OS/arch."""
    os_key = "macos" if os_name == "darwin" else "linux"
    arch_norm = arch.lower()
    if arch_norm in {"arm64", "aarch64"}:
        arch_keys = ("arm64", "aarch64")
    elif arch_norm in {"x86_64", "amd64"}:
        arch_keys = ("amd64", "x86_64")
    else:
        arch_keys = (arch_norm,)

    for asset in assets:
        name = str(asset.get("name") or "")
        url = str(asset.get("browser_download_url") or "")
        lower = name.lower()
        if not url or not (lower.endswith(".tar.gz") or lower.endswith(".tgz")):
            continue
        if os_key in lower and any(ak in lower for ak in arch_keys):
            return name, url
    return None


def build_openwrt_wan_block_snippet(mac: str) -> str:
    """Return copy-pasteable OpenWrt UCI commands to isolate Station 2 from WAN."""
    mac_val = mac.strip().upper() if mac.strip() else "<STATION_MAC>"
    return (
        "# Выполните на роутере OpenWrt по SSH (запрет выхода Станции 2 в WAN, LAN остаётся):\n"
        "uci add firewall rule\n"
        "uci set firewall.@rule[-1].name='ENGRAM-Station-Block-WAN'\n"
        "uci set firewall.@rule[-1].src='lan'\n"
        "uci set firewall.@rule[-1].dest='wan'\n"
        "uci set firewall.@rule[-1].proto='all'\n"
        f"uci set firewall.@rule[-1].src_mac='{mac_val}'\n"
        "uci set firewall.@rule[-1].target='REJECT'\n"
        "uci commit firewall && /etc/init.d/firewall reload\n"
    )


def _prompt_bool(question: str, default: bool) -> bool:
    hint = "Y/n" if default else "y/N"
    while True:
        raw = input(f"{question} [{hint}]: ").strip().lower()
        if not raw:
            return default
        if raw in {"y", "yes", "д", "да"}:
            return True
        if raw in {"n", "no", "н", "нет"}:
            return False
        print("Ответьте y или n.")


def resolve_station_target(
    config_path: Path,
    *,
    cli_ip: str | None = None,
    cli_ssh_port: int | None = None,
    cli_ssh_user: str | None = None,
    interactive: bool = True,
) -> StationTarget:
    yaml_data: dict[str, Any] = {}
    if config_path.is_file():
        yaml_data = load_yaml_file(config_path)

    station_cfg = yaml_data.get("station", {}) if isinstance(yaml_data, dict) else {}
    ip = (cli_ip or str(station_cfg.get("ip") or "")).strip()
    if "x.x" in ip:
        ip = ""
    esphome_port = int(station_cfg.get("esphome_port") or 6053)
    mac = str(station_cfg.get("mac") or "").strip()
    if mac.upper() == "AA:BB:CC:DD:EE:FF":
        mac = ""
    ssh_port = cli_ssh_port or DEFAULT_SSH_PORT
    ssh_user = cli_ssh_user or DEFAULT_SSH_USER

    if not ip:
        if not interactive:
            raise ValueError("Station IP is not configured. Pass --ip <IP> or set station.ip in engram.yaml.")
        while not ip:
            ip = input("Введите LAN IP или домен Яндекс Станции 2 (например 192.168.1.42 или station2.lan): ").strip()

    if interactive and cli_ssh_port is None:
        raw_port = input(f"SSH-порт Станции 2 [{ssh_port}]: ").strip()
        if raw_port.isdigit():
            ssh_port = int(raw_port)

    return StationTarget(
        ip=ip,
        ssh_port=ssh_port,
        ssh_user=ssh_user,
        esphome_port=esphome_port,
        mac=mac,
    )


def probe_station_state(target: StationTarget) -> dict[str, str]:
    """Run a single read-only SSH probe on Station 2 and return key=value diagnostics."""
    probe_script = r"""
echo "SSH=ok"
echo "FIRMWARE=$(cat /system/vendor/quasar/version_full 2>/dev/null | tr '\n' ' ' || echo unknown)"
MAC="$(cat /sys/class/net/wlan0/address 2>/dev/null || cat /sys/class/net/eth0/address 2>/dev/null || true)"
echo "MAC=${MAC}"
MEM_FREE="$(awk '/MemAvailable:/ {printf "%dMB", $2/1024}' /proc/meminfo 2>/dev/null || true)"
echo "MEM_FREE=${MEM_FREE:-unknown}"
DATA_FREE="$(df -h /data 2>/dev/null | awk 'NR==2 {print $4}' || true)"
echo "DATA_FREE=${DATA_FREE:-unknown}"
if [ -f /data/opt/yandex-noupdate.sh ]; then
  OTA="$(sh /data/opt/yandex-noupdate.sh status 2>&1 | tr '\n' ';' | sed 's/;*$//')"
  echo "OTA_GUARD=${OTA:-present}"
else
  echo "OTA_GUARD=missing"
fi
if stat -Lc '%d:%i' / >/dev/null 2>&1; then
  echo "STAT_SHIM=ok"
else
  echo "STAT_SHIM=missing"
fi
pidof maind >/dev/null 2>&1 && echo "MAIND=running" || echo "MAIND=stopped"
[ -x /data/pulsar/pulsar ] && echo "PULSAR_BIN=present" || echo "PULSAR_BIN=missing"
pidof pulsar >/dev/null 2>&1 && echo "PULSAR_PROC=running" || echo "PULSAR_PROC=stopped"
AUTO_UPD="$(grep -E '^auto_update=' /data/pulsar/state.conf 2>/dev/null | tail -n1 | cut -d= -f2 || true)"
echo "PULSAR_AUTO_UPDATE=${AUTO_UPD:-unset}"
grep -q 'Loopback' /proc/asound/cards 2>/dev/null && echo "SND_ALOOP=loaded" || echo "SND_ALOOP=not_loaded"
[ -x /data/camilladsp/camilladsp ] && echo "CAMILLA_BIN=present" || echo "CAMILLA_BIN=missing"
pidof camilladsp >/dev/null 2>&1 && echo "CAMILLA_PROC=running" || echo "CAMILLA_PROC=stopped"
[ -x /data/camilladsp/room-calibrator ] && echo "CALIBRATOR_BIN=present" || echo "CALIBRATOR_BIN=missing"
pidof room-calibrator >/dev/null 2>&1 && echo "CALIBRATOR_PROC=running" || echo "CALIBRATOR_PROC=stopped"
grep -q 'engram-camilladsp' /data/pulsar/boot.sh 2>/dev/null && echo "HOOK_BOOT=installed" || echo "HOOK_BOOT=missing"
grep -q 'engram-camilladsp' /data/pulsar/supervise.sh 2>/dev/null && echo "HOOK_SUPERVISE=installed" || echo "HOOK_SUPERVISE=missing"
if [ -f /etc/init.d/S99zdropbear ]; then
  if grep -Eq 'dropbear[^#]*[[:space:]]-B([[:space:]]|$)|ARGS=["'\''][^"'\'']*-B' /etc/init.d/S99zdropbear; then
    echo "DROPBEAR_SSH=blank_password_enabled"
  else
    echo "DROPBEAR_SSH=hardened"
  fi
else
  echo "DROPBEAR_SSH=unknown"
fi
"""
    res = ssh_run(target, probe_script, capture=True, check=False, timeout=20)
    if res.returncode != 0:
        raise RuntimeError(
            f"SSH-подключение к {target.host}:{target.ssh_port} не удалось:\n{(res.stderr or res.stdout).strip()}"
        )
    info: dict[str, str] = {}
    for line in res.stdout.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            info[k.strip()] = v.strip()
    return info


def backup_station_files(target: StationTarget, backup_dir: Path | None = None) -> list[Path]:
    """Pull key stock & Pulsar files from Station 2 to local backups/station2/ (gitignored)."""
    dest = backup_dir or (REPO_ROOT / "backups" / "station2")
    dest.mkdir(parents=True, exist_ok=True)

    remote_files = [
        ("/system/vendor/quasar/device_ota_update.sh", "device_ota_update.sh.orig"),
        ("/system/vendor/quasar/launch.json", "launch.json.orig"),
        ("/system/vendor/quasar/ota_script.pub", "ota_script.pub.orig"),
        ("/etc/asound.conf", "etc_asound.conf.orig"),
        ("/etc/init.d/S99zdropbear", "S99zdropbear.orig"),
        ("/data/pulsar/boot.sh", "pulsar_boot.sh.bak"),
        ("/data/pulsar/supervise.sh", "pulsar_supervise.sh.bak"),
    ]
    saved: list[Path] = []
    for remote_path, local_name in remote_files:
        local_path = dest / local_name
        if local_path.is_file() and local_name.endswith(".orig"):
            # Never overwrite an existing .orig stock backup
            continue
        res = ssh_run(
            target,
            f"if [ -f {shlex.quote(remote_path)} ]; then cat {shlex.quote(remote_path)}; else exit 42; fi",
            capture=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout:
            local_path.write_text(res.stdout, encoding="utf-8")
            saved.append(local_path)
    return saved


def install_stat_shim(target: StationTarget) -> None:
    """Install minimal POSIX /usr/bin/stat shim on Station 2 with syntax validation and ro remount."""
    remote_script = r"""
set -eu
mount -o remount,rw /
cleanup() {
  sync 2>/dev/null || true
  mount -o remount,ro / 2>/dev/null || true
}
trap cleanup EXIT
cat > /usr/bin/stat.engram.tmp
chmod 755 /usr/bin/stat.engram.tmp
sh -n /usr/bin/stat.engram.tmp
mv /usr/bin/stat.engram.tmp /usr/bin/stat
/usr/bin/stat -Lc '%d:%i' / >/dev/null
"""
    res = ssh_run(target, remote_script, input_text=STAT_SHIM_SCRIPT, capture=True, check=False, timeout=25)
    if res.returncode != 0:
        raise RuntimeError(f"Не удалось установить /usr/bin/stat:\n{(res.stderr or res.stdout).strip()}")
    print("[OK] Установлен /usr/bin/stat (проверено `stat -Lc '%d:%i' /`).")
    print("     Откат: ssh -p {port} {host} 'mount -o remount,rw / && rm -f /usr/bin/stat && sync && mount -o remount,ro /'".format(
        port=target.ssh_port, host=target.host
    ))


def remove_stat_shim(target: StationTarget) -> None:
    remote_script = r"""
set -eu
if [ ! -f /usr/bin/stat ]; then
  echo "already_removed"
  exit 0
fi
mount -o remount,rw /
trap 'sync 2>/dev/null || true; mount -o remount,ro / 2>/dev/null || true' EXIT
rm -f /usr/bin/stat
"""
    res = ssh_run(target, remote_script, capture=True, check=False, timeout=25)
    if res.returncode != 0:
        raise RuntimeError(f"Не удалось удалить /usr/bin/stat:\n{(res.stderr or res.stdout).strip()}")
    print("[OK] Удалён /usr/bin/stat (раздел / возвращён в ro).")


def _download_latest_pulsar_installer(host: HostInfo, tmp_dir: Path) -> Path:
    req = urllib.request.Request(
        PULSAR_RELEASES_API,
        headers={"Accept": "application/vnd.github+json", "User-Agent": "engram-cli"},
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            release = json.loads(resp.read().decode("utf-8"))
    except urllib.error.URLError as exc:
        raise RuntimeError(
            f"Не удалось получить список релизов Pulsar ({PULSAR_RELEASES_API}): {exc}\n"
            "Можно скачать релиз вручную и передать `--pulsar-installer /path/to/pulsar-install`."
        ) from exc

    tag = release.get("tag_name", "latest")
    assets = release.get("assets") or []
    picked = select_pulsar_asset(assets, host.os_name, host.arch)
    if not picked:
        names = ", ".join(str(a.get("name")) for a in assets)
        raise RuntimeError(
            f"Не найден архив Pulsar {tag} для {host.os_name}/{host.arch}. Доступные ассеты: {names}"
        )

    asset_name, download_url = picked
    archive_path = tmp_dir / asset_name
    print(f"[pulsar] Скачиваю {tag} ({asset_name})...")
    urllib.request.urlretrieve(download_url, archive_path)

    with tarfile.open(archive_path, "r:gz") as tf:
        tf.extractall(tmp_dir)

    for candidate in tmp_dir.rglob("pulsar-install"):
        if candidate.is_file():
            candidate.chmod(0o755)
            return candidate
    raise RuntimeError(f"В архиве {asset_name} не найден исполняемый файл `pulsar-install`.")


def install_pulsar_on_station(
    target: StationTarget,
    host: HostInfo,
    *,
    pulsar_installer: str | None = None,
) -> None:
    """Download (if needed) and run `pulsar-install` against Station 2, then set auto_update=0."""
    with tempfile.TemporaryDirectory(prefix="engram-pulsar-") as td:
        if pulsar_installer:
            installer = Path(pulsar_installer).expanduser().resolve()
            if not installer.is_file():
                raise FileNotFoundError(f"Указанный pulsar-install не найден: {installer}")
        else:
            installer = _download_latest_pulsar_installer(host, Path(td))

        print(f"[pulsar] Запускаю установку на Станцию {target.ip}...")
        res = subprocess.run([str(installer), target.ip], cwd=str(installer.parent), check=False)
        if res.returncode != 0:
            raise RuntimeError(f"pulsar-install завершился с кодом {res.returncode}.")

    # Ensure auto_update=0 in /data/pulsar/state.conf (Station must stay strictly offline/LAN-only)
    read_res = ssh_run(
        target,
        "cat /data/pulsar/state.conf 2>/dev/null || true",
        capture=True,
        check=False,
    )
    updated_conf = set_state_conf_key(read_res.stdout or "", "auto_update", "0")
    write_res = ssh_run(
        target,
        "mkdir -p /data/pulsar && cat > /data/pulsar/state.conf.tmp && mv /data/pulsar/state.conf.tmp /data/pulsar/state.conf",
        input_text=updated_conf,
        capture=True,
        check=False,
    )
    if write_res.returncode != 0:
        print(f"[WARN] Не удалось записать auto_update=0 в /data/pulsar/state.conf: {write_res.stderr}")
    else:
        print("[OK] Pulsar установлен, в /data/pulsar/state.conf зафиксировано auto_update=0.")


def _remote_patch_script(
    target: StationTarget,
    remote_path: str,
    backup_name: str,
    transform: Any,
) -> bool:
    """Fetch remote shell script, backup on Station, apply pure Python transform, validate with sh -n, atomically replace."""
    read_res = ssh_run(
        target,
        f"if [ -f {shlex.quote(remote_path)} ]; then cat {shlex.quote(remote_path)}; else exit 42; fi",
        capture=True,
        check=False,
    )
    if read_res.returncode == 42:
        print(f"[WARN] Файл {remote_path} не найден на Станции — шаг пропущен.")
        return False
    if read_res.returncode != 0:
        raise RuntimeError(f"Не удалось прочитать {remote_path}: {read_res.stderr}")

    original = read_res.stdout
    patched = transform(original)
    if patched == original:
        print(f"[OK] {remote_path} уже в актуальном состоянии.")
        return False

    remote_apply = f"""
set -eu
mkdir -p /data/camilladsp/backups
TS="$(date +%Y%m%d-%H%M%S)"
cp -p {shlex.quote(remote_path)} "/data/camilladsp/backups/{backup_name}.${{TS}}.bak"
TMP="{remote_path}.engram.tmp.$$"
cat > "$TMP"
chmod 755 "$TMP"
sh -n "$TMP"
mv "$TMP" {shlex.quote(remote_path)}
"""
    apply_res = ssh_run(target, remote_apply, input_text=patched, capture=True, check=False)
    if apply_res.returncode != 0:
        raise RuntimeError(f"Не удалось обновить {remote_path}:\n{(apply_res.stderr or apply_res.stdout).strip()}")
    print(f"[OK] Обновлён {remote_path} (бэкап сохранён в /data/camilladsp/backups/{backup_name}.*.bak).")
    return True


def install_camilladsp_on_station(
    target: StationTarget,
    *,
    bin_dir: Path = Path("/tmp/engram_camilladsp_out"),
    rebuild: bool = False,
    force_config: bool = False,
) -> None:
    """Build (if needed), deploy CamillaDSP + room-calibrator, hook into Pulsar, and restart."""
    camilla_dir = REPO_ROOT / "deploy" / "camilladsp"
    camilla_bin = bin_dir / "camilladsp"
    calibrator_bin = bin_dir / "room-calibrator"

    if rebuild or not (camilla_bin.is_file() and calibrator_bin.is_file()):
        if not shutil.which("docker"):
            raise RuntimeError("Для кросс-компиляции CamillaDSP / room-calibrator (armhf) нужен Docker.")
        if rebuild or not camilla_bin.is_file():
            print("[camilladsp] Кросс-компиляция camilladsp (armhf) через Docker...")
            subprocess.run(["bash", str(camilla_dir / "build.sh"), str(bin_dir)], check=True)
        if rebuild or not calibrator_bin.is_file():
            print("[camilladsp] Кросс-компиляция room-calibrator (armhf) через Docker...")
            subprocess.run(["bash", str(camilla_dir / "build-calibrator.sh"), str(bin_dir)], check=True)

    print(f"[camilladsp] Деплой бинарей и конфигов на {target.host}:{target.ssh_port} (/data/camilladsp)...")
    env = os.environ.copy()
    env["STATION_HOST"] = target.host
    env["STATION_PORT"] = str(target.ssh_port)
    env["BIN_DIR"] = str(bin_dir)
    subprocess.run(["bash", str(camilla_dir / "deploy-station.sh")], env=env, check=True)

    # Deploy default config.yml only if missing (or when --force-config is requested)
    cfg_text = (camilla_dir / "config.yml").read_text(encoding="utf-8")
    cfg_check = "true" if force_config else "[ ! -f /data/camilladsp/config.yml ]"
    ssh_run(
        target,
        f"if {cfg_check}; then cat > /data/camilladsp/config.yml; fi",
        input_text=cfg_text,
        capture=True,
        check=True,
    )

    _remote_patch_script(target, "/data/pulsar/boot.sh", "boot.sh", patch_pulsar_boot_sh)
    _remote_patch_script(target, "/data/pulsar/supervise.sh", "supervise.sh", patch_pulsar_supervise_sh)

    print("[camilladsp] Запускаю watchdog и перезапускаю Pulsar...")
    restart_script = r"""
set -eu
if [ -x /data/camilladsp/watchdog.sh ]; then
  /data/camilladsp/watchdog.sh >/dev/null 2>&1 &
  sleep 2
fi
if [ -x /data/pulsar/ctl.sh ]; then
  /data/pulsar/ctl.sh restart >/dev/null 2>&1 || true
fi
"""
    ssh_run(target, restart_script, capture=True, check=False, timeout=30)
    print("[OK] CamillaDSP и room-calibrator установлены и подключены к Pulsar.")
    print("     Откат: `./engram station rollback --camilladsp`")


def run_ssh_hardening(target: StationTarget, *, apply: bool = False, confirm_tested: bool = False) -> int:
    """Run deploy/scripts/station2_ssh_hardening.sh on Station 2 over SSH."""
    script_path = REPO_ROOT / "deploy" / "scripts" / "station2_ssh_hardening.sh"
    script_text = script_path.read_text(encoding="utf-8")

    args = ["--apply", "--confirm-key-login-tested"] if (apply and confirm_tested) else ["--dry-run"]
    remote_cmd = "sh -s -- " + " ".join(shlex.quote(a) for a in args)
    res = ssh_run(target, remote_cmd, input_text=script_text, capture=False, check=False, timeout=30)
    return res.returncode


def rollback_camilladsp(target: StationTarget) -> None:
    """Stop CamillaDSP/room-calibrator, remove Pulsar hooks, and restart Pulsar."""
    stop_script = r"""
for pf in /tmp/camilladsp.pid /tmp/room-calibrator.pid; do
  [ -f "$pf" ] && kill "$(cat "$pf" 2>/dev/null)" 2>/dev/null || true
  rm -f "$pf"
done
killall watchdog.sh camilladsp room-calibrator 2>/dev/null || true
rmdir /tmp/camilladsp-watchdog.lock 2>/dev/null || true
"""
    ssh_run(target, stop_script, capture=True, check=False)
    _remote_patch_script(target, "/data/pulsar/boot.sh", "boot.sh.pre-rollback", unpatch_pulsar_boot_sh)
    _remote_patch_script(target, "/data/pulsar/supervise.sh", "supervise.sh.pre-rollback", unpatch_pulsar_supervise_sh)
    ssh_run(target, "[ -x /data/pulsar/ctl.sh ] && /data/pulsar/ctl.sh restart || true", capture=True, check=False)
    print("[OK] Хуки CamillaDSP удалены из Pulsar, процессы остановлены, Pulsar перезапущен.")
    print("     Файлы и бэкапы в /data/camilladsp сохранены (можно удалить вручную при желании).")


def rollback_pulsar(target: StationTarget, *, remove_stat: bool = False, reboot: bool = False) -> None:
    """Disable Pulsar and restore stock firmware boot (preserves yandex-noupdate.sh, SSH, root)."""
    rollback_camilladsp(target)
    remote_script = r"""
set -eu
if [ -x /data/pulsar/ctl.sh ]; then
  /data/pulsar/ctl.sh disable || true
fi
mount -o remount,rw /
trap 'sync 2>/dev/null || true; mount -o remount,ro / 2>/dev/null || true' EXIT
rm -f /etc/init.d/S99zpulsar
"""
    res = ssh_run(target, remote_script, capture=True, check=False, timeout=25)
    if res.returncode != 0:
        raise RuntimeError(f"Ошибка при удалении S99zpulsar:\n{(res.stderr or res.stdout).strip()}")

    ssh_run(target, "rm -rf /data/pulsar", capture=True, check=False, timeout=20)
    if remove_stat:
        remove_stat_shim(target)

    print("[OK] Pulsar отключён и удалён (защита OTA yandex-noupdate.sh, SSH и root сохранены).")
    if reboot:
        print("Отправляю команду reboot на Станцию 2...")
        ssh_run(target, "reboot", capture=True, check=False, timeout=10)
    else:
        print("Выполните перезагрузку Станции (`ssh -p {port} {host} reboot`), чтобы вернуться на стоковую прошивку.".format(
            port=target.ssh_port, host=target.host
        ))


def cmd_station_status(args: Any, config_path: Path) -> int:
    target = resolve_station_target(
        config_path,
        cli_ip=args.ip,
        cli_ssh_port=args.ssh_port,
        cli_ssh_user=args.ssh_user,
        interactive=False,
    )
    print(f"Проверка Яндекс Станции 2 ({target.host}:{target.ssh_port})...")
    info = probe_station_state(target)

    esphome_ok = probe_tcp(target.ip, target.esphome_port, timeout=1.5)
    sendspin_ok = probe_tcp(target.ip, 8928, timeout=1.5)
    calibrator_http = probe_http(f"http://{target.ip}:1235/healthz", timeout=1.5) or probe_tcp(target.ip, 1235, timeout=1.5)

    rows = [
        ("SSH", info.get("SSH", "?")),
        ("Firmware", info.get("FIRMWARE", "unknown")),
        ("MAC", info.get("MAC") or target.mac or "unknown"),
        ("RAM free / /data free", f"{info.get('MEM_FREE', '?')} / {info.get('DATA_FREE', '?')}"),
        ("OTA guard (yandex-noupdate)", info.get("OTA_GUARD", "missing")),
        ("/usr/bin/stat shim", info.get("STAT_SHIM", "missing")),
        ("Stock maind", info.get("MAIND", "?")),
        ("Pulsar binary / proc", f"{info.get('PULSAR_BIN', '?')} / {info.get('PULSAR_PROC', '?')}"),
        ("Pulsar auto_update", info.get("PULSAR_AUTO_UPDATE", "unset")),
        ("Kernel snd-aloop", info.get("SND_ALOOP", "?")),
        ("CamillaDSP binary / proc", f"{info.get('CAMILLA_BIN', '?')} / {info.get('CAMILLA_PROC', '?')}"),
        ("room-calibrator bin / proc", f"{info.get('CALIBRATOR_BIN', '?')} / {info.get('CALIBRATOR_PROC', '?')}"),
        ("Pulsar hooks (boot/supervise)", f"{info.get('HOOK_BOOT', '?')} / {info.get('HOOK_SUPERVISE', '?')}"),
        ("Dropbear SSH (-B check)", info.get("DROPBEAR_SSH", "unknown")),
        (f"LAN ESPHome (:{target.esphome_port})", "reachable" if esphome_ok else "unreachable"),
        ("LAN Sendspin (:8928)", "reachable" if sendspin_ok else "unreachable"),
        ("LAN room-calibrator (:1235)", "reachable" if calibrator_http else "unreachable"),
    ]
    print("\n--- Yandex Station 2 Status ---")
    for label, val in rows:
        print(f"  {label:<30} {val}")
    print("-------------------------------")
    return 0


def cmd_station_setup(args: Any, config_path: Path) -> int:
    host = HostInfo.detect()
    target = resolve_station_target(
        config_path,
        cli_ip=args.ip,
        cli_ssh_port=args.ssh_port,
        cli_ssh_user=args.ssh_user,
        interactive=True,
    )

    print(f"\n=== Подготовка Яндекс Станции 2 ({target.host}:{target.ssh_port}) ===")
    info = probe_station_state(target)
    detected_mac = info.get("MAC") or target.mac
    print(f"  Прошивка:  {info.get('FIRMWARE', 'unknown')}")
    print(f"  MAC:       {detected_mac or 'не определён'}")
    print(f"  Память:    RAM free {info.get('MEM_FREE', '?')}, /data free {info.get('DATA_FREE', '?')}")
    print(f"  OTA guard: {info.get('OTA_GUARD', 'missing')}")

    if info.get("OTA_GUARD") == "missing":
        print("\n[WARN] На Станции не найден /data/opt/yandex-noupdate.sh!")
        print("       Рекомендуется сначала включить защиту от OTA и заблокировать WAN на роутере.")
        if not _prompt_bool("Продолжить настройку Станции несмотря на отсутствие yandex-noupdate.sh?", default=False):
            return 1

    # Save detected station.ip / station.mac into engram.yaml if present
    if config_path.is_file():
        updates: dict[tuple[str, ...], Any] = {("station", "ip"): target.ip}
        if detected_mac:
            updates[("station", "mac")] = detected_mac.upper()
        if _prompt_bool(f"Сохранить station.ip ({target.ip}) и MAC в {config_path.name}?", default=True):
            update_yaml_scalars(config_path, updates)

    # Step 1: Backup stock & current files locally
    print("\n[Шаг 1/6] Бэкап файлов Станции в backups/station2/ (игнорируется Git)...")
    saved = backup_station_files(target)
    if saved:
        print(f"  Сохранено файлов: {len(saved)} ({', '.join(p.name for p in saved)})")
    else:
        print("  Существующие .orig бэкапы уже на месте.")

    # Step 2: /usr/bin/stat shim
    print("\n[Шаг 2/6] Проверка POSIX-шима /usr/bin/stat (нужен для Pulsar на BusyBox)...")
    if info.get("STAT_SHIM") == "ok":
        print("  [OK] `stat -Lc '%d:%i' /` уже работает.")
    else:
        print("  В BusyBox Станции 2 отсутствует апплет `stat`, без него `supervise.sh` Pulsar падает при старте.")
        print("  Будет выполнено: remount / rw -> запись /usr/bin/stat -> проверка -> remount / ro.")
        if _prompt_bool("Установить /usr/bin/stat на Станцию 2?", default=True):
            install_stat_shim(target)
        else:
            print("  Пропущено. Установка Pulsar может не стартовать без /usr/bin/stat.")

    # Step 3: Pulsar
    if not args.skip_pulsar:
        print("\n[Шаг 3/6] Установка Pulsar (отключает maind/Алису, поднимает локальный ESPHome + Sendspin)...")
        already = info.get("PULSAR_BIN") == "present"
        prompt_msg = (
            "Pulsar уже установлен (/data/pulsar/pulsar). Переустановить / обновить его?"
            if already
            else "Скачать и установить последнюю версию Pulsar на Станцию 2?"
        )
        if _prompt_bool(prompt_msg, default=not already):
            install_pulsar_on_station(target, host, pulsar_installer=args.pulsar_installer)
        else:
            # Still ensure auto_update=0 if Pulsar is present
            if already and info.get("PULSAR_AUTO_UPDATE") != "0":
                if _prompt_bool("Зафиксировать `auto_update=0` в /data/pulsar/state.conf?", default=True):
                    read_res = ssh_run(target, "cat /data/pulsar/state.conf 2>/dev/null || true", capture=True)
                    updated = set_state_conf_key(read_res.stdout or "", "auto_update", "0")
                    ssh_run(
                        target,
                        "cat > /data/pulsar/state.conf.tmp && mv /data/pulsar/state.conf.tmp /data/pulsar/state.conf",
                        input_text=updated,
                        capture=True,
                        check=True,
                    )
                    print("  [OK] Записано auto_update=0.")

    # Step 4: CamillaDSP + room-calibrator
    if not args.skip_camilladsp:
        print("\n[Шаг 4/6] Установка CamillaDSP + room-calibrator (выравнивание громкости и рум-коррекция)...")
        print("  Ставится в /data/camilladsp (не трогает /etc/asound.conf и /system), патчит boot.sh и supervise.sh с бэкапом.")
        already_dsp = info.get("CAMILLA_BIN") == "present" and info.get("CALIBRATOR_BIN") == "present"
        if _prompt_bool(
            "Обновить/переустановить CamillaDSP + room-calibrator?" if already_dsp else "Собрать и установить CamillaDSP + room-calibrator?",
            default=not already_dsp,
        ):
            install_camilladsp_on_station(target, bin_dir=Path(args.bin_dir), rebuild=args.rebuild)

    # Step 5: SSH Hardening
    if not args.skip_ssh_hardening:
        print("\n[Шаг 5/6] Проверка безопасности SSH (Dropbear -B / вход без пароля)...")
        if info.get("DROPBEAR_SSH") == "hardened":
            print("  [OK] Dropbear уже защищён (флаг -B отсутствует).")
        else:
            rc = run_ssh_hardening(target, apply=False)
            if rc == 0 and _prompt_bool(
                "Убрать флаг -B (запретить пустой пароль SSH)? Убедитесь, что вход по SSH-ключу уже проверен!",
                default=False,
            ):
                if _prompt_bool("Подтверждаете, что вход по SSH-ключу на Станцию 2 уже протестирован?", default=False):
                    run_ssh_hardening(target, apply=True, confirm_tested=True)

    # Step 6: OpenWrt WAN isolation reminder
    print("\n[Шаг 6/6] Сетевая изоляция Станции 2 (WAN -> REJECT на роутере OpenWrt):")
    print(build_openwrt_wan_block_snippet(detected_mac))

    print("Финальная проверка состояния Станции:")
    return cmd_station_status(args, config_path)


def cmd_station_camilladsp(args: Any, config_path: Path) -> int:
    target = resolve_station_target(
        config_path,
        cli_ip=args.ip,
        cli_ssh_port=args.ssh_port,
        cli_ssh_user=args.ssh_user,
        interactive=True,
    )
    backup_station_files(target)
    install_camilladsp_on_station(
        target,
        bin_dir=Path(args.bin_dir),
        rebuild=args.rebuild,
        force_config=args.force_config,
    )
    if config_path.is_file():
        from .config_store import update_yaml_scalars
        update_yaml_scalars(config_path, {("station", "room_correction", "url"): f"http://{target.ip}:1235"})
        print(f"[camilladsp] Updated station.room_correction.url -> http://{target.ip}:1235 in {config_path}")
    return 0


def cmd_station_harden_ssh(args: Any, config_path: Path) -> int:
    target = resolve_station_target(
        config_path,
        cli_ip=args.ip,
        cli_ssh_port=args.ssh_port,
        cli_ssh_user=args.ssh_user,
        interactive=True,
    )
    return run_ssh_hardening(
        target,
        apply=args.apply,
        confirm_tested=args.confirm_key_login_tested,
    )


def cmd_station_rollback(args: Any, config_path: Path) -> int:
    target = resolve_station_target(
        config_path,
        cli_ip=args.ip,
        cli_ssh_port=args.ssh_port,
        cli_ssh_user=args.ssh_user,
        interactive=True,
    )
    if not (args.camilladsp or args.pulsar or args.stat_shim):
        print("Укажите цель отката: --camilladsp, --pulsar или --stat-shim.", file=sys.stderr)
        return 2

    if args.pulsar:
        print(f"ВНИМАНИЕ: будет отключён и удалён Pulsar на {target.host}:{target.ssh_port} (Станция вернётся к стоковому maind).")
        if not args.yes and not _prompt_bool("Продолжить полный откат Pulsar?", default=False):
            return 1
        rollback_pulsar(target, remove_stat=args.stat_shim, reboot=args.reboot)
        return 0

    if args.camilladsp:
        if not args.yes and not _prompt_bool("Откатить CamillaDSP и убрать хуки из Pulsar?", default=True):
            return 1
        rollback_camilladsp(target)

    if args.stat_shim:
        if not args.yes and not _prompt_bool("Удалить /usr/bin/stat со Станции 2?", default=False):
            return 1
        remove_stat_shim(target)
    return 0
