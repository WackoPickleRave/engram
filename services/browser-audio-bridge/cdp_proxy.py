"""Lightweight HTTP + WebSocket reverse proxy for Chromium CDP.

Chromium ignores `--remote-debugging-address=0.0.0.0` in modern builds and binds
only to `127.0.0.1` while rejecting non-loopback `Host` headers. This module
exposes `0.0.0.0:9222` to the internal Docker network, forwards requests to
Chromium on `127.0.0.1:9223` with `Host: 127.0.0.1:9223`, rewrites
`webSocketDebuggerUrl` / `devtoolsFrontendUrl` in `/json*` responses, and
proxies `/devtools/*` WebSocket connections bidirectionally.
"""

from __future__ import annotations

import asyncio
import json
import logging
from contextlib import suppress
from typing import Any

import aiohttp
from aiohttp import WSMsgType, web

logger = logging.getLogger("browser_audio_bridge.cdp_proxy")

_HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
        "host",
        "content-length",
    }
)


def rewrite_cdp_payload(data: Any, upstream_netloc: str, public_netloc: str) -> Any:
    """Recursively rewrite CDP WebSocket/DevTools URLs in JSON payloads."""
    if isinstance(data, list):
        return [rewrite_cdp_payload(item, upstream_netloc, public_netloc) for item in data]
    if isinstance(data, dict):
        out: dict[str, Any] = {}
        for key, value in data.items():
            if key in {"webSocketDebuggerUrl", "devtoolsFrontendUrl"} and isinstance(value, str):
                rewritten = value.replace(upstream_netloc, public_netloc)
                if upstream_netloc.startswith("127.0.0.1:"):
                    port = upstream_netloc.split(":", 1)[1]
                    rewritten = rewritten.replace(f"localhost:{port}", public_netloc)
                out[key] = rewritten
            else:
                out[key] = rewrite_cdp_payload(value, upstream_netloc, public_netloc)
        return out
    return data


def rewrite_cdp_json_bytes(body: bytes, upstream_netloc: str, public_netloc: str) -> bytes:
    """Rewrite CDP URLs if `body` is valid JSON, otherwise return `body` unchanged."""
    if not body:
        return body
    try:
        parsed = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return body
    rewritten = rewrite_cdp_payload(parsed, upstream_netloc, public_netloc)
    return json.dumps(rewritten).encode("utf-8")


def create_cdp_proxy_app(
    upstream_host: str = "127.0.0.1",
    upstream_port: int = 9223,
    default_public_host: str = "127.0.0.1:9222",
) -> web.Application:
    """Create an aiohttp app that proxies HTTP and WebSocket CDP traffic."""
    app = web.Application()
    upstream_netloc = f"{upstream_host}:{upstream_port}"

    async def on_startup(application: web.Application) -> None:
        timeout = aiohttp.ClientTimeout(total=30, connect=5)
        application["cdp_session"] = aiohttp.ClientSession(timeout=timeout)

    async def on_cleanup(application: web.Application) -> None:
        session: aiohttp.ClientSession | None = application.get("cdp_session")
        if session is not None and not session.closed:
            await session.close()

    async def handle_ws(req: web.Request) -> web.WebSocketResponse:
        session: aiohttp.ClientSession = req.app["cdp_session"]
        ws_client = web.WebSocketResponse(max_msg_size=0)
        await ws_client.prepare(req)

        target_url = f"ws://{upstream_netloc}{req.rel_url}"
        try:
            async with session.ws_connect(
                target_url,
                headers={"Host": upstream_netloc},
                heartbeat=30.0,
                max_msg_size=0,
            ) as ws_upstream:

                async def client_to_upstream() -> None:
                    async for msg in ws_client:
                        if msg.type == WSMsgType.TEXT:
                            await ws_upstream.send_str(msg.data)
                        elif msg.type == WSMsgType.BINARY:
                            await ws_upstream.send_bytes(msg.data)
                        elif msg.type in {WSMsgType.CLOSE, WSMsgType.CLOSED, WSMsgType.ERROR}:
                            break

                async def upstream_to_client() -> None:
                    async for msg in ws_upstream:
                        if msg.type == WSMsgType.TEXT:
                            await ws_client.send_str(msg.data)
                        elif msg.type == WSMsgType.BINARY:
                            await ws_client.send_bytes(msg.data)
                        elif msg.type in {WSMsgType.CLOSE, WSMsgType.CLOSED, WSMsgType.ERROR}:
                            break

                t_up = asyncio.create_task(client_to_upstream(), name="cdp-ws-c2u")
                t_down = asyncio.create_task(upstream_to_client(), name="cdp-ws-u2c")
                done, pending = await asyncio.wait(
                    {t_up, t_down}, return_when=asyncio.FIRST_COMPLETED
                )
                for task in pending:
                    task.cancel()
                    with suppress(asyncio.CancelledError, Exception):
                        await task
                for task in done:
                    with suppress(asyncio.CancelledError, Exception):
                        await task
        except (aiohttp.ClientError, OSError) as exc:
            logger.warning("CDP WebSocket proxy error for %s: %s", target_url, exc)
        finally:
            if not ws_client.closed:
                with suppress(Exception):
                    await ws_client.close()

        return ws_client

    async def handle_http(req: web.Request) -> web.StreamResponse:
        if web.WebSocketResponse().can_prepare(req).ok:
            return await handle_ws(req)

        session: aiohttp.ClientSession = req.app["cdp_session"]
        target_url = f"http://{upstream_netloc}{req.rel_url}"
        body = await req.read()
        fwd_headers = {
            k: v for k, v in req.headers.items() if k.lower() not in _HOP_BY_HOP_HEADERS
        }
        fwd_headers["Host"] = upstream_netloc

        try:
            async with session.request(
                req.method,
                target_url,
                headers=fwd_headers,
                data=body if body else None,
            ) as resp:
                raw = await resp.read()
                content_type = resp.headers.get("Content-Type", "")
                public_host = req.headers.get("Host") or default_public_host
                if "application/json" in content_type.lower() or req.path.startswith("/json"):
                    raw = rewrite_cdp_json_bytes(raw, upstream_netloc, public_host)
                return web.Response(
                    status=resp.status,
                    body=raw,
                    content_type=resp.content_type,
                )
        except (aiohttp.ClientError, OSError) as exc:
            logger.warning("CDP HTTP proxy error for %s: %s", target_url, exc)
            return web.Response(status=502, text=f"CDP upstream unavailable: {exc}")

    app.on_startup.append(on_startup)
    app.on_cleanup.append(on_cleanup)
    app.router.add_route("*", "/{path:.*}", handle_http)
    return app
