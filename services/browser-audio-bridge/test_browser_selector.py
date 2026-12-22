import asyncio
import json
import os
import stat
import tempfile
import unittest
from pathlib import Path

from aiohttp import WSMsgType
from aiohttp.test_utils import AioHTTPTestCase

import bridge_server


class BrowserSelectorAndVncTests(AioHTTPTestCase):
    async def get_application(self):
        self._prev_cdp_proxy = os.environ.get("BROWSER_CDP_PROXY_ENABLED")
        os.environ["BROWSER_CDP_PROXY_ENABLED"] = "0"
        self.tmpdir = tempfile.TemporaryDirectory()
        self.root = Path(self.tmpdir.name)
        self.profiles_dir = self.root / "profiles"
        self.novnc_dir = self.root / "novnc"
        self.novnc_dir.mkdir(parents=True, exist_ok=True)
        (self.novnc_dir / "vnc.html").write_text("<html>novnc</html>", encoding="utf-8")
        (self.novnc_dir / "core").mkdir(exist_ok=True)
        (self.novnc_dir / "core" / "rfb.js").write_text("export default class RFB {}", encoding="utf-8")
        (self.root / "outside.txt").write_text("secret", encoding="utf-8")

        # Create two executable stub scripts for chromium and brave; leave chrome uninstalled
        self.chromium_bin = self.root / "stub-chromium"
        self.brave_bin = self.root / "stub-brave"
        for p in (self.chromium_bin, self.brave_bin):
            p.write_text("#!/bin/sh\ntrap 'exit 0' TERM INT\nsleep 30\n", encoding="utf-8")
            p.chmod(0o755)

        self.mgr = bridge_server.BrowserSessionManager(
            profiles_dir=self.profiles_dir,
            engine_binaries={
                "chromium": str(self.chromium_bin),
                "brave": str(self.brave_bin),
                "chrome": None,
            },
            auto_start_browser=False,
        )
        return bridge_server.create_app(self.mgr, novnc_dir=self.novnc_dir)

    async def tearDownAsync(self):
        await self.mgr._stop_browser_proc_unlocked()
        if self._prev_cdp_proxy is None:
            os.environ.pop("BROWSER_CDP_PROXY_ENABLED", None)
        else:
            os.environ["BROWSER_CDP_PROXY_ENABLED"] = self._prev_cdp_proxy
        self.tmpdir.cleanup()
        await super().tearDownAsync()

    async def test_browser_status_and_engine_selection_persistence(self):
        # Initial status before any selection
        resp = await self.client.request("GET", "/browser/status")
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        engines = {e["id"]: e for e in data["available_engines"]}
        self.assertTrue(engines["chromium"]["installed"])
        self.assertTrue(engines["brave"]["installed"])
        self.assertFalse(engines["chrome"]["installed"])
        self.assertFalse(data["switching"])

        # Unknown or uninstalled engine -> 400
        resp = await self.client.request("POST", "/browser/select", json={"engine": "chrome"})
        self.assertEqual(resp.status, 400)
        resp = await self.client.request("POST", "/browser/select", json={"engine": "firefox"})
        self.assertEqual(resp.status, 400)

        # Select brave (shortens CDP wait by patching _check_cdp_ready)
        orig_cdp = bridge_server._check_cdp_ready
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=True)
        try:
            resp = await self.client.request("POST", "/browser/select", json={"engine": "brave"})
            self.assertEqual(resp.status, 200)
            sel = await resp.json()
            self.assertTrue(sel["ok"])
            self.assertEqual(sel["active_engine"], "brave")
            self.assertTrue(sel["cdp_ready"])

            # Verify 0700 profile dir & state.json persistence
            brave_profile = self.profiles_dir / "brave"
            self.assertTrue(brave_profile.is_dir())
            self.assertEqual(stat.S_IMODE(brave_profile.stat().st_mode), 0o700)
            state_data = json.loads((self.profiles_dir / "state.json").read_text(encoding="utf-8"))
            self.assertEqual(state_data["active_engine"], "brave")

            # New manager instance should resolve initial engine from state.json
            mgr2 = bridge_server.BrowserSessionManager(
                profiles_dir=self.profiles_dir,
                engine_binaries={
                    "chromium": str(self.chromium_bin),
                    "brave": str(self.brave_bin),
                    "chrome": None,
                },
                auto_start_browser=False,
            )
            self.assertEqual(mgr2._resolve_initial_engine(), "brave")

            # Restart keeps active engine
            resp = await self.client.request("POST", "/browser/restart")
            self.assertEqual(resp.status, 200)
            rst = await resp.json()
            self.assertTrue(rst["ok"])
            self.assertEqual(rst["active_engine"], "brave")
        finally:
            bridge_server._check_cdp_ready = orig_cdp

    async def test_vnc_static_and_traversal_protection(self):
        resp = await self.client.request("GET", "/vnc/core/rfb.js")
        self.assertEqual(resp.status, 200)
        text = await resp.text()
        self.assertIn("class RFB", text)

        resp = await self.client.request("GET", "/vnc/")
        self.assertEqual(resp.status, 200)
        self.assertIn("novnc", await resp.text())

        for bad in ("/vnc/../outside.txt", "/vnc/core/../../outside.txt", "/vnc/core%5C..%5Coutside.txt"):
            resp = await self.client.request("GET", bad)
            self.assertIn(resp.status, (403, 404), f"expected 403/404 for {bad}")

    async def test_vnc_ws_proxy_bidirectional(self):
        # Start a local TCP echo server to simulate x11vnc
        async def handle_echo(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
            try:
                while True:
                    chunk = await reader.read(4096)
                    if not chunk:
                        break
                    writer.write(b"RFB:" + chunk)
                    await writer.drain()
            finally:
                writer.close()

        tcp_server = await asyncio.start_server(handle_echo, "127.0.0.1", 0)
        port = tcp_server.sockets[0].getsockname()[1]
        prev_port = os.environ.get("BROWSER_VNC_PORT")
        os.environ["BROWSER_VNC_PORT"] = str(port)
        try:
            async with self.client.ws_connect("/vnc/ws", protocols=("binary",)) as ws:
                await ws.send_bytes(b"hello-vnc")
                msg = await ws.receive(timeout=3.0)
                self.assertEqual(msg.type, WSMsgType.BINARY)
                self.assertEqual(msg.data, b"RFB:hello-vnc")
        finally:
            if prev_port is None:
                os.environ.pop("BROWSER_VNC_PORT", None)
            else:
                os.environ["BROWSER_VNC_PORT"] = prev_port
            tcp_server.close()
            await tcp_server.wait_closed()

    async def test_origin_and_admin_token_enforcement(self):
        prev_token = os.environ.get("ENGRAM_ADMIN_TOKEN")
        os.environ["ENGRAM_ADMIN_TOKEN"] = "bridge-secret"
        try:
            # Origin forbidden on /vnc/*, /vnc/ws, /browser/select, /browser/restart
            for method, path, kwargs in (
                ("GET", "/vnc/core/rfb.js", {}),
                ("POST", "/browser/select", {"json": {"engine": "chromium"}}),
                ("POST", "/browser/restart", {}),
            ):
                resp = await self.client.request(
                    method,
                    path,
                    headers={"Origin": "https://evil.example", "Authorization": "Bearer bridge-secret"},
                    **kwargs,
                )
                self.assertEqual(resp.status, 403, f"expected 403 for {method} {path}")

            with self.assertRaises(Exception):
                async with self.client.ws_connect(
                    "/vnc/ws",
                    headers={"Origin": "https://evil.example", "Authorization": "Bearer bridge-secret"},
                ):
                    pass

            # Missing or wrong Bearer token -> 401 on /browser/* and /vnc/ws
            resp = await self.client.request("GET", "/browser/status")
            self.assertEqual(resp.status, 401)
            resp = await self.client.request(
                "GET", "/browser/status", headers={"Authorization": "Bearer wrong"}
            )
            self.assertEqual(resp.status, 401)
            with self.assertRaises(Exception):
                async with self.client.ws_connect("/vnc/ws"):
                    pass

            # Valid Bearer token -> 200 on /browser/status
            resp = await self.client.request(
                "GET", "/browser/status", headers={"Authorization": "Bearer bridge-secret"}
            )
            self.assertEqual(resp.status, 200)

            # /healthz, /stream.flac, and /stream.mp3 remain accessible without token
            resp = await self.client.request("GET", "/healthz")
            self.assertIn(resp.status, (200, 503))
            resp = await self.client.request("GET", "/stream.flac")
            self.assertNotEqual(resp.status, 401)
            resp = await self.client.request("GET", "/stream.mp3")
            self.assertNotEqual(resp.status, 401)
        finally:
            if prev_token is None:
                os.environ.pop("ENGRAM_ADMIN_TOKEN", None)
            else:
                os.environ["ENGRAM_ADMIN_TOKEN"] = prev_token

    async def test_stderr_drain_no_deadlock_and_cdp_failure_does_not_persist_state(self):
        # 1. Noisy stderr (>128KB) must not deadlock and must be captured in tail on failure
        noisy_bin = self.root / "stub-noisy"
        noisy_bin.write_text(
            "#!/bin/sh\n"
            "python3 -c 'import sys; [sys.stderr.write(\"WARN line %d\\n\" % i) for i in range(4000)]; sys.stderr.write(\"FINAL_ERR_TAIL\\n\"); sys.stderr.flush()'\n"
            "exit 1\n",
            encoding="utf-8",
        )
        noisy_bin.chmod(0o755)

        mgr = bridge_server.BrowserSessionManager(
            profiles_dir=self.profiles_dir / "noisy",
            engine_binaries={"chromium": str(noisy_bin), "brave": str(self.brave_bin), "chrome": None},
            auto_start_browser=False,
        )
        mgr._save_engine_state("brave")
        mgr._active_engine = "brave"

        orig_cdp = bridge_server._check_cdp_ready
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=False)
        try:
            with self.assertRaises(RuntimeError) as ctx:
                await mgr.select_engine("chromium")
            self.assertIn("FINAL_ERR_TAIL", str(ctx.exception))
            # state.json and _active_engine must remain "brave"
            self.assertEqual(mgr._active_engine, "brave")
            self.assertEqual(mgr._load_saved_engine(), "brave")
            await mgr.shutdown()

            # 2. HTTP /browser/select returns 500 when CDP fails (never 200 OK)
            app_fail = bridge_server.create_app(
                bridge_server.BrowserSessionManager(
                    profiles_dir=self.profiles_dir / "fail_http",
                    engine_binaries={"chromium": str(noisy_bin), "brave": None, "chrome": None},
                    auto_start_browser=False,
                ),
                novnc_dir=self.novnc_dir,
            )
            from aiohttp.test_utils import TestClient, TestServer
            async with TestClient(TestServer(app_fail)) as c:
                resp = await c.post("/browser/select", json={"engine": "chromium"})
                self.assertEqual(resp.status, 500)
        finally:
            bridge_server._check_cdp_ready = orig_cdp

        # 3. Process group killpg on shutdown
        child_pid_file = self.root / "child.pid"
        pg_bin = self.root / "stub-pg"
        pg_bin.write_text(
            f"#!/bin/sh\nsleep 30 &\necho $! > {child_pid_file}\nwait\n",
            encoding="utf-8",
        )
        pg_bin.chmod(0o755)
        mgr_pg = bridge_server.BrowserSessionManager(
            profiles_dir=self.profiles_dir / "pg",
            engine_binaries={"chromium": str(pg_bin), "brave": None, "chrome": None},
            auto_start_browser=False,
        )
        orig_cdp = bridge_server._check_cdp_ready
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=True)
        try:
            await mgr_pg.select_engine("chromium")
            await asyncio.sleep(0.2)
            self.assertTrue(child_pid_file.is_file())
            child_pid = int(child_pid_file.read_text().strip())
            await mgr_pg.shutdown()
            self.assertIsNone(mgr_pg._browser_stderr_task)
            for _ in range(25):
                try:
                    os.kill(child_pid, 0)
                except ProcessLookupError:
                    break
                await asyncio.sleep(0.02)
            with self.assertRaises(ProcessLookupError):
                os.kill(child_pid, 0)
        finally:
            bridge_server._check_cdp_ready = orig_cdp
            await mgr_pg.shutdown()

    async def test_open_url_reuses_cdp_default_context_without_closing_it(self):
        import sys
        import types

        class FakePage:
            def __init__(self):
                self.closed = False
                self.url = ""
            async def goto(self, url, **_kw):
                self.url = url
            async def close(self):
                self.closed = True

        class FakeContext:
            def __init__(self):
                self.closed = False
                self.pages = [FakePage()]
            async def new_page(self):
                p = FakePage()
                self.pages.append(p)
                return p
            async def close(self):
                self.closed = True

        default_ctx = FakeContext()

        class FakeBrowser:
            contexts = [default_ctx]
            async def new_context(self, **_kw):
                raise AssertionError("Should reuse contexts[0], not call new_context()")
            async def close(self):
                pass

        class FakeChromium:
            async def connect_over_cdp(self, _url):
                return FakeBrowser()

        class FakePw:
            chromium = FakeChromium()
            async def stop(self):
                pass

        class FakeAsyncPwCtx:
            async def start(self):
                return FakePw()

        fake_mod = types.ModuleType("playwright.async_api")
        fake_mod.async_playwright = lambda: FakeAsyncPwCtx()
        fake_pkg = types.ModuleType("playwright")
        fake_pkg.async_api = fake_mod
        prev_pw = sys.modules.get("playwright")
        prev_async = sys.modules.get("playwright.async_api")
        prev_cdp = os.environ.get("BROWSER_CDP_URL")
        sys.modules["playwright"] = fake_pkg
        sys.modules["playwright.async_api"] = fake_mod
        os.environ["BROWSER_CDP_URL"] = "http://127.0.0.1:9223"
        try:
            mgr = bridge_server.BrowserSessionManager(
                profiles_dir=self.profiles_dir / "ctx",
                auto_start_browser=False,
            )
            await mgr.open_url("https://example.com")
            self.assertIs(mgr._context, default_ctx)
            self.assertFalse(mgr._owns_context)
            page = mgr._page
            await mgr.stop()
            self.assertTrue(page.closed)
            self.assertFalse(default_ctx.closed)
        finally:
            if prev_cdp is None:
                os.environ.pop("BROWSER_CDP_URL", None)
            else:
                os.environ["BROWSER_CDP_URL"] = prev_cdp
            if prev_pw is None:
                sys.modules.pop("playwright", None)
            else:
                sys.modules["playwright"] = prev_pw
            if prev_async is None:
                sys.modules.pop("playwright.async_api", None)
            else:
                sys.modules["playwright.async_api"] = prev_async

    async def test_open_url_fails_503_without_cdp_and_never_launches_headless(self):
        import sys
        import types

        launch_called = False

        class FakeChromium:
            async def launch(self, **_kwargs):
                nonlocal launch_called
                launch_called = True
                raise AssertionError("headless launch must never be called")

            async def connect_over_cdp(self, _url):
                raise ConnectionError("CDP down")

        class FakePw:
            chromium = FakeChromium()

            async def stop(self):
                pass

        class FakeAsyncPwCtx:
            async def start(self):
                return FakePw()

        fake_mod = types.ModuleType("playwright.async_api")
        fake_mod.async_playwright = lambda: FakeAsyncPwCtx()
        fake_pkg = types.ModuleType("playwright")
        fake_pkg.async_api = fake_mod
        prev_pw = sys.modules.get("playwright")
        prev_async = sys.modules.get("playwright.async_api")
        prev_cdp = os.environ.get("BROWSER_CDP_URL")
        sys.modules["playwright"] = fake_pkg
        sys.modules["playwright.async_api"] = fake_mod
        try:
            os.environ.pop("BROWSER_CDP_URL", None)
            resp = await self.client.request(
                "POST",
                "/session/open",
                json={"url": "https://music.youtube.com"},
            )
            self.assertEqual(resp.status, 503)
            self.assertFalse(launch_called)

            os.environ["BROWSER_CDP_URL"] = "http://127.0.0.1:9223"
            resp2 = await self.client.request(
                "POST",
                "/session/open",
                json={"url": "https://music.youtube.com"},
            )
            self.assertEqual(resp2.status, 503)
            self.assertFalse(launch_called)
        finally:
            if prev_cdp is None:
                os.environ.pop("BROWSER_CDP_URL", None)
            else:
                os.environ["BROWSER_CDP_URL"] = prev_cdp
            if prev_pw is None:
                sys.modules.pop("playwright", None)
            else:
                sys.modules["playwright"] = prev_pw
            if prev_async is None:
                sys.modules.pop("playwright.async_api", None)
            else:
                sys.modules["playwright.async_api"] = prev_async

    async def test_open_url_brings_to_front_reuses_about_blank_and_reports_tab_count(self):
        import sys
        import types

        class FakePage:
            def __init__(self, url="about:blank"):
                self.url = url
                self.closed = False
                self.brought_to_front = 0

            def is_closed(self):
                return self.closed

            async def goto(self, url, **_kwargs):
                self.url = url

            async def bring_to_front(self):
                self.brought_to_front += 1

            async def evaluate(self, _script, *_args):
                return {"has_media": False, "playing": False, "paused": None, "title": "", "doc_title": "", "artist": ""}

            async def close(self):
                self.closed = True

        blank_page = FakePage("about:blank")

        class FakeContext:
            def __init__(self):
                self.pages = [blank_page]
                self.new_page_calls = 0

            async def new_page(self):
                self.new_page_calls += 1
                p = FakePage("about:blank")
                self.pages.append(p)
                return p

        default_ctx = FakeContext()

        class FakeBrowser:
            contexts = [default_ctx]

            def is_connected(self):
                return True

            async def close(self):
                pass

        class FakeChromium:
            async def connect_over_cdp(self, _url):
                return FakeBrowser()

        class FakePw:
            chromium = FakeChromium()

            async def stop(self):
                pass

        class FakeAsyncPwCtx:
            async def start(self):
                return FakePw()

        fake_mod = types.ModuleType("playwright.async_api")
        fake_mod.async_playwright = lambda: FakeAsyncPwCtx()
        fake_pkg = types.ModuleType("playwright")
        fake_pkg.async_api = fake_mod
        prev_pw = sys.modules.get("playwright")
        prev_async = sys.modules.get("playwright.async_api")
        prev_cdp = os.environ.get("BROWSER_CDP_URL")
        orig_cdp_ready = bridge_server._check_cdp_ready
        sys.modules["playwright"] = fake_pkg
        sys.modules["playwright.async_api"] = fake_mod
        os.environ["BROWSER_CDP_URL"] = "http://127.0.0.1:9223"
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=True)
        try:
            st = await self.mgr.open_url("https://music.youtube.com")
            self.assertEqual(st["active_url"], "https://music.youtube.com")
            self.assertEqual(default_ctx.new_page_calls, 0)
            self.assertIs(self.mgr._page, blank_page)
            self.assertEqual(blank_page.brought_to_front, 1)

            status = await self.mgr.browser_status()
            self.assertEqual(status["tab_count"], 1)
            self.assertEqual(status["current_url"], "https://music.youtube.com")
            await self.mgr.stop()
        finally:
            bridge_server._check_cdp_ready = orig_cdp_ready
            if prev_cdp is None:
                os.environ.pop("BROWSER_CDP_URL", None)
            else:
                os.environ["BROWSER_CDP_URL"] = prev_cdp
            if prev_pw is None:
                sys.modules.pop("playwright", None)
            else:
                sys.modules["playwright"] = prev_pw
            if prev_async is None:
                sys.modules.pop("playwright.async_api", None)
            else:
                sys.modules["playwright.async_api"] = prev_async

    async def test_last_tab_not_closed_on_stop_and_reopen_but_closed_when_multiple_tabs(self):
        import sys
        import types

        class FakePage:
            def __init__(self, url="about:blank"):
                self.url = url
                self.closed = False
                self.goto_history = []
                self.eval_scripts = []

            def is_closed(self):
                return self.closed

            async def goto(self, url, **_kwargs):
                self.url = url
                self.goto_history.append(url)

            async def bring_to_front(self):
                pass

            async def evaluate(self, script, *_args):
                self.eval_scripts.append(script)
                return True

            async def close(self):
                self.closed = True

        single_tab = FakePage("about:blank")

        class FakeContext:
            def __init__(self):
                self.pages = [single_tab]

            async def new_page(self):
                p = FakePage("about:blank")
                self.pages.append(p)
                return p

        default_ctx = FakeContext()

        class FakeBrowser:
            contexts = [default_ctx]

            def is_connected(self):
                return True

            async def close(self):
                pass

        class FakeChromium:
            async def connect_over_cdp(self, _url):
                return FakeBrowser()

        class FakePw:
            chromium = FakeChromium()

            async def stop(self):
                pass

        class FakeAsyncPwCtx:
            async def start(self):
                return FakePw()

        fake_mod = types.ModuleType("playwright.async_api")
        fake_mod.async_playwright = lambda: FakeAsyncPwCtx()
        fake_pkg = types.ModuleType("playwright")
        fake_pkg.async_api = fake_mod
        prev_pw = sys.modules.get("playwright")
        prev_async = sys.modules.get("playwright.async_api")
        prev_cdp = os.environ.get("BROWSER_CDP_URL")
        sys.modules["playwright"] = fake_pkg
        sys.modules["playwright.async_api"] = fake_mod
        os.environ["BROWSER_CDP_URL"] = "http://127.0.0.1:9223"
        try:
            # 1. Single tab: sequential open_url() pauses + navigates to about:blank instead of close()
            await self.mgr.open_url("https://music.youtube.com")
            await self.mgr.open_url("https://music.yandex.ru")
            self.assertFalse(single_tab.closed)
            self.assertIn("about:blank", single_tab.goto_history)
            self.assertTrue(
                any(s == bridge_server._PAUSE_ALL_MEDIA_JS for s in single_tab.eval_scripts)
            )
            self.assertEqual(single_tab.url, "https://music.yandex.ru")

            # 2. Single tab: stop() also pauses + navigates to about:blank instead of close()
            single_tab.eval_scripts.clear()
            await self.mgr.stop()
            self.assertFalse(single_tab.closed)
            self.assertEqual(single_tab.url, "about:blank")
            self.assertTrue(
                any(s == bridge_server._PAUSE_ALL_MEDIA_JS for s in single_tab.eval_scripts)
            )

            # 3. Multiple tabs (>1): stop() closes self._page as before
            extra_tab = FakePage("https://example.com")
            default_ctx.pages.append(extra_tab)
            await self.mgr.open_url("https://www.youtube.com")
            opened_tab = self.mgr._page
            self.assertIsNotNone(opened_tab)
            await self.mgr.stop()
            self.assertTrue(opened_tab.closed)
        finally:
            if prev_cdp is None:
                os.environ.pop("BROWSER_CDP_URL", None)
            else:
                os.environ["BROWSER_CDP_URL"] = prev_cdp
            if prev_pw is None:
                sys.modules.pop("playwright", None)
            else:
                sys.modules["playwright"] = prev_pw
            if prev_async is None:
                sys.modules.pop("playwright.async_api", None)
            else:
                sys.modules["playwright.async_api"] = prev_async

    async def test_stop_pauses_playwright_cli_tabs_when_self_page_is_none(self):
        import sys
        import types

        class FakePage:
            def __init__(self, url):
                self.url = url
                self.closed = False
                self.eval_scripts = []

            def is_closed(self):
                return self.closed

            async def evaluate(self, script, *_args):
                self.eval_scripts.append(script)
                return True

        tab1 = FakePage("https://music.youtube.com/watch?v=1")
        tab2 = FakePage("https://music.yandex.ru/album/2")

        class FakeContext:
            pages = [tab1, tab2]

        class FakeBrowser:
            contexts = [FakeContext()]

            def is_connected(self):
                return True

            async def close(self):
                pass

        class FakeChromium:
            async def connect_over_cdp(self, _url):
                return FakeBrowser()

        class FakePw:
            chromium = FakeChromium()

            async def stop(self):
                pass

        class FakeAsyncPwCtx:
            async def start(self):
                return FakePw()

        fake_mod = types.ModuleType("playwright.async_api")
        fake_mod.async_playwright = lambda: FakeAsyncPwCtx()
        fake_pkg = types.ModuleType("playwright")
        fake_pkg.async_api = fake_mod
        prev_pw = sys.modules.get("playwright")
        prev_async = sys.modules.get("playwright.async_api")
        prev_cdp = os.environ.get("BROWSER_CDP_URL")
        sys.modules["playwright"] = fake_pkg
        sys.modules["playwright.async_api"] = fake_mod
        os.environ["BROWSER_CDP_URL"] = "http://127.0.0.1:9223"
        try:
            fresh_mgr = bridge_server.BrowserSessionManager(
                profiles_dir=self.profiles_dir / "fresh",
                auto_start_browser=False,
            )
            self.assertIsNone(fresh_mgr._page)
            await fresh_mgr.stop()
            self.assertIn(bridge_server._PAUSE_ALL_MEDIA_JS, tab1.eval_scripts)
            self.assertIn(bridge_server._PAUSE_ALL_MEDIA_JS, tab2.eval_scripts)
            self.assertFalse(tab1.closed)
            self.assertFalse(tab2.closed)
        finally:
            if prev_cdp is None:
                os.environ.pop("BROWSER_CDP_URL", None)
            else:
                os.environ["BROWSER_CDP_URL"] = prev_cdp
            if prev_pw is None:
                sys.modules.pop("playwright", None)
            else:
                sys.modules["playwright"] = prev_pw
            if prev_async is None:
                sys.modules.pop("playwright.async_api", None)
            else:
                sys.modules["playwright.async_api"] = prev_async

    async def test_launch_engine_flags_remove_disable_dev_shm_and_disable_background_throttling(self):
        args_file = self.root / "brave_args.txt"
        recording_brave = self.root / "stub-brave-args"
        recording_brave.write_text(
            f"#!/bin/sh\n"
            f"trap 'exit 0' TERM INT\n"
            f"printf '%s\\n' \"$@\" > {args_file}\n"
            f"sleep 30\n",
            encoding="utf-8",
        )
        recording_brave.chmod(0o755)

        mgr = bridge_server.BrowserSessionManager(
            profiles_dir=self.profiles_dir / "flags_test",
            engine_binaries={"chromium": None, "brave": str(recording_brave), "chrome": None},
            auto_start_browser=False,
        )
        async def _wait_for_args_file() -> list[str]:
            deadline = asyncio.get_running_loop().time() + 2.0
            while asyncio.get_running_loop().time() < deadline:
                if args_file.is_file():
                    content = args_file.read_text(encoding="utf-8")
                    if content:
                        return content.splitlines()
                await asyncio.sleep(0.02)
            self.fail(f"Timed out waiting for {args_file}")

        orig_cdp = bridge_server._check_cdp_ready
        prev_no_sandbox = os.environ.get("BROWSER_NO_SANDBOX")
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=True)
        try:
            os.environ.pop("BROWSER_NO_SANDBOX", None)
            await mgr.select_engine("brave")
            flags = await _wait_for_args_file()
            self.assertNotIn("--no-sandbox", flags)
            self.assertNotIn("--disable-dev-shm-usage", flags)
            self.assertIn("--disable-background-timer-throttling", flags)
            self.assertIn("--disable-backgrounding-occluded-windows", flags)
            self.assertIn("--disable-renderer-backgrounding", flags)

            args_file.unlink()
            os.environ["BROWSER_NO_SANDBOX"] = "1"
            await mgr.restart_browser()
            flags_opt_in = await _wait_for_args_file()
            self.assertIn("--no-sandbox", flags_opt_in)
            self.assertNotIn("--disable-dev-shm-usage", flags_opt_in)
        finally:
            if prev_no_sandbox is None:
                os.environ.pop("BROWSER_NO_SANDBOX", None)
            else:
                os.environ["BROWSER_NO_SANDBOX"] = prev_no_sandbox
            bridge_server._check_cdp_ready = orig_cdp
            await mgr.shutdown()


if __name__ == "__main__":
    unittest.main()
