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
        self._prev_cdp_url = os.environ.get("BROWSER_CDP_URL")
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
        if self._prev_cdp_url is None:
            os.environ.pop("BROWSER_CDP_URL", None)
        else:
            os.environ["BROWSER_CDP_URL"] = self._prev_cdp_url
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
        orig_cdp_pages = bridge_server._fetch_cdp_pages
        sys.modules["playwright"] = fake_pkg
        sys.modules["playwright.async_api"] = fake_mod
        os.environ["BROWSER_CDP_URL"] = "http://127.0.0.1:9223"
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=True)
        bridge_server._fetch_cdp_pages = lambda *_a, **_kw: asyncio.sleep(
            0, result=[{"type": "page", "url": blank_page.url}]
        )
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
            bridge_server._fetch_cdp_pages = orig_cdp_pages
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

    async def test_launch_engine_flags_gpu_vs_cpu_and_env(self):
        args_file = self.root / "brave_args.txt"
        env_file = self.root / "brave_env.txt"
        recording_brave = self.root / "stub-brave-args"
        recording_brave.write_text(
            f"#!/bin/sh\n"
            f"trap 'exit 0' TERM INT\n"
            f"printf '%s\\n' \"$@\" > {args_file}\n"
            f"printf 'DBUS=%s\\nNO_AT=%s\\n' \"$DBUS_SESSION_BUS_ADDRESS\" \"$NO_AT_BRIDGE\" > {env_file}\n"
            f"sleep 30\n",
            encoding="utf-8",
        )
        recording_brave.chmod(0o755)
        fake_render_node = self.root / "renderD128"
        fake_render_node.write_text("", encoding="utf-8")
        fake_render_node.chmod(0o660)

        mgr = bridge_server.BrowserSessionManager(
            profiles_dir=self.profiles_dir / "flags_test",
            engine_binaries={"chromium": None, "brave": str(recording_brave), "chrome": None},
            auto_start_browser=False,
        )
        async def _wait_for_file(path: Path) -> list[str]:
            deadline = asyncio.get_running_loop().time() + 2.0
            while asyncio.get_running_loop().time() < deadline:
                if path.is_file():
                    content = path.read_text(encoding="utf-8")
                    if content:
                        return content.splitlines()
                await asyncio.sleep(0.02)
            self.fail(f"Timed out waiting for {path}")

        orig_cdp = bridge_server._check_cdp_ready
        prev_no_sandbox = os.environ.get("BROWSER_NO_SANDBOX")
        prev_gpu = os.environ.get("BROWSER_GPU")
        prev_render = os.environ.get("BROWSER_RENDER_NODE")
        prev_dri3 = os.environ.get("CHROMIUM_DRI3_ENABLED")
        bridge_server._check_cdp_ready = lambda *_a, **_kw: asyncio.sleep(0, result=True)
        try:
            # 1. CPU llvmpipe fallback (BROWSER_GPU=disabled): no GPU/VA-API flags, keeps renderer-backgrounding
            os.environ.pop("BROWSER_NO_SANDBOX", None)
            os.environ.pop("CHROMIUM_DRI3_ENABLED", None)
            os.environ["BROWSER_GPU"] = "disabled"
            os.environ["BROWSER_RENDER_NODE"] = str(fake_render_node)
            await mgr.select_engine("brave")
            flags = await _wait_for_file(args_file)
            env_lines = await _wait_for_file(env_file)
            self.assertNotIn("--no-sandbox", flags)
            self.assertNotIn("--disable-dev-shm-usage", flags)
            self.assertIn("--disable-background-timer-throttling", flags)
            self.assertIn("--disable-renderer-backgrounding", flags)
            self.assertIn("--autoplay-policy=no-user-gesture-required", flags)
            self.assertNotIn("--disable-backgrounding-occluded-windows", flags)
            self.assertNotIn("--enable-gpu-rasterization", flags)
            self.assertNotIn("--use-gl=angle", flags)
            self.assertFalse(any(f.startswith("--enable-features=") for f in flags))
            self.assertIn("DBUS=disabled:", env_lines)
            self.assertIn("NO_AT=1", env_lines)

            # 2. GPU enabled (BROWSER_GPU=auto + accessible render node) + opt-in --no-sandbox
            args_file.unlink()
            os.environ["BROWSER_NO_SANDBOX"] = "1"
            os.environ["BROWSER_GPU"] = "auto"
            os.environ["BROWSER_RENDER_NODE"] = str(fake_render_node)
            await mgr.restart_browser()
            flags_gpu = await _wait_for_file(args_file)
            self.assertIn("--no-sandbox", flags_gpu)
            self.assertNotIn("--disable-dev-shm-usage", flags_gpu)
            self.assertIn("--disable-renderer-backgrounding", flags_gpu)
            self.assertNotIn("--enable-unsafe-webgpu", flags_gpu)
            self.assertNotIn("Vulkan", " ".join(flags_gpu))
            for expected_flag in bridge_server._CHROMIUM_GPU_FLAGS:
                self.assertIn(expected_flag, flags_gpu)
            self.assertEqual(flags_gpu[-1], "about:blank")

            # 3. CHROMIUM_DRI3_ENABLED=0 suppresses GPU flags even with BROWSER_GPU=auto + render node
            args_file.unlink()
            os.environ["CHROMIUM_DRI3_ENABLED"] = "0"
            await mgr.restart_browser()
            flags_no_dri3 = await _wait_for_file(args_file)
            self.assertNotIn("--enable-gpu-rasterization", flags_no_dri3)
            self.assertNotIn("--use-gl=angle", flags_no_dri3)
        finally:
            for key, prev in (
                ("BROWSER_NO_SANDBOX", prev_no_sandbox),
                ("BROWSER_GPU", prev_gpu),
                ("BROWSER_RENDER_NODE", prev_render),
                ("CHROMIUM_DRI3_ENABLED", prev_dri3),
            ):
                if prev is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = prev
            bridge_server._check_cdp_ready = orig_cdp
            await mgr.shutdown()

    async def test_browser_status_uses_json_list_fast_path_and_exposes_gpu_fields(self):
        from aiohttp import web
        from aiohttp.test_utils import TestServer

        async def _cdp_version(_req):
            return web.json_response({"Browser": "Chrome/135"})

        async def _cdp_list(_req):
            # Chromium /json/list returns targets most-recently-active first.
            return web.json_response(
                [
                    {"type": "service_worker", "url": "https://ignored.example/sw.js"},
                    {"type": "page", "url": "about:blank"},
                    {"type": "page", "url": "https://latest.example/watch"},
                    {"type": "page", "url": "https://first.example/page"},
                ]
            )

        cdp_app = web.Application()
        cdp_app.router.add_get("/json/version", _cdp_version)
        cdp_app.router.add_get("/json/list", _cdp_list)

        fake_render_node = self.root / "renderD129"
        fake_render_node.write_text("", encoding="utf-8")
        fake_render_node.chmod(0o660)

        async def _forbid_select_active_tab():
            raise AssertionError("browser_status must use /json/list, not _select_active_tab()")

        orig_select = self.mgr._select_active_tab
        prev_port = os.environ.get("BROWSER_CDP_INTERNAL_PORT")
        prev_gpu = os.environ.get("BROWSER_GPU")
        prev_render = os.environ.get("BROWSER_RENDER_NODE")
        self.mgr._select_active_tab = _forbid_select_active_tab  # type: ignore[method-assign]
        try:
            async with TestServer(cdp_app) as cdp_srv:
                os.environ["BROWSER_CDP_INTERNAL_PORT"] = str(cdp_srv.port)
                os.environ["BROWSER_GPU"] = "disabled"
                os.environ["BROWSER_RENDER_NODE"] = str(fake_render_node)
                resp = await self.client.request("GET", "/browser/status")
                self.assertEqual(resp.status, 200)
                data = await resp.json()
                self.assertTrue(data["cdp_ready"])
                self.assertEqual(data["tab_count"], 3)
                self.assertEqual(data["current_url"], "https://latest.example/watch")
                self.assertFalse(data["gpu_enabled"])
                self.assertIsNone(data["render_node"])

                os.environ["BROWSER_GPU"] = "auto"
                resp_gpu = await self.client.request("GET", "/browser/status")
                self.assertEqual(resp_gpu.status, 200)
                data_gpu = await resp_gpu.json()
                self.assertTrue(data_gpu["gpu_enabled"])
                self.assertEqual(data_gpu["render_node"], str(fake_render_node))
        finally:
            self.mgr._select_active_tab = orig_select  # type: ignore[method-assign]
            for key, prev in (
                ("BROWSER_CDP_INTERNAL_PORT", prev_port),
                ("BROWSER_GPU", prev_gpu),
                ("BROWSER_RENDER_NODE", prev_render),
            ):
                if prev is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = prev

    async def test_get_cdp_browser_concurrency_lock_prevents_duplicate_playwright(self):
        import sys
        import types

        counters = {"start": 0, "connect": 0}

        class FakeBrowser:
            contexts = []

            def is_connected(self):
                return True

            async def close(self):
                pass

        shared_browser = FakeBrowser()

        class FakeChromium:
            async def connect_over_cdp(self, _url):
                counters["connect"] += 1
                await asyncio.sleep(0.03)
                return shared_browser

        class FakePw:
            chromium = FakeChromium()

            async def stop(self):
                pass

        class FakeAsyncPwCtx:
            async def start(self):
                counters["start"] += 1
                await asyncio.sleep(0.03)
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
                profiles_dir=self.profiles_dir / "cdp_lock",
                auto_start_browser=False,
            )
            results = await asyncio.gather(
                mgr._get_cdp_browser(),
                mgr._get_cdp_browser(),
                mgr._get_cdp_browser(),
            )
            self.assertEqual(counters["start"], 1)
            self.assertEqual(counters["connect"], 1)
            for b in results:
                self.assertIs(b, shared_browser)
            await mgr.shutdown()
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


if __name__ == "__main__":
    unittest.main()
