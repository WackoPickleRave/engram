import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from aiohttp.test_utils import AioHTTPTestCase

import bridge_server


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


if __name__ == "__main__":
    unittest.main()
