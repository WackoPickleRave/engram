import asyncio
import json
import os
import stat
import tempfile
import unittest
from contextlib import asynccontextmanager
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

from aiohttp.test_utils import AioHTTPTestCase

import bridge_server
import credentials_vault as vault

PLACEHOLDER = "<test-password>"
ENTRY_ID = "a1b2c3d4e5f6"


def entry(domain, login, password="<placeholder>", entry_id=None, note=None):
    return {"id": entry_id or f"id-{login}", "domain": domain, "login": login,
            "password": password, "note": note}


def write_vault(path, *entries):
    # Hand-written TOML (independent of the module's writer) so the reader is tested on its own.
    lines = ["version = 1"]
    for item in entries:
        lines.append("[[cred]]")
        for key, value in item.items():
            if value is None:
                continue
            lines.append(f"{key} = {json.dumps(value, ensure_ascii=False)}")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


BASE_ENTRY = entry("example.com", "login@example.com", PLACEHOLDER, ENTRY_ID, "example account")


class VaultTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = root / "vault" / "credentials.toml"
        self.path.parent.mkdir()
        self.enterContext(mock.patch.dict(os.environ, {"BROWSER_CREDENTIALS_FILE": str(self.path)}))

    def test_domain_matching(self):
        write_vault(
            self.path,
            BASE_ENTRY,
            entry("https://IAM.Example.com.:443/login", "iam"),
            entry("iam.example.com", "second"),
            entry("кц.рф", "idna"),
            entry("faß.test", "idna-uts46"),
            entry("192.0.2.1", "ipv4"),
            entry("2001:db8::1", "ipv6"),
            entry("router", "local"),
        )
        for queries, domain, logins in (
            (("iam.example.com", "www.iam.example.com", "www.admin.iam.example.com"),
             "iam.example.com", ["iam", "second"]),
            (("example.com", "git.example.com", "www.my.example.com",
              "https://git.example.com:8443/login", "https://user@GIT.EXAMPLE.COM./login",
              "git.example.com:8443/path"),
             "example.com", ["login@example.com"]),
            (("notexample.com", "example.com.evil.ru", "com", "www.router",
              "192.0.2.2", "www.192.0.2.1", "2001:db8::2", "fass.test"), None, []),
            (("xn--j1ay.xn--p1ai", "https://КЦ.РФ./login"), "xn--j1ay.xn--p1ai", ["idna"]),
            (("xn--fa-hia.test",), "xn--fa-hia.test", ["idna-uts46"]),
            (("http://192.0.2.1:8000/login",), "192.0.2.1", ["ipv4"]),
            (("https://[2001:0db8::1]:8000/login", "2001:db8::1"), "2001:db8::1", ["ipv6"]),
            (("router", "http://router:8080/"), "router", ["local"]),
        ):
            for query in queries:
                with self.subTest(query=query):
                    status, data = vault.find_credentials(query)
                    self.assertEqual(status, 200)
                    self.assertEqual(data["matched_domain"], domain)
                    self.assertEqual([e["login"] for e in data["entries"]], logins)
                    if domain:
                        self.assertTrue(vault.host_covered_by(domain, data["host"]))
        self.assertFalse(vault.host_covered_by("com", "example.com"))
        self.assertFalse(vault.host_covered_by("co.uk", "shop.co.uk"))
        self.assertFalse(vault.host_covered_by("github.io", "user.github.io"))
        self.assertFalse(vault.host_covered_by("192.0.2.1", "www.192.0.2.1"))
        self.assertFalse(vault.host_covered_by("iam.example.com", "example.com"))
        status, err = vault.create_entry({"domain": "co.uk", "login": "u", "password": PLACEHOLDER})
        self.assertEqual((status, err["error"]), (400, "invalid_domain"))

    def test_file_validation(self):
        # A missing file is an empty vault, a broken one is unavailable (never clobbered).
        self.assertEqual(vault.load_vault(), [])
        for broken in (f'[[cred]]\npassword = "{PLACEHOLDER}"\n[', "cred = true", "cred = [1, "):
            self.path.write_text(broken)
            with self.assertLogs(vault.logger, level="WARNING") as logs:
                self.assertIsNone(vault.load_vault())
            self.assertNotIn(PLACEHOLDER, "\n".join(logs.output))
        write_vault(
            self.path,
            {**entry("bad.example", "login", PLACEHOLDER), "note": 0},
            BASE_ENTRY,
            entry("EXAMPLE.COM.", "login@example.com", PLACEHOLDER, "other-id"),
        )
        with self.assertLogs(vault.logger, level="WARNING") as logs:
            entries = vault.load_vault()
        self.assertEqual([e.id for e in entries], [ENTRY_ID])
        self.assertIn("index 0 (domain bad.example)", logs.output[0])
        self.assertIn("index 2 (domain example.com)", logs.output[1])
        self.assertNotIn(PLACEHOLDER, "\n".join(logs.output))
        self.assertNotIn(PLACEHOLDER, repr(entries))

    def test_toml_writer_roundtrips_tricky_values(self):
        # Passwords and notes with TOML-special characters must survive save + load intact.
        tricky = 'a"b\\c\'d#e\n\tf\x00g\x7fé🔑 """ \'\'\' = [x]'
        status, data = vault.create_entry({"domain": "example.com", "login": tricky, "password": tricky,
                                           "note": tricky})
        self.assertEqual(status, 201)
        loaded = vault.load_vault()[0]
        self.assertEqual((loaded.login, loaded.password), (tricky.strip(), tricky))
        self.assertEqual(loaded.note, tricky.strip())
        text = self.path.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("# ENGRAM browser credentials vault."))
        self.assertIn("[[cred]]", text)

    def test_default_path_is_gitignored_secrets_folder(self):
        os.environ.pop("BROWSER_CREDENTIALS_FILE")
        with mock.patch.object(vault.Path, "exists", lambda p: False if str(p) == "/.dockerenv" else True):
            repo = Path(vault.__file__).resolve().parents[2]
            self.assertEqual(vault._vault_path(), repo / "secrets" / "credentials.toml")
        with mock.patch.object(vault.Path, "exists", lambda p: str(p) == "/.dockerenv"):
            self.assertEqual(str(vault._vault_path()), vault.DOCKER_VAULT)

    def test_crud_roundtrip_and_file_mode(self):
        status, data = vault.create_entry({"domain": "https://Git.Example.com/login",
                                           "login": " me ", "password": " p w ", "note": ""})
        self.assertEqual(status, 201)
        created = data["entry"]
        self.assertEqual((created["domain"], created["login"], created["note"]), ("git.example.com", "me", None))
        self.assertNotIn("password", created)
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(vault.load_vault()[0].password, " p w ")  # exact bytes kept

        self.assertEqual(vault.create_entry({"domain": "git.example.com", "login": "me", "password": "x"})[1]["error"],
                         "duplicate")
        for body, code in (
            ({"domain": "bad domain", "login": "a", "password": "x"}, "invalid_domain"),
            ({"domain": "a.test", "login": "", "password": "x"}, "invalid_login"),
            ({"domain": "a.test", "login": "a"}, "invalid_password"),
            ({"domain": "a.test", "login": "a", "password": "x", "note": 5}, "invalid_note"),
            ({"domain": "a.test", "login": "a", "password": "x" * 2000}, "invalid_password"),
        ):
            with self.subTest(code=code):
                self.assertEqual(vault.create_entry(body), (400, {"ok": False, "error": code}))

        entry_id = created["id"]
        status, data = vault.update_entry(entry_id, {"login": "me2", "note": "work", "password": ""})
        self.assertEqual((status, data["entry"]["login"], data["entry"]["note"]), (200, "me2", "work"))
        self.assertEqual(vault.load_vault()[0].password, " p w ")  # empty password = keep
        self.assertEqual(vault.update_entry("missing", {})[0], 404)
        self.assertEqual(vault.delete_entry(entry_id), (200, {"ok": True}))
        self.assertEqual(vault.load_vault(), [])

    def test_domain_change_requires_new_password(self):
        # Re-aiming a stored password at another domain must not be possible.
        write_vault(self.path, BASE_ENTRY)
        self.assertEqual(vault.update_entry(ENTRY_ID, {"domain": "evil.test"}),
                         (400, {"ok": False, "error": "password_required_for_domain_change"}))
        self.assertEqual(vault.update_entry(ENTRY_ID, {"domain": "EXAMPLE.com."})[0], 200)  # same domain
        status, data = vault.update_entry(ENTRY_ID, {"domain": "new.test", "password": "fresh"})
        self.assertEqual((status, data["entry"]["domain"]), (200, "new.test"))
        self.assertEqual(vault.load_vault()[0].password, "fresh")

    def test_broken_vault_is_never_overwritten(self):
        self.path.write_text("[[cred]\nbroken")
        self.assertEqual(vault.create_entry({"domain": "a.test", "login": "a", "password": "x"})[1]["error"],
                         "vault_unavailable")
        self.assertEqual(self.path.read_text(), "[[cred]\nbroken")


class FakeElement:
    def __init__(self, kind="password", *, editable=True):
        self.kind = kind
        self.editable = editable
        self.calls = []
        self.value = ""
        self.attached = True
        self.on_press = lambda: None
        self.fail_fill = False
        self.broken = False
        self.disposed = 0

    def as_element(self):
        return self

    async def dispose(self):
        self.disposed += 1

    async def evaluate(self, script):
        if self.broken:
            raise RuntimeError("Execution context was destroyed")
        if script == vault._FIELD_STATE:
            return {"type": self.kind, "editable": self.editable, "focused": True}
        if script == "el => el.isConnected":
            return self.attached
        if script == "el => el.isConnected && el.value !== ''":
            return self.attached and bool(self.value)
        raise AssertionError("Unexpected element script")

    async def fill(self, value, **_kwargs):
        self.calls.append("fill" if value else "clear")
        self.value = value
        if value and self.fail_fill:
            raise RuntimeError(value)

    async def press(self, key, **_kwargs):
        self.calls.append(key)
        self.on_press()


class FakeFrame:
    def __init__(self, url, element=None, parent=None, *, focused=True, location=None):
        self.url = url
        self.element = element
        self.parent_frame = parent
        self.focused = focused
        self.location = location

    async def evaluate(self, script):
        if script != "() => location.href" or self.location is None:
            raise AssertionError("Unexpected frame script")
        return self.location

    async def evaluate_handle(self, script):
        if script != vault._FOCUSED_FIELD:
            raise AssertionError("Unexpected frame script")
        return self.element or SimpleNamespace(as_element=lambda: None)

    async def frame_element(self):
        async def evaluate(_script):
            return self.focused

        return SimpleNamespace(evaluate=evaluate)

    def is_detached(self):
        return False


class FakePage:
    def __init__(self, *frames, visible=True):
        self.frames = frames
        self.visible = visible
        self.listeners = {}

    async def evaluate(self, _script):
        return self.visible

    def is_closed(self):
        return False

    def on(self, event, callback):
        self.listeners[event] = callback

    def remove_listener(self, event, _callback):
        del self.listeners[event]


class CredentialHttpTests(AioHTTPTestCase):
    async def get_application(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.path = root / "credentials.toml"
        write_vault(self.path, BASE_ENTRY)
        self.enterContext(mock.patch.dict(os.environ, {
            "BROWSER_CREDENTIALS_FILE": str(self.path),
            "BROWSER_CDP_PROXY_ENABLED": "0",
            "BROWSER_CDP_URL": "",
            "ENGRAM_ADMIN_TOKEN": "",
        }))
        self.enterContext(mock.patch.object(vault, "SUBMIT_TIMEOUT_SEC", 0.02))
        self.browser = SimpleNamespace(contexts=[])
        self.entry_id = ENTRY_ID

        @asynccontextmanager
        async def connect():
            yield self.browser

        self.enterContext(mock.patch.object(vault, "_connect_browser", connect))
        manager = bridge_server.BrowserSessionManager(
            profiles_dir=root / "profiles",
            engine_binaries={"chromium": None, "brave": None, "chrome": None},
            auto_start_browser=False,
        )
        return bridge_server.create_app(manager, novnc_dir=root / "novnc")

    async def response_json(self, response, status):
        raw = await response.read()
        self.assertTrue(PLACEHOLDER.encode() not in raw)
        self.assertEqual(response.status, status)
        return json.loads(raw)

    async def fill(self, status, *, field="password", entry_id=None):
        response = await self.client.post(
            "/browser/credentials/fill",
            json={"id": entry_id if entry_id is not None else self.entry_id, "field": field},
        )
        return await self.response_json(response, status)

    def set_pages(self, *pages):
        self.browser.contexts = [SimpleNamespace(pages=[page]) for page in pages]

    async def test_match_and_vault_error_responses(self):
        for url, expected in (("https://git.example.com:8443/login", [self.entry_id]), ("other.test", [])):
            response = await self.client.get("/browser/credentials/match", params={"url": url})
            data = await self.response_json(response, 200)
            self.assertEqual([e["id"] for e in data["entries"]], expected)
            for e in data["entries"]:
                self.assertEqual(set(e), {"id", "domain", "login", "note", "updated_at"})
        self.assertEqual((await self.fill(404, entry_id="missing"))["error"], "not_found")
        self.assertEqual((await self.fill(400, field="invalid"))["error"], "invalid_request")
        self.path.write_text(f'[[cred]]\npassword = "{PLACEHOLDER}"\n[')
        response = await self.client.get("/browser/credentials/match", params={"url": "example.com"})
        self.assertEqual((await self.response_json(response, 503))["error"], "vault_unavailable")
        self.assertEqual((await self.fill(503))["error"], "vault_unavailable")

    async def test_admin_crud_never_returns_passwords(self):
        entries = "/browser/credentials/entries"
        data = await self.response_json(await self.client.get(entries), 200)
        self.assertEqual([e["id"] for e in data["entries"]], [ENTRY_ID])
        body = {"domain": "new.test", "login": "user", "password": PLACEHOLDER, "note": "n"}
        data = await self.response_json(await self.client.post(entries, json=body), 201)
        new_id = data["entry"]["id"]
        data = await self.response_json(
            await self.client.put(f"{entries}/{new_id}", json={"domain": "evil.test"}), 400)
        self.assertEqual(data["error"], "password_required_for_domain_change")
        await self.response_json(await self.client.put(f"{entries}/{new_id}", json={"note": "m"}), 200)
        await self.response_json(await self.client.delete(f"{entries}/{new_id}"), 200)
        await self.response_json(await self.client.delete(f"{entries}/{new_id}"), 404)
        response = await self.client.post(entries, data="domain=a.test", headers={"Content-Type": "text/plain"})
        self.assertEqual((await self.response_json(response, 415))["error"], "unsupported_media_type")

    async def test_security_middleware(self):
        os.environ["ENGRAM_ADMIN_TOKEN"] = "placeholder-admin-token"
        auth = {"Authorization": "Bearer placeholder-admin-token"}
        routes = (
            ("GET", "/browser/credentials/match?url=example.com"),
            ("POST", "/browser/credentials/fill"),
            ("GET", "/browser/credentials/entries"),
            ("POST", "/browser/credentials/entries"),
            ("PUT", f"/browser/credentials/entries/{ENTRY_ID}"),
            ("DELETE", f"/browser/credentials/entries/{ENTRY_ID}"),
        )
        for method, path in routes:
            with self.subTest(method=method, path=path):
                response = await self.client.request(method, path)
                self.assertEqual((await self.response_json(response, 401))["error"], "unauthorized")
                for origin in ("https://other.example", ""):
                    response = await self.client.request(method, path, headers={**auth, "Origin": origin})
                    self.assertEqual((await self.response_json(response, 403))["error"], "origin_forbidden")
        fill = "/browser/credentials/fill"
        response = await self.client.post(fill, data={"id": self.entry_id}, headers=auth)
        self.assertEqual((await self.response_json(response, 415))["error"], "unsupported_media_type")
        await self.response_json(await self.client.get("/browser/credentials/entries", headers=auth), 200)
        response = await self.client.post(fill, json={"id": self.entry_id, "field": "password"}, headers=auth)
        self.assertEqual((await self.response_json(response, 409))["error"], "no_focused_field")

    async def test_domain_gate_uses_focused_frame(self):
        element = FakeElement()
        parent = FakeFrame("https://example.com/")
        frame = FakeFrame("https://other.test/", element, parent)
        self.set_pages(FakePage(parent, frame))
        data = await self.fill(403)
        self.assertEqual(data, {
            "ok": False, "error": "domain_mismatch",
            "page_host": "other.test", "cred_domain": "example.com",
        })
        self.assertEqual(element.calls, [])
        frame.focused = False
        self.assertEqual((await self.fill(409))["error"], "no_focused_field")

    async def test_focus_and_field_type_gates(self):
        text = FakeElement("text")
        page = FakePage(FakeFrame("https://example.com/", text))
        second = FakePage(FakeFrame("https://example.com/", FakeElement()))
        self.assertEqual((await self.fill(409))["error"], "no_focused_field")
        self.set_pages(page, second)
        self.assertEqual((await self.fill(409))["error"], "ambiguous_focus")
        second.visible = False
        self.assertEqual((await self.fill(409))["error"], "wrong_field_type")
        self.assertEqual(text.calls, [])
        text.editable = False
        self.assertEqual((await self.fill(409, field="login"))["error"], "wrong_field_type")
        text.editable = True
        data = await self.fill(200, field="login")
        self.assertEqual(data, {"ok": True, "field": "login", "domain": "example.com", "login": "login@example.com"})
        self.assertEqual(text.value, data["login"])

    async def test_password_submits_and_clears(self):
        element = FakeElement()
        frame = FakeFrame("https://git.example.com:443/login", element)
        page = FakePage(frame)
        self.set_pages(page)
        data = await self.fill(200)
        self.assertEqual(element.calls, ["fill", "Enter", "clear"])
        self.assertEqual(element.value, "")
        self.assertTrue(data["submitted"])
        self.assertFalse(data["navigated"])
        self.assertTrue(data["cleared"])

        def navigate():
            element.attached = False
            page.listeners["framenavigated"](frame)

        element.calls.clear()
        element.on_press = navigate
        data = await self.fill(200)
        self.assertEqual(element.calls, ["fill", "Enter"])
        self.assertTrue(data["navigated"])
        self.assertFalse(data["cleared"])

    async def test_form_post_context_destroyed_before_navigation_event(self):
        # Real Chrome: a form POST destroys the context before `framenavigated` arrives.
        element = FakeElement()
        frame = FakeFrame("https://example.com/login", element)
        page = FakePage(frame)
        self.set_pages(page)

        def post_navigation():
            element.broken = True
            asyncio.get_running_loop().call_later(0.2, page.listeners["framenavigated"], frame)

        element.on_press = post_navigation
        data = await self.fill(200)
        self.assertEqual(element.calls, ["fill", "Enter"])
        self.assertTrue(data["navigated"])
        self.assertFalse(data["cleared"])

    async def test_cross_origin_iframe_without_cdp_url_uses_location(self):
        # A late CDP client sees '' as the URL of an out-of-process iframe.
        parent = FakeFrame("https://evil.test/")
        element = FakeElement("text")
        frame = FakeFrame("", element, parent, location="https://login.example.com/form")
        self.set_pages(FakePage(parent, frame))
        self.assertEqual((await self.fill(200, field="login"))["login"], "login@example.com")
        frame.location = "https://other.test/"
        self.assertEqual((await self.fill(403, field="login"))["page_host"], "other.test")

    async def test_password_fill_failure_is_sanitized_and_cleared(self):
        element = FakeElement()
        element.fail_fill = True
        self.set_pages(FakePage(FakeFrame("https://example.com/", element)))
        data = await self.fill(500)
        self.assertEqual(data, {"ok": False, "error": "fill_failed", "exception": "RuntimeError"})
        self.assertEqual(element.calls, ["fill", "clear"])
        self.assertEqual(element.value, "")

    async def test_shadow_dom_focus_snippets_and_warm_browser_getter_not_closed(self):
        for snippet in (vault._FOCUSED_FIELD, vault._FIELD_STATE, vault._FRAME_HAS_FOCUS):
            self.assertIn("shadowRoot.activeElement", snippet)
            self.assertIn("depth < 32", snippet)
        self.assertEqual(vault.CDP_CONNECT_TIMEOUT_MS, 5000)
        self.assertEqual(vault.ACTION_TIMEOUT_MS, 2000)

        closed_called = False

        class BorrowedBrowser:
            def __init__(self, *pages):
                self.contexts = [SimpleNamespace(pages=list(pages))]

            async def close(self):
                nonlocal closed_called
                closed_called = True

        element = FakeElement("text")
        hidden_el = FakeElement("text")
        borrowed = BorrowedBrowser(
            FakePage(FakeFrame("https://example.com/login", element)),
            FakePage(FakeFrame("https://example.com/bg", hidden_el), visible=False),
        )

        @asynccontextmanager
        async def forbid_cold_connect():
            raise AssertionError("Should use warm browser_getter instead of cold _connect_browser")
            yield  # pragma: no cover

        filler = vault.CredentialFiller(browser_getter=lambda: asyncio.sleep(0, result=borrowed))
        with mock.patch.object(vault, "_connect_browser", forbid_cold_connect):
            status, data = await filler.fill(self.entry_id, "login")
        self.assertEqual(status, 200)
        self.assertEqual(data["login"], "login@example.com")
        self.assertEqual(element.value, "login@example.com")
        self.assertFalse(closed_called, "Borrowed browser from browser_getter must NOT be closed")
        self.assertEqual(element.disposed, 1, "Borrowed ElementHandle must be disposed after fill")
        self.assertEqual(hidden_el.disposed, 1, "Discarded hidden-tab ElementHandle must be disposed")
