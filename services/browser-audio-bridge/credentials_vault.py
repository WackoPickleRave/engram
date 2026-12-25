"""Bridge-local credentials vault: storage, admin CRUD, lookup and focused-field fills.

The vault is a TOML file in a gitignored host folder (`./secrets`) that is bind-mounted
ONLY into browser-audio-bridge. Passwords never leave this module through any
response, log line or exception.
"""

from __future__ import annotations

import asyncio
import ipaddress
import logging
import os
import re
import secrets
import tempfile
import threading
import tomllib
from collections.abc import Awaitable, Callable, Iterator
from contextlib import asynccontextmanager, suppress
from dataclasses import dataclass, field, replace
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from idna import encode as idna_encode

logger = logging.getLogger("browser_audio_bridge.credentials")
# Docker: ./secrets is bind-mounted here. Native run: the same gitignored repo folder.
DOCKER_VAULT = "/var/lib/engram/credentials/credentials.toml"


def _native_vault() -> Path:
    # services/browser-audio-bridge/credentials_vault.py -> <repo>/secrets/credentials.toml
    here = Path(__file__).resolve()
    repo = here.parents[2] if len(here.parents) > 2 else here.parent
    return repo / "secrets" / "credentials.toml"
MAX_LOGIN_LEN = 256
MAX_PASSWORD_LEN = 1024
MAX_NOTE_LEN = 500
CDP_CONNECT_TIMEOUT_MS = 5000
ACTION_TIMEOUT_MS = 2000
SUBMIT_TIMEOUT_SEC = 3
LOGIN_TYPES = {"text", "email", "tel", "url", "number"}
# Common multi-label public suffixes that must never act as wildcard parent domains.
_PUBLIC_SUFFIXES = frozenset({
    "co.uk", "org.uk", "ac.uk", "gov.uk",
    "com.ru", "net.ru", "org.ru", "spb.ru", "msk.ru",
    "com.ua", "com.au", "co.jp", "co.kr", "com.br", "com.cn", "com.tr", "com.pl",
    "github.io", "pages.dev", "vercel.app", "netlify.app",
    "herokuapp.com", "appspot.com", "web.app", "firebaseapp.com",
})
_DNS_LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?")
_URL_SCHEME = re.compile(r"^[a-z][a-z0-9+.-]*://", re.IGNORECASE)

_FOCUSED_FIELD = """() => {
    let el = document.activeElement;
    for (let depth = 0; depth < 32 && el && el.shadowRoot; depth++) {
        const next = el.shadowRoot.activeElement;
        if (!next || next === el) break;
        el = next;
    }
    if (!el || el.matches('body, iframe, frame')) return null;
    return el.matches('input, textarea, select') || el.isContentEditable ? el : null;
}"""
_FIELD_STATE = """el => {
    let active = el.ownerDocument.activeElement;
    for (let depth = 0; depth < 32 && active && active.shadowRoot; depth++) {
        const next = active.shadowRoot.activeElement;
        if (!next || next === active) break;
        active = next;
    }
    return {
        focused: el === active,
        editable: !el.matches(':disabled') && !el.readOnly,
        type: el.localName === 'input' ? el.type : null
    };
}"""
_FRAME_HAS_FOCUS = """el => {
    let active = el.ownerDocument.activeElement;
    for (let depth = 0; depth < 32 && active && active.shadowRoot; depth++) {
        const next = active.shadowRoot.activeElement;
        if (!next || next === active) break;
        active = next;
    }
    return el === active;
}"""


def _ip_address(host: str) -> str | None:
    try:
        return str(ipaddress.ip_address(host))
    except ValueError:
        return None


def normalize_host(value: str) -> str | None:
    value = value.strip()
    if not value:
        return None
    address = _ip_address(value)
    if address is not None:
        return address
    try:
        if not value.startswith("//") and not _URL_SCHEME.match(value):
            value = "//" + value
        hostname = urlsplit(value).hostname
        if hostname is None:
            return None
        # Use the IDNA library already installed with aiohttp to avoid legacy
        # mappings such as folding a browser's ß hostname into a distinct ss host.
        host = (hostname if hostname.isascii() else idna_encode(hostname, uts46=True).decode())
        host = host.lower().removesuffix(".")
    except ValueError:
        return None
    address = _ip_address(host)
    if address is not None:
        return address
    if len(host) <= 253 and all(_DNS_LABEL.fullmatch(label) for label in host.split(".")):
        return host
    return None


def _covering_domains(host: str) -> Iterator[str]:
    yield host
    if _ip_address(host) is not None:
        return
    while "." in host:
        _, _, host = host.partition(".")
        if "." in host and _ip_address(host) is None and host not in _PUBLIC_SUFFIXES:
            yield host


def host_covered_by(cred_domain: str, host: str | None) -> bool:
    return host is not None and cred_domain in _covering_domains(host)


@dataclass(frozen=True)
class Credential:
    id: str
    domain: str
    login: str
    password: str = field(repr=False)
    note: str | None = None
    updated_at: str | None = None

    def public(self) -> dict:
        return {
            "id": self.id,
            "domain": self.domain,
            "login": self.login,
            "note": self.note,
            "updated_at": self.updated_at,
        }

    def stored(self) -> dict:
        return {**self.public(), "password": self.password}


class VaultUnavailable(Exception):
    """The vault file exists but cannot be read or parsed; never overwrite it."""


class VaultValidationError(Exception):
    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


_write_lock = threading.Lock()


def _vault_path() -> Path:
    explicit = os.environ.get("BROWSER_CREDENTIALS_FILE", "").strip()
    if explicit:
        return Path(explicit)
    return Path(DOCKER_VAULT) if Path("/.dockerenv").exists() else _native_vault()


_TOML_ESCAPES = {'"': '\\"', "\\": "\\\\", "\b": "\\b", "\t": "\\t", "\n": "\\n", "\f": "\\f", "\r": "\\r"}


def _toml_str(value: str) -> str:
    """Encode a TOML basic string; control characters become \\uXXXX escapes."""
    out = []
    for ch in value:
        if ch in _TOML_ESCAPES:
            out.append(_TOML_ESCAPES[ch])
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append(f"\\u{ord(ch):04X}")
        else:
            out.append(ch)
    return '"' + "".join(out) + '"'


def _dump_toml(entries: list["Credential"]) -> str:
    lines = [
        "# ENGRAM browser credentials vault.",
        "# Managed from the admin UI (Система → Пароли); manual edits are picked up",
        "# immediately, but comments are not preserved when the UI saves.",
        "# NEVER commit this file. Format per entry: [[cred]] id/domain/login/password/note.",
        "version = 1",
    ]
    for entry in entries:
        lines.append("")
        lines.append("[[cred]]")
        for key, value in entry.stored().items():
            if value is not None:
                lines.append(f"{key} = {_toml_str(value)}")
    return "\n".join(lines) + "\n"


def _read_entries() -> list[Credential]:
    path = _vault_path()
    try:
        raw = path.read_bytes()
    except FileNotFoundError:
        return []
    except OSError as exc:
        logger.warning("Credentials vault unavailable: %s", type(exc).__name__)
        raise VaultUnavailable from None
    try:
        data = tomllib.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as exc:
        # Parser messages can quote vault contents, so log only the class.
        logger.warning("Credentials vault unavailable: %s", type(exc).__name__)
        raise VaultUnavailable from None
    records = data.get("cred", [])
    if not isinstance(records, list):
        logger.warning("Credentials vault unavailable: 'cred' is not an array of tables")
        raise VaultUnavailable

    entries: list[Credential] = []
    seen_ids: set[str] = set()
    seen_keys: set[tuple[str, str]] = set()
    for index, record in enumerate(records):
        if not isinstance(record, dict):
            logger.warning("Skipping invalid credential at index %d", index)
            continue
        raw_domain = record.get("domain")
        domain = normalize_host(raw_domain) if isinstance(raw_domain, str) else None
        entry_id, login = record.get("id"), record.get("login")
        password, note = record.get("password"), record.get("note")
        updated_at = record.get("updated_at")
        if (
            domain is None
            or not isinstance(entry_id, str) or not entry_id or entry_id in seen_ids
            or not isinstance(login, str) or not login
            or not isinstance(password, str) or not password
            or (note is not None and not isinstance(note, str))
            or (domain, login) in seen_keys
        ):
            logger.warning("Skipping invalid or duplicate credential at index %d (domain %s)", index, domain)
            continue
        seen_ids.add(entry_id)
        seen_keys.add((domain, login))
        entries.append(Credential(
            entry_id, domain, login, password, note or None,
            updated_at if isinstance(updated_at, str) else None,
        ))
    return entries


def load_vault() -> list[Credential] | None:
    try:
        return _read_entries()
    except VaultUnavailable:
        return None


def _write_entries(entries: list[Credential]) -> None:
    path = _vault_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = _dump_toml(entries).encode()
    fd, tmp_name = tempfile.mkstemp(prefix=".credentials.", suffix=".tmp", dir=path.parent)
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as file:
            file.write(payload)
            file.flush()
            os.fsync(file.fileno())
        os.replace(tmp_name, path)
    except BaseException:
        with suppress(OSError):
            os.unlink(tmp_name)
        raise
    with suppress(OSError):
        dir_fd = os.open(path.parent, os.O_RDONLY)
        try:
            os.fsync(dir_fd)
        finally:
            os.close(dir_fd)


def credential_error(status: int, code: str, **details) -> tuple[int, dict]:
    return status, {"ok": False, "error": code, **details}


def _now() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")


def _text_field(body: dict, key: str, max_len: int, code: str) -> str | None:
    """Return a stripped string, None when absent; raise on wrong type/length."""
    if key not in body or body[key] is None:
        return None
    value = body[key]
    if not isinstance(value, str):
        raise VaultValidationError(code)
    # Passwords keep their exact bytes; other fields are trimmed.
    value = value if key == "password" else value.strip()
    if len(value) > max_len:
        raise VaultValidationError(code)
    return value


def _parse_domain(body: dict) -> str | None:
    raw = _text_field(body, "domain", 2048, "invalid_domain")
    if raw is None:
        return None
    domain = normalize_host(raw)
    if domain is None or domain in _PUBLIC_SUFFIXES:
        raise VaultValidationError("invalid_domain")
    return domain


def list_entries() -> tuple[int, dict]:
    entries = load_vault()
    if entries is None:
        return credential_error(503, "vault_unavailable")
    ordered = sorted(entries, key=lambda e: (e.domain, e.login.lower()))
    return 200, {"ok": True, "entries": [entry.public() for entry in ordered]}


def _mutate(action) -> tuple[int, dict]:
    with _write_lock:
        try:
            entries = _read_entries()
        except VaultUnavailable:
            # Never overwrite a vault we could not parse: it may hold the only copy.
            return credential_error(503, "vault_unavailable")
        try:
            status, result, new_entries = action(entries)
        except VaultValidationError as exc:
            return credential_error(400, exc.code)
        if new_entries is not None:
            try:
                _write_entries(new_entries)
            except OSError as exc:
                logger.warning(
                    "Credentials vault write failed: %s (the secrets folder must be writable by uid 1000)",
                    type(exc).__name__,
                )
                return credential_error(503, "vault_write_failed")
        return status, result


def create_entry(body: object) -> tuple[int, dict]:
    if not isinstance(body, dict):
        return credential_error(400, "invalid_request")

    def action(entries: list[Credential]):
        domain = _parse_domain(body)
        login = _text_field(body, "login", MAX_LOGIN_LEN, "invalid_login")
        password = _text_field(body, "password", MAX_PASSWORD_LEN, "invalid_password")
        note = _text_field(body, "note", MAX_NOTE_LEN, "invalid_note")
        if domain is None:
            raise VaultValidationError("invalid_domain")
        if not login:
            raise VaultValidationError("invalid_login")
        if not password:
            raise VaultValidationError("invalid_password")
        if any(e.domain == domain and e.login == login for e in entries):
            return (*credential_error(409, "duplicate"), None)
        entry = Credential(secrets.token_hex(6), domain, login, password, note or None, _now())
        logger.info("Credential created: domain=%s login=%s", domain, login)
        return 201, {"ok": True, "entry": entry.public()}, [*entries, entry]

    return _mutate(action)


def update_entry(entry_id: str, body: object) -> tuple[int, dict]:
    if not isinstance(body, dict):
        return credential_error(400, "invalid_request")

    def action(entries: list[Credential]):
        current = next((e for e in entries if e.id == entry_id), None)
        if current is None:
            return (*credential_error(404, "not_found"), None)
        domain = _parse_domain(body) or current.domain
        login = _text_field(body, "login", MAX_LOGIN_LEN, "invalid_login")
        if login is not None and not login:
            raise VaultValidationError("invalid_login")
        login = login or current.login
        password = _text_field(body, "password", MAX_PASSWORD_LEN, "invalid_password") or None
        note = _text_field(body, "note", MAX_NOTE_LEN, "invalid_note")
        note = current.note if note is None else (note or None)
        # Moving a stored password to another domain would let anyone holding the admin
        # token aim it at a page they control, so a domain change requires a new password.
        if domain != current.domain and password is None:
            raise VaultValidationError("password_required_for_domain_change")
        if any(e.id != entry_id and e.domain == domain and e.login == login for e in entries):
            return (*credential_error(409, "duplicate"), None)
        updated = replace(
            current, domain=domain, login=login, note=note,
            password=password or current.password, updated_at=_now(),
        )
        logger.info(
            "Credential updated: id=%s domain=%s login=%s password_changed=%s",
            entry_id, domain, login, password is not None,
        )
        new_entries = [updated if e.id == entry_id else e for e in entries]
        return 200, {"ok": True, "entry": updated.public()}, new_entries

    return _mutate(action)


def delete_entry(entry_id: str) -> tuple[int, dict]:
    def action(entries: list[Credential]):
        current = next((e for e in entries if e.id == entry_id), None)
        if current is None:
            return (*credential_error(404, "not_found"), None)
        logger.info("Credential deleted: domain=%s login=%s", current.domain, current.login)
        return 200, {"ok": True}, [e for e in entries if e.id != entry_id]

    return _mutate(action)


def find_credentials(url: str) -> tuple[int, dict]:
    entries = load_vault()
    if entries is None:
        return credential_error(503, "vault_unavailable")
    host = normalize_host(url)
    if host is None:
        return credential_error(400, "invalid_url")
    for domain in _covering_domains(host):
        matches = [entry.public() for entry in entries if entry.domain == domain]
        if matches:
            return 200, {"ok": True, "host": host, "matched_domain": domain, "entries": matches}
    return 200, {"ok": True, "host": host, "matched_domain": None, "entries": []}


@asynccontextmanager
async def _connect_browser():
    from playwright.async_api import async_playwright

    cdp_url = os.environ.get("BROWSER_CDP_URL", "").strip()
    if not cdp_url:
        raise RuntimeError("Browser CDP unavailable")
    async with async_playwright() as playwright:
        browser = await playwright.chromium.connect_over_cdp(cdp_url, timeout=CDP_CONNECT_TIMEOUT_MS)
        try:
            yield browser
        finally:
            # Closing a connected browser disconnects this client from the shared session.
            with suppress(Exception):
                await browser.close()


async def _dispose_handle(handle: Any) -> None:
    dispose = getattr(handle, "dispose", None)
    if callable(dispose):
        with suppress(Exception):
            await dispose()


async def _frame_has_focus(frame) -> bool:
    # A child document can retain its activeElement after focus leaves its iframe.
    while frame.parent_frame is not None:
        owner = await frame.frame_element()
        try:
            if not await owner.evaluate(_FRAME_HAS_FOCUS):
                return False
        finally:
            await _dispose_handle(owner)
        frame = frame.parent_frame
    return True


async def _focused_fields(browser):
    visible = []
    hidden = []
    try:
        for context in browser.contexts:
            for page in context.pages:
                if page.is_closed():
                    continue
                candidates = []
                try:
                    for frame in page.frames:
                        handle = None
                        kept = False
                        try:
                            handle = await frame.evaluate_handle(_FOCUSED_FIELD)
                            element = handle.as_element()
                            if element is not None and await _frame_has_focus(frame):
                                candidates.append((page, frame, element))
                                kept = True
                        except Exception:
                            # A navigating/detached frame (ads, widgets) must not break the fill.
                            continue
                        finally:
                            if handle is not None and not kept:
                                await _dispose_handle(handle)
                    if candidates:
                        is_visible = await page.evaluate("document.visibilityState === 'visible'")
                        (visible if is_visible else hidden).extend(candidates)
                        candidates = []
                finally:
                    for _, _, element in candidates:
                        await _dispose_handle(element)
    except BaseException:
        for _, _, element in visible + hidden:
            await _dispose_handle(element)
        raise
    if visible:
        for _, _, element in hidden:
            await _dispose_handle(element)
        return visible
    return hidden


async def _fill_and_submit(page, frame, element, password: str) -> dict:
    navigated = asyncio.Event()

    def on_navigation(changed_frame):
        if changed_frame == frame:
            navigated.set()

    async def field_state(script: str) -> bool:
        try:
            return await element.evaluate(script)
        except Exception:
            # On a real form POST the execution context is destroyed slightly before
            # Playwright delivers `framenavigated`, so give the event a short grace period.
            for _ in range(20):
                if navigated.is_set() or frame.is_detached() or page.is_closed():
                    return False
                await asyncio.sleep(0.05)
            raise

    async def clear_password() -> bool:
        # Ask only whether a value is present, keeping it out of Playwright responses.
        has_value = "el => el.isConnected && el.value !== ''"
        async with asyncio.timeout(2):
            if not await field_state(has_value):
                return False
            await element.fill("", force=True, timeout=ACTION_TIMEOUT_MS)
            if await field_state(has_value):
                raise RuntimeError("Password field could not be cleared")
            return True

    page.on("framenavigated", on_navigation)
    try:
        try:
            await element.fill(password, timeout=ACTION_TIMEOUT_MS)
            await element.press("Enter", no_wait_after=True, timeout=ACTION_TIMEOUT_MS)
            with suppress(TimeoutError):
                async with asyncio.timeout(SUBMIT_TIMEOUT_SEC):
                    while not navigated.is_set() and await field_state("el => el.isConnected"):
                        with suppress(TimeoutError):
                            await asyncio.wait_for(navigated.wait(), timeout=0.1)
        finally:
            # Keep the connection and fill lock until cleanup finishes, even on cancellation.
            cleanup = asyncio.create_task(clear_password())
            try:
                cleared = await asyncio.shield(cleanup)
            except asyncio.CancelledError:
                await cleanup
                raise
    finally:
        page.remove_listener("framenavigated", on_navigation)
    return {"submitted": True, "navigated": navigated.is_set(), "cleared": cleared}


async def _fill_field(browser, entry: Credential, field_name: str) -> tuple[int, dict]:
    candidates = await _focused_fields(browser)
    try:
        if not candidates:
            return credential_error(409, "no_focused_field")
        if len(candidates) != 1:
            return credential_error(409, "ambiguous_focus")
        page, frame, element = candidates[0]
        frame_url = frame.url
        if not _URL_SCHEME.match(frame_url):
            # A CDP client that attaches after load sees an empty URL for out-of-process
            # (cross-origin) iframes. `location` is unforgeable for page scripts.
            with suppress(Exception):
                frame_url = await frame.evaluate("() => location.href")
        page_host = normalize_host(frame_url) if _URL_SCHEME.match(frame_url) else None
        if not host_covered_by(entry.domain, page_host):
            return credential_error(403, "domain_mismatch", page_host=page_host, cred_domain=entry.domain)
        state = await element.evaluate(_FIELD_STATE)
        if not state["focused"] or not await _frame_has_focus(frame):
            return credential_error(409, "no_focused_field")
        allowed_types = {"password"} if field_name == "password" else LOGIN_TYPES
        if not state["editable"] or state["type"] not in allowed_types:
            return credential_error(409, "wrong_field_type")

        result = {"ok": True, "field": field_name, "domain": entry.domain, "login": entry.login}
        if field_name == "password":
            result.update(await _fill_and_submit(page, frame, element, entry.password))
        else:
            await element.fill(entry.login, timeout=ACTION_TIMEOUT_MS)
        return 200, result
    finally:
        for _, _, element in candidates:
            await _dispose_handle(element)


class CredentialFiller:
    def __init__(
        self,
        browser_getter: Callable[[], Awaitable[Any | None]] | None = None,
    ) -> None:
        self._lock = asyncio.Lock()
        self._browser_getter = browser_getter

    async def fill(self, entry_id: str, field_name: str) -> tuple[int, dict]:
        status, result = await self._fill(entry_id, field_name)
        logger.info(
            "Credential fill: field=%s domain=%s login=%s status=%d result=%s",
            field_name,
            result.get("domain") or result.get("cred_domain"),
            result.get("login"),
            status,
            "ok" if result.get("ok") else result.get("error"),
        )
        return status, result

    async def _fill(self, entry_id: str, field_name: str) -> tuple[int, dict]:
        try:
            async with asyncio.timeout(9), self._lock:
                entries = load_vault()
                if entries is None:
                    return credential_error(503, "vault_unavailable")
                entry = next((entry for entry in entries if entry.id == entry_id), None)
                if entry is None:
                    return credential_error(404, "not_found")
                browser = None
                if self._browser_getter is not None:
                    with suppress(Exception):
                        browser = await asyncio.wait_for(
                            self._browser_getter(),
                            timeout=CDP_CONNECT_TIMEOUT_MS / 1000.0,
                        )
                if browser is not None:
                    # Borrowed browser is owned by BrowserSessionManager; never close it here.
                    return await _fill_field(browser, entry, field_name)
                async with _connect_browser() as browser:
                    return await _fill_field(browser, entry, field_name)
        except Exception as exc:
            # Playwright exceptions can include the value passed to fill().
            return credential_error(500, "fill_failed", exception=type(exc).__name__)
