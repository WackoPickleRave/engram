import asyncio
import os
import shutil
import socket
import struct
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from aiohttp.test_utils import AioHTTPTestCase

import bridge_server


def _find_free_display(start: int = 150, end: int = 199) -> int:
    for num in range(start, end + 1):
        if not os.path.exists(f"/tmp/.X11-unix/X{num}") and not os.path.exists(f"/tmp/.X{num}-lock"):
            return num
    raise RuntimeError("No free X11 display number available")


def _find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("RFB socket closed unexpectedly")
        buf.extend(chunk)
    return bytes(buf)


def _send_rfb_client_cut_text(port: int, text: str) -> None:
    """Connect via RFB 3.8 (no auth) and send a Latin-1 ClientCutText message."""
    payload = text.encode("latin-1", errors="replace")
    with socket.create_connection(("127.0.0.1", port), timeout=5.0) as sock:
        sock.settimeout(5.0)
        version = _recv_exact(sock, 12)
        if not version.startswith(b"RFB "):
            raise RuntimeError(f"Unexpected RFB banner: {version!r}")
        sock.sendall(b"RFB 003.008\n")
        num_types = _recv_exact(sock, 1)[0]
        sec_types = _recv_exact(sock, num_types)
        if 1 not in sec_types:
            raise RuntimeError(f"RFB None auth not offered: {list(sec_types)}")
        sock.sendall(b"\x01")
        sec_result = struct.unpack("!I", _recv_exact(sock, 4))[0]
        if sec_result != 0:
            raise RuntimeError(f"RFB security handshake failed: {sec_result}")
        sock.sendall(b"\x01")  # ClientInit shared=1
        server_init = _recv_exact(sock, 24)
        name_len = struct.unpack("!I", server_init[20:24])[0]
        _recv_exact(sock, name_len)
        # ClientCutText: msg-type=6, 3 bytes padding, uint32 length, Latin-1 text
        sock.sendall(struct.pack("!B3xI", 6, len(payload)) + payload)
        time.sleep(0.2)


class BrowserClipboardTests(AioHTTPTestCase):
    async def get_application(self):
        self._prev_cdp_proxy = os.environ.get("BROWSER_CDP_PROXY_ENABLED")
        self._prev_xsel_bin = os.environ.get("XSEL_BIN")
        self._prev_token = os.environ.get("ENGRAM_ADMIN_TOKEN")
        self._prev_display = os.environ.get("DISPLAY")
        os.environ["BROWSER_CDP_PROXY_ENABLED"] = "0"
        os.environ["DISPLAY"] = ":99"

        self.tmpdir = tempfile.TemporaryDirectory()
        self.root = Path(self.tmpdir.name)
        self.clip_file = self.root / "clip.bin"
        self.xsel_stub = self.root / "xsel_stub.py"
        self.xsel_stub.write_text(
            f"""#!/usr/bin/env python3
import os
import sys
import time
from pathlib import Path

clip = Path({repr(str(self.clip_file))})
mode = os.environ.get("XSEL_TEST_MODE", "ok")
if mode == "display_error":
    sys.stderr.write("xsel: Can't open display: :99\\n")
    sys.exit(1)
if mode == "hang":
    time.sleep(10)
    sys.exit(0)
if mode == "empty_owner_err":
    sys.exit(1)

args = sys.argv[1:]
if "-o" in args:
    if clip.exists():
        sys.stdout.buffer.write(clip.read_bytes())
    sys.exit(0)
if "-c" in args:
    if clip.exists():
        clip.unlink()
    sys.exit(0)
if "-i" in args:
    data = sys.stdin.buffer.read()
    clip.write_bytes(data)
    sys.exit(0)
sys.exit(2)
""",
            encoding="utf-8",
        )
        self.xsel_stub.chmod(0o755)
        os.environ["XSEL_BIN"] = str(self.xsel_stub)

        self.mgr = bridge_server.BrowserSessionManager(
            profiles_dir=self.root / "profiles",
            engine_binaries={"chromium": None, "brave": None, "chrome": None},
            auto_start_browser=False,
        )
        return bridge_server.create_app(self.mgr, novnc_dir=self.root / "novnc")

    async def tearDownAsync(self):
        await self.mgr._stop_browser_proc_unlocked()
        for key, prev in (
            ("BROWSER_CDP_PROXY_ENABLED", self._prev_cdp_proxy),
            ("XSEL_BIN", self._prev_xsel_bin),
            ("ENGRAM_ADMIN_TOKEN", self._prev_token),
            ("DISPLAY", self._prev_display),
        ):
            if prev is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = prev
        os.environ.pop("XSEL_TEST_MODE", None)
        self.tmpdir.cleanup()
        await super().tearDownAsync()

    async def test_post_and_get_utf8_cyrillic_and_emoji(self):
        sample = "Привет ENGRAM 🚀 — спецсимволы: © € № «тест»\nвторая строка"
        resp = await self.client.request("POST", "/browser/clipboard", json={"text": sample})
        self.assertEqual(resp.status, 200)
        self.assertEqual(resp.headers.get("Cache-Control"), "no-store")
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertEqual(data["bytes"], len(sample.encode("utf-8")))

        resp_get = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp_get.status, 200)
        self.assertEqual(resp_get.headers.get("Cache-Control"), "no-store")
        data_get = await resp_get.json()
        self.assertEqual(
            data_get,
            {"ok": True, "text": sample, "truncated": False},
        )

    async def test_empty_clipboard_and_clear(self):
        resp = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp.status, 200)
        self.assertEqual(await resp.json(), {"ok": True, "text": "", "truncated": False})

        await self.client.request("POST", "/browser/clipboard", json={"text": "abc"})
        self.assertTrue(self.clip_file.exists())

        resp_clear = await self.client.request("POST", "/browser/clipboard", json={"text": ""})
        self.assertEqual(resp_clear.status, 200)
        self.assertEqual(await resp_clear.json(), {"ok": True, "bytes": 0})
        self.assertFalse(self.clip_file.exists())

        os.environ["XSEL_TEST_MODE"] = "empty_owner_err"
        resp_empty_err = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp_empty_err.status, 200)
        self.assertEqual(await resp_empty_err.json(), {"ok": True, "text": "", "truncated": False})

    async def test_validation_and_payload_limit(self):
        resp_bad_json = await self.client.request(
            "POST",
            "/browser/clipboard",
            data="{not-json",
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(resp_bad_json.status, 400)
        self.assertEqual(resp_bad_json.headers.get("Cache-Control"), "no-store")

        resp_bad_type = await self.client.request("POST", "/browser/clipboard", json={"text": 123})
        self.assertEqual(resp_bad_type.status, 400)

        oversized = "а" * (262144 // 2 + 1)
        resp_413 = await self.client.request("POST", "/browser/clipboard", json={"text": oversized})
        self.assertEqual(resp_413.status, 413)
        self.assertEqual(resp_413.headers.get("Cache-Control"), "no-store")

        # Valid <= 256 KiB string whose JSON-escaped body is > 1 MiB and <= 2 MiB must succeed (200 ok)
        escaped_text = "\x00" * 200_000  # 200_000 bytes -> ~1.2 MiB as JSON \u0000
        resp_escaped_ok = await self.client.request(
            "POST", "/browser/clipboard", json={"text": escaped_text}
        )
        self.assertEqual(resp_escaped_ok.status, 200)
        self.assertEqual(resp_escaped_ok.headers.get("Cache-Control"), "no-store")
        data_escaped = await resp_escaped_ok.json()
        self.assertTrue(data_escaped["ok"])
        self.assertEqual(data_escaped["bytes"], 200_000)

        # Request body > 2 MiB must return 413 payload_too_large with Cache-Control: no-store (not 400 invalid_json)
        over_2mib_body = '{"text":"' + ("a" * (2 * 1024 * 1024 + 100)) + '"}'
        resp_over_2mib = await self.client.request(
            "POST",
            "/browser/clipboard",
            data=over_2mib_body,
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(resp_over_2mib.status, 413)
        self.assertEqual(resp_over_2mib.headers.get("Cache-Control"), "no-store")
        data_over_2mib = await resp_over_2mib.json()
        self.assertEqual(data_over_2mib, {"ok": False, "error": "payload_too_large"})

    async def test_get_truncation_on_utf8_boundary(self):
        # 262143 ASCII bytes + 4-byte emoji -> 262147 bytes; must truncate cleanly before the emoji
        oversized = ("a" * 262143) + "🚀"
        self.clip_file.write_bytes(oversized.encode("utf-8"))
        resp = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertTrue(data["truncated"])
        self.assertEqual(data["text"], "a" * 262143)

    async def test_xsel_errors_and_timeout(self):
        os.environ["XSEL_TEST_MODE"] = "display_error"
        resp = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp.status, 503)
        self.assertEqual(resp.headers.get("Cache-Control"), "no-store")

        os.environ["XSEL_TEST_MODE"] = "ok"
        os.environ["XSEL_BIN"] = str(self.root / "missing-xsel")
        resp_missing = await self.client.request("POST", "/browser/clipboard", json={"text": "hi"})
        self.assertEqual(resp_missing.status, 503)

        os.environ["XSEL_BIN"] = str(self.xsel_stub)
        os.environ["XSEL_TEST_MODE"] = "hang"
        # Speed up timeout test by mocking wait_for timeout or testing real 2s timeout
        orig_wait_for = bridge_server.asyncio.wait_for

        async def fast_wait_for(coro, timeout=None):
            return await orig_wait_for(coro, timeout=min(timeout or 0.1, 0.1))

        with mock.patch.object(bridge_server.asyncio, "wait_for", side_effect=fast_wait_for):
            resp_timeout = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp_timeout.status, 504)
        self.assertEqual(resp_timeout.headers.get("Cache-Control"), "no-store")

    async def test_hanging_get_does_not_block_concurrent_post(self):
        # Slow read stub (~0.8s) paired with fast write stub: POST must finish well before GET
        slow_stub = self.root / "xsel_slow_read.py"
        slow_stub.write_text(
            f"""#!/usr/bin/env python3
import sys
import time
from pathlib import Path

clip = Path({repr(str(self.clip_file))})
args = sys.argv[1:]
if "-o" in args:
    time.sleep(0.8)
    if clip.exists():
        sys.stdout.buffer.write(clip.read_bytes())
    sys.exit(0)
if "-i" in args:
    clip.write_bytes(sys.stdin.buffer.read())
    sys.exit(0)
sys.exit(0)
""",
            encoding="utf-8",
        )
        slow_stub.chmod(0o755)
        os.environ["XSEL_BIN"] = str(slow_stub)

        loop = asyncio.get_running_loop()
        get_task = asyncio.create_task(self.client.request("GET", "/browser/clipboard"))
        await asyncio.sleep(0.05)

        t0 = loop.time()
        resp_post = await self.client.request(
            "POST", "/browser/clipboard", json={"text": "unblocked write"}
        )
        post_elapsed = loop.time() - t0
        self.assertEqual(resp_post.status, 200)
        self.assertLess(
            post_elapsed,
            0.5,
            f"POST waited {post_elapsed:.2f}s behind hanging GET; GET must stay outside clipboard_lock",
        )

        resp_get = await get_task
        self.assertEqual(resp_get.status, 200)

    async def test_cancelled_clipboard_request_kills_xsel_subprocess(self):
        pid_file = self.root / "hang_xsel.pid"
        hang_stub = self.root / "xsel_hang_pid.py"
        hang_stub.write_text(
            f"""#!/usr/bin/env python3
import os
import time
from pathlib import Path

Path({repr(str(pid_file))}).write_text(str(os.getpid()), encoding="utf-8")
time.sleep(30)
""",
            encoding="utf-8",
        )
        hang_stub.chmod(0o755)
        os.environ["XSEL_BIN"] = str(hang_stub)

        req_task = asyncio.create_task(self.client.request("GET", "/browser/clipboard"))
        for _ in range(40):
            if pid_file.is_file() and pid_file.read_text(encoding="utf-8").strip():
                break
            await asyncio.sleep(0.025)
        self.assertTrue(pid_file.is_file(), "xsel stub did not start in time")
        child_pid = int(pid_file.read_text(encoding="utf-8").strip())

        req_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await req_task

        # Wait briefly for server handler cancellation + _kill_and_wait to terminate xsel
        alive = True
        for _ in range(40):
            try:
                os.kill(child_pid, 0)
            except ProcessLookupError:
                alive = False
                break
            await asyncio.sleep(0.05)
        self.assertFalse(alive, f"xsel subprocess pid {child_pid} leaked after request cancellation")

    async def test_auth_and_origin_enforcement(self):
        os.environ["ENGRAM_ADMIN_TOKEN"] = "secret-token"
        resp_unauth = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp_unauth.status, 401)

        resp_origin = await self.client.request(
            "POST",
            "/browser/clipboard",
            json={"text": "hi"},
            headers={
                "Authorization": "Bearer secret-token",
                "Origin": "https://evil.example",
            },
        )
        self.assertEqual(resp_origin.status, 403)

        resp_ok = await self.client.request(
            "POST",
            "/browser/clipboard",
            json={"text": "hi"},
            headers={"Authorization": "Bearer secret-token"},
        )
        self.assertEqual(resp_ok.status, 200)


@unittest.skipUnless(
    bool(shutil.which("xsel"))
    and (
        bool(shutil.which("Xtigervnc"))
        or (bool(shutil.which("Xvfb")) and bool(shutil.which("x11vnc")))
    ),
    "Requires xsel and either Xtigervnc or (Xvfb + x11vnc)",
)
class BrowserClipboardX11IntegrationTests(AioHTTPTestCase):
    async def get_application(self):
        self._prev_cdp_proxy = os.environ.get("BROWSER_CDP_PROXY_ENABLED")
        self._prev_xsel_bin = os.environ.get("XSEL_BIN")
        self._prev_token = os.environ.get("ENGRAM_ADMIN_TOKEN")
        self._prev_display = os.environ.get("DISPLAY")
        self._x_server = None
        self._x11vnc = None
        self.tmpdir = tempfile.TemporaryDirectory()
        self.root = Path(self.tmpdir.name)

        disp_num = _find_free_display()
        self.display = f":{disp_num}"
        self.vnc_port = _find_free_port()
        sock_path = f"/tmp/.X11-unix/X{disp_num}"

        if shutil.which("Xtigervnc"):
            self._x_server = subprocess.Popen(
                [
                    "Xtigervnc",
                    self.display,
                    "-geometry",
                    "800x600",
                    "-depth",
                    "24",
                    "-localhost",
                    "-rfbport",
                    str(self.vnc_port),
                    "-SecurityTypes",
                    "None",
                    "-AlwaysShared",
                    "-AcceptSetDesktopSize=0",
                    "-AcceptCutText=0",
                    "-SendCutText=0",
                    "-SendPrimary=0",
                    "-SetPrimary=0",
                    "-ac",
                    "-noreset",
                    "-quiet",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            for _ in range(40):
                if os.path.exists(sock_path):
                    break
                await asyncio.sleep(0.05)
            if not os.path.exists(sock_path):
                raise RuntimeError(f"Xtigervnc socket {sock_path} did not appear")
        else:
            self._x_server = subprocess.Popen(
                ["Xvfb", self.display, "-screen", "0", "800x600x24", "-ac", "-noreset"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            for _ in range(40):
                if os.path.exists(sock_path):
                    break
                await asyncio.sleep(0.05)
            if not os.path.exists(sock_path):
                raise RuntimeError(f"Xvfb socket {sock_path} did not appear")

            self._x11vnc = subprocess.Popen(
                [
                    "x11vnc",
                    "-display",
                    self.display,
                    "-localhost",
                    "-nopw",
                    "-forever",
                    "-shared",
                    "-rfbport",
                    str(self.vnc_port),
                    "-wait",
                    "10",
                    "-defer",
                    "10",
                    "-xdamage",
                    "-nosetclipboard",
                    "-nosetprimary",
                    "-quiet",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

        vnc_ready = False
        for _ in range(40):
            try:
                with socket.create_connection(("127.0.0.1", self.vnc_port), timeout=0.2):
                    vnc_ready = True
                    break
            except OSError:
                await asyncio.sleep(0.05)
        if not vnc_ready:
            raise RuntimeError(f"VNC server did not start listening on port {self.vnc_port}")

        os.environ["BROWSER_CDP_PROXY_ENABLED"] = "0"
        os.environ["DISPLAY"] = self.display
        os.environ["XSEL_BIN"] = shutil.which("xsel") or "xsel"
        os.environ.pop("ENGRAM_ADMIN_TOKEN", None)

        self.mgr = bridge_server.BrowserSessionManager(
            profiles_dir=self.root / "profiles",
            engine_binaries={"chromium": None, "brave": None, "chrome": None},
            auto_start_browser=False,
        )
        return bridge_server.create_app(self.mgr, novnc_dir=self.root / "novnc")

    async def tearDownAsync(self):
        try:
            await self.mgr._stop_browser_proc_unlocked()
        finally:
            for proc in (self._x11vnc, self._x_server):
                if proc is not None and proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=2)
            for key, prev in (
                ("BROWSER_CDP_PROXY_ENABLED", self._prev_cdp_proxy),
                ("XSEL_BIN", self._prev_xsel_bin),
                ("ENGRAM_ADMIN_TOKEN", self._prev_token),
                ("DISPLAY", self._prev_display),
            ):
                if prev is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = prev
            self.tmpdir.cleanup()
            await super().tearDownAsync()

    async def test_real_x11_utf8_roundtrip_and_x11vnc_nosetclipboard(self):
        sample = "Привет ENGRAM 🚀 — кириллица и эмодзи: © № «тест»\nстрока 2"
        resp_post = await self.client.request("POST", "/browser/clipboard", json={"text": sample})
        self.assertEqual(resp_post.status, 200)
        self.assertEqual(
            await resp_post.json(),
            {"ok": True, "bytes": len(sample.encode("utf-8"))},
        )

        resp_get = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp_get.status, 200)
        self.assertEqual(
            await resp_get.json(),
            {"ok": True, "text": sample, "truncated": False},
        )

        # Send a legacy Latin-1 ClientCutText over RFB; -nosetclipboard must protect xsel's UTF-8 CLIPBOARD.
        await asyncio.to_thread(_send_rfb_client_cut_text, self.vnc_port, "??????_CLOBBER")

        resp_after = await self.client.request("GET", "/browser/clipboard")
        self.assertEqual(resp_after.status, 200)
        self.assertEqual(
            await resp_after.json(),
            {"ok": True, "text": sample, "truncated": False},
        )


if __name__ == "__main__":
    unittest.main()
