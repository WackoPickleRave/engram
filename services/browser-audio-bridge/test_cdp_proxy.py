"""Unit and integration tests for services/browser-audio-bridge/cdp_proxy.py."""

from __future__ import annotations

import json
import unittest

import aiohttp
from aiohttp import WSMsgType, web

from cdp_proxy import create_cdp_proxy_app, rewrite_cdp_payload


class TestCdpProxy(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self.received_requests: list[dict[str, object]] = []

        async def mock_json_version(req: web.Request) -> web.Response:
            self.received_requests.append(
                {
                    "method": req.method,
                    "path": str(req.rel_url),
                    "host": req.headers.get("Host"),
                }
            )
            port = req.app["upstream_port"]
            return web.json_response(
                {
                    "Browser": "Chrome/130.0",
                    "webSocketDebuggerUrl": f"ws://127.0.0.1:{port}/devtools/browser/uuid-1",
                }
            )

        async def mock_json_list(req: web.Request) -> web.Response:
            self.received_requests.append(
                {
                    "method": req.method,
                    "path": str(req.rel_url),
                    "host": req.headers.get("Host"),
                }
            )
            port = req.app["upstream_port"]
            return web.json_response(
                [
                    {
                        "id": "page-1",
                        "webSocketDebuggerUrl": f"ws://127.0.0.1:{port}/devtools/page/page-1",
                        "devtoolsFrontendUrl": (
                            f"/devtools/inspector.html?ws=127.0.0.1:{port}/devtools/page/page-1"
                        ),
                    }
                ]
            )

        async def mock_json_new(req: web.Request) -> web.Response:
            body = await req.text()
            self.received_requests.append(
                {
                    "method": req.method,
                    "path": str(req.rel_url),
                    "host": req.headers.get("Host"),
                    "body": body,
                }
            )
            return web.json_response({"id": "new-tab"}, status=201)

        async def mock_ws(req: web.Request) -> web.WebSocketResponse:
            self.received_requests.append(
                {
                    "method": "WS",
                    "path": str(req.rel_url),
                    "host": req.headers.get("Host"),
                }
            )
            ws = web.WebSocketResponse(max_msg_size=0)
            await ws.prepare(req)
            async for msg in ws:
                if msg.type == WSMsgType.TEXT:
                    await ws.send_str(f"echo:{msg.data}")
                elif msg.type == WSMsgType.BINARY:
                    await ws.send_bytes(b"bin:" + msg.data)
            return ws

        upstream_app = web.Application()
        upstream_app.router.add_get("/json/version", mock_json_version)
        upstream_app.router.add_get("/json/list", mock_json_list)
        upstream_app.router.add_put("/json/new", mock_json_new)
        upstream_app.router.add_get("/devtools/{tail:.*}", mock_ws)

        self.upstream_runner = web.AppRunner(upstream_app, access_log=None)
        await self.upstream_runner.setup()
        upstream_site = web.TCPSite(self.upstream_runner, "127.0.0.1", 0)
        await upstream_site.start()
        self.upstream_port = upstream_site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]
        upstream_app["upstream_port"] = self.upstream_port

        proxy_app = create_cdp_proxy_app(
            upstream_host="127.0.0.1",
            upstream_port=self.upstream_port,
            default_public_host="browser-audio-bridge:9222",
        )
        self.proxy_runner = web.AppRunner(proxy_app, access_log=None)
        await self.proxy_runner.setup()
        proxy_site = web.TCPSite(self.proxy_runner, "127.0.0.1", 0)
        await proxy_site.start()
        self.proxy_port = proxy_site._server.sockets[0].getsockname()[1]  # type: ignore[union-attr]

    async def asyncTearDown(self) -> None:
        await self.proxy_runner.cleanup()
        await self.upstream_runner.cleanup()

    def test_rewrite_cdp_payload_nested(self) -> None:
        payload = [
            {
                "webSocketDebuggerUrl": "ws://127.0.0.1:9223/devtools/page/1",
                "devtoolsFrontendUrl": "/devtools/inspector.html?ws=localhost:9223/devtools/page/1",
                "other": "ws://127.0.0.1:9223/keep-untouched",
            }
        ]
        rewritten = rewrite_cdp_payload(payload, "127.0.0.1:9223", "browser-audio-bridge:9222")
        self.assertEqual(
            rewritten[0]["webSocketDebuggerUrl"],
            "ws://browser-audio-bridge:9222/devtools/page/1",
        )
        self.assertEqual(
            rewritten[0]["devtoolsFrontendUrl"],
            "/devtools/inspector.html?ws=browser-audio-bridge:9222/devtools/page/1",
        )
        self.assertEqual(rewritten[0]["other"], "ws://127.0.0.1:9223/keep-untouched")

    async def test_http_proxy_host_header_and_json_rewriting(self) -> None:
        async with aiohttp.ClientSession() as client:
            async with client.get(
                f"http://127.0.0.1:{self.proxy_port}/json/version",
                headers={"Host": "browser-audio-bridge:9222"},
            ) as resp:
                self.assertEqual(resp.status, 200)
                data = json.loads(await resp.text())
                self.assertEqual(
                    data["webSocketDebuggerUrl"],
                    "ws://browser-audio-bridge:9222/devtools/browser/uuid-1",
                )

            async with client.get(
                f"http://127.0.0.1:{self.proxy_port}/json/list",
                headers={"Host": "browser-audio-bridge:9222"},
            ) as resp:
                self.assertEqual(resp.status, 200)
                items = json.loads(await resp.text())
                self.assertEqual(
                    items[0]["webSocketDebuggerUrl"],
                    "ws://browser-audio-bridge:9222/devtools/page/page-1",
                )
                self.assertIn(
                    "ws=browser-audio-bridge:9222/devtools/page/page-1",
                    items[0]["devtoolsFrontendUrl"],
                )

            async with client.put(
                f"http://127.0.0.1:{self.proxy_port}/json/new?https://example.com",
                headers={"Host": "browser-audio-bridge:9222"},
                data=b"payload",
            ) as resp:
                self.assertEqual(resp.status, 201)
                self.assertEqual(json.loads(await resp.text())["id"], "new-tab")

        self.assertEqual(self.received_requests[0]["host"], f"127.0.0.1:{self.upstream_port}")
        self.assertEqual(self.received_requests[2]["method"], "PUT")
        self.assertEqual(self.received_requests[2]["path"], "/json/new?https://example.com")
        self.assertEqual(self.received_requests[2]["body"], "payload")

    async def test_websocket_bidirectional_proxy(self) -> None:
        async with aiohttp.ClientSession() as client:
            async with client.ws_connect(
                f"ws://127.0.0.1:{self.proxy_port}/devtools/browser/uuid-1?x=1",
                headers={"Host": "browser-audio-bridge:9222"},
            ) as ws:
                await ws.send_str('{"id":1,"method":"Browser.getVersion"}')
                text_reply = await ws.receive_str()
                self.assertEqual(text_reply, 'echo:{"id":1,"method":"Browser.getVersion"}')

                await ws.send_bytes(b"\x01\x02")
                bin_reply = await ws.receive_bytes()
                self.assertEqual(bin_reply, b"bin:\x01\x02")

        ws_req = [r for r in self.received_requests if r["method"] == "WS"][0]
        self.assertEqual(ws_req["host"], f"127.0.0.1:{self.upstream_port}")
        self.assertEqual(ws_req["path"], "/devtools/browser/uuid-1?x=1")

    async def test_websocket_large_payload_over_4mib(self) -> None:
        large_text = "A" * (5 * 1024 * 1024 + 128)
        async with aiohttp.ClientSession() as client:
            async with client.ws_connect(
                f"ws://127.0.0.1:{self.proxy_port}/devtools/page/large-1",
                headers={"Host": "browser-audio-bridge:9222"},
                max_msg_size=0,
            ) as ws:
                await ws.send_str(large_text)
                reply = await ws.receive_str()
                self.assertEqual(len(reply), len("echo:") + len(large_text))
                self.assertTrue(reply.startswith("echo:AAAA"))
                self.assertIsNone(ws.close_code)


if __name__ == "__main__":
    unittest.main()
