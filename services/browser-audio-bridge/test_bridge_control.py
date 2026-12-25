"""Unit tests for browser-audio-bridge CDP controls, tab selection, and metadata."""

from __future__ import annotations

import asyncio
import logging
import os
import tempfile
import unittest
from collections import deque
from pathlib import Path
from unittest import mock

from aiohttp.test_utils import AioHTTPTestCase, TestClient, TestServer

import bridge_server


class _FakeKeyboard:
    def __init__(self) -> None:
        self.pressed: list[str] = []

    async def press(self, key: str) -> None:
        self.pressed.append(key)


class _FakePage:
    def __init__(
        self,
        url: str,
        *,
        has_media: bool = False,
        playing: bool = False,
        title: str = "",
        doc_title: str = "",
        artist: str = "",
        closed: bool = False,
        next_button: bool = True,
    ) -> None:
        self.url = url
        self.has_media = has_media
        self.playing = playing
        self.title = title
        self.doc_title = doc_title
        self.artist = artist
        self._closed = closed
        self.next_button = next_button
        self.keyboard = _FakeKeyboard()
        self.calls: list[str] = []

    def is_closed(self) -> bool:
        return self._closed

    async def evaluate(self, script: str, arg=None):
        if "navigator.mediaSession" in script:
            return {
                "has_media": self.has_media,
                "playing": self.playing,
                "paused": (not self.playing) if self.has_media else None,
                "title": self.title,
                "artist": self.artist,
                "doc_title": self.doc_title,
            }
        if "el.pause()" in script:
            self.calls.append("pause")
            if self.has_media:
                self.playing = False
                return True
            return False
        if "primary.play()" in script:
            self.calls.append("resume")
            if self.has_media:
                self.playing = True
                return True
            return False
        if "el.click()" in script:
            self.calls.append(f"click:{arg}")
            return self.next_button
        return None


class _FakeContext:
    def __init__(self, pages: list[_FakePage]) -> None:
        self.pages = pages


class _FakeBrowser:
    def __init__(self, contexts: list[_FakeContext]) -> None:
        self.contexts = contexts

    def is_connected(self) -> bool:
        return True


class BridgeControlTests(AioHTTPTestCase):
    def setUp(self) -> None:
        cdp_patch = mock.patch.dict(os.environ, {"BROWSER_CDP_PROXY_ENABLED": "0"})
        cdp_patch.start()
        self.addCleanup(cdp_patch.stop)
        super().setUp()

    async def get_application(self):
        async def ok_pulse():
            return True, "engram_browser.monitor active"

        async def active_sink_inputs():
            return 1

        self.mgr = bridge_server.BrowserSessionManager(
            pulse_checker=ok_pulse,
            pulse_sink_inputs_checker=active_sink_inputs,
        )
        self.blank_page = _FakePage("about:blank")
        self.paused_page = _FakePage(
            "https://soundcloud.com/artist/mix",
            has_media=True,
            playing=False,
            doc_title="Chill Mix - SoundCloud",
        )
        self.playing_page = _FakePage(
            "https://www.youtube.com/watch?v=abc",
            has_media=True,
            playing=True,
            title="Actual Track",
            artist="Real Artist",
            doc_title="Actual Track - YouTube",
        )
        self.mgr._browser = _FakeBrowser(
            [
                _FakeContext([self.blank_page, self.paused_page]),
                _FakeContext([self.playing_page]),
            ]
        )
        self.mgr._active_streams = 1
        return bridge_server.create_app(manager=self.mgr)

    async def test_title_cleanup(self):
        self.assertEqual(
            bridge_server.clean_media_title("", "Lo-Fi Beats - YouTube"),
            "Lo-Fi Beats",
        )
        self.assertEqual(
            bridge_server.clean_media_title("", "Ambient Mix — YouTube Music"),
            "Ambient Mix",
        )
        self.assertEqual(
            bridge_server.clean_media_title("MediaSession Title", "Ignored - YouTube"),
            "MediaSession Title",
        )

    async def test_status_picks_playing_tab_and_metadata(self):
        resp = await self.client.request("GET", "/status")
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["has_media"])
        self.assertFalse(data["media_paused"])
        self.assertEqual(data["media_title"], "Actual Track")
        self.assertEqual(data["media_artist"], "Real Artist")
        self.assertEqual(data["active_url"], "https://www.youtube.com/watch?v=abc")

    async def test_control_pause_resume_toggle_next_previous_and_invalid(self):
        # Invalid action -> 400
        resp = await self.client.request(
            "POST", "/session/control", json={"action": "explode"}
        )
        self.assertEqual(resp.status, 400)

        # Pause pauses all media pages
        resp = await self.client.request(
            "POST", "/session/control", json={"action": "pause"}
        )
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertTrue(data["paused"])
        self.assertIn("pause", self.playing_page.calls)
        self.assertIn("pause", self.paused_page.calls)

        # Toggle when paused -> resumes
        resp = await self.client.request(
            "POST", "/session/control", json={"action": "toggle"}
        )
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertFalse(data["paused"])

        # Next / Previous
        resp = await self.client.request(
            "POST", "/session/control", json={"action": "next"}
        )
        self.assertEqual(resp.status, 200)
        self.assertTrue((await resp.json())["ok"])

        self.playing_page.next_button = False
        resp = await self.client.request(
            "POST", "/session/control", json={"action": "previous"}
        )
        self.assertEqual(resp.status, 200)
        self.assertTrue((await resp.json())["ok"])
        self.assertEqual(self.playing_page.keyboard.pressed, ["Shift+P"])

    async def test_pause_and_resume_fallbacks_and_ok_reflects_state(self):
        # Verify JS snippets contain YouTube #movie_player hooks and exclude container div
        self.assertIn("#movie_player", bridge_server._PAUSE_ALL_MEDIA_JS)
        self.assertIn("pauseVideo", bridge_server._PAUSE_ALL_MEDIA_JS)
        self.assertIn("#movie_player", bridge_server._RESUME_PRIMARY_MEDIA_JS)
        self.assertIn("playVideo", bridge_server._RESUME_PRIMARY_MEDIA_JS)
        self.assertIn("YouTube Video Player", bridge_server._CLICK_FIRST_SELECTOR_JS)
        self.assertIn("tp-yt-paper-icon-button", " ".join(bridge_server._PLAY_SELECTORS))
        self.assertIn("tp-yt-paper-icon-button", " ".join(bridge_server._PAUSE_SELECTORS))

        class _StubbornPage(_FakePage):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, **kwargs)
                self.pause_ignores_js = False
                self.resume_ignores_js = False
                self.resume_ignores_click = False
                self.resume_ignores_key = False
                self.brought_to_front = False

            async def bring_to_front(self) -> None:
                self.brought_to_front = True

            async def evaluate(self, script: str, arg=None):
                if "el.pause()" in script and self.pause_ignores_js:
                    self.calls.append("pause")
                    return True
                if "primary.play()" in script and self.resume_ignores_js:
                    self.calls.append("resume")
                    return False
                if "el.click()" in script:
                    self.calls.append(f"click:{arg}")
                    if arg and any("Pause" in s for s in arg) and self.pause_ignores_js:
                        self.playing = False
                        return True
                    if arg and any("Play" in s for s in arg):
                        if not self.resume_ignores_click:
                            self.playing = True
                            return True
                        return False
                    return self.next_button
                return await super().evaluate(script, arg)

        class _StubbornKeyboard(_FakeKeyboard):
            def __init__(self, page: _StubbornPage) -> None:
                super().__init__()
                self.page = page

            async def press(self, key: str) -> None:
                await super().press(key)
                if key in {"k", "Space"} and not self.page.resume_ignores_key:
                    self.page.playing = True

        yt_page = _StubbornPage(
            "https://music.youtube.com/watch?v=xyz",
            has_media=True,
            playing=True,
            title="YT Music Track",
        )
        yt_page.keyboard = _StubbornKeyboard(yt_page)
        yt_page.pause_ignores_js = True
        self.mgr._browser = _FakeBrowser([_FakeContext([yt_page])])

        # Pause falls back to clicking pause button when JS pause doesn't stop playback
        resp = await self.client.request("POST", "/session/control", json={"action": "pause"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertTrue(data["paused"])
        self.assertTrue(any(c.startswith("click:") for c in yt_page.calls))

        # Resume falls back to key 'k' on music.youtube.com when JS play and button click fail
        yt_page.resume_ignores_js = True
        yt_page.resume_ignores_click = True
        resp = await self.client.request("POST", "/session/control", json={"action": "resume"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(yt_page.brought_to_front)
        self.assertTrue(data["ok"])
        self.assertFalse(data["paused"])
        self.assertEqual(yt_page.keyboard.pressed, ["MediaPlayPause", "k"])

        # If even key press fails to resume, ok must be False
        yt_page.playing = False
        yt_page.resume_ignores_key = True
        resp = await self.client.request("POST", "/session/control", json={"action": "resume"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertFalse(data["ok"])
        self.assertTrue(data["paused"])

        # Non-YouTube site uses 'Space' key fallback
        other_page = _StubbornPage(
            "https://soundcloud.com/artist/track",
            has_media=True,
            playing=False,
        )
        other_page.keyboard = _StubbornKeyboard(other_page)
        other_page.resume_ignores_js = True
        other_page.resume_ignores_click = True
        self.mgr._browser = _FakeBrowser([_FakeContext([other_page])])
        resp = await self.client.request("POST", "/session/control", json={"action": "resume"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertEqual(other_page.keyboard.pressed, ["MediaPlayPause", "Space"])

    async def test_stream_ended_age_and_stop_pause_fallbacks(self) -> None:
        # Verify release_stream tracks last_stream_ended_age_sec for Station-to-browser sync
        resp = await self.client.request("GET", "/status")
        st_streaming = await resp.json()
        self.assertTrue(st_streaming["streaming"])
        self.assertIsNone(st_streaming["last_stream_ended_age_sec"])

        self.mgr.release_stream()
        resp = await self.client.request("GET", "/status")
        st_ended = await resp.json()
        self.assertFalse(st_ended["streaming"])
        self.assertIsNotNone(st_ended["last_stream_ended_age_sec"])
        self.assertLess(st_ended["last_stream_ended_age_sec"], 2.0)

        # /session/stop must also pause stubborn players via fallbacks when self._page is None
        class _StubbornStopPage(_FakePage):
            async def evaluate(self, script: str, arg=None):
                if "el.pause()" in script:
                    self.calls.append("pause")
                    return True
                if "el.click()" in script:
                    self.calls.append(f"click:{arg}")
                    if arg and any("Pause" in s for s in arg):
                        self.playing = False
                        return True
                    return False
                return await super().evaluate(script, arg)

        stubborn_stop = _StubbornStopPage(
            "https://music.yandex.ru/home",
            has_media=True,
            playing=True,
            title="Yandex Track",
        )
        self.mgr._browser = _FakeBrowser([_FakeContext([stubborn_stop])])
        self.mgr._page = None
        resp = await self.client.request("POST", "/session/stop")
        self.assertEqual(resp.status, 200)
        self.assertFalse(stubborn_stop.playing)
        self.assertTrue(any(c.startswith("click:") for c in stubborn_stop.calls))

    async def test_iframe_inspection_pause_keyboard_fallback_and_cast_status(self) -> None:
        class _FakeFrame:
            def __init__(self, *, has_media: bool = False, playing: bool = False, title: str = "", detached: bool = False) -> None:
                self.has_media = has_media
                self.playing = playing
                self.title = title
                self._detached = detached

            def is_detached(self) -> bool:
                return self._detached

            async def evaluate(self, script: str, arg=None):
                if "doc_title" in script:
                    return {
                        "has_media": self.has_media,
                        "playing": self.playing,
                        "paused": (not self.playing) if self.has_media else None,
                        "title": self.title,
                        "artist": "",
                        "doc_title": "",
                    }
                if "el.pause()" in script:
                    self.playing = False
                    return True
                if "el.click()" in script:
                    return False
                return None

        class _IframeHostPage:
            def __init__(self, url: str, frames: list[_FakeFrame]) -> None:
                self.url = url
                self.frames = frames
                self.main_frame = None
                self.keyboard = _FakeKeyboard()

            def is_closed(self) -> bool:
                return False

            async def evaluate(self, script: str, arg=None):
                if "doc_title" in script:
                    return {
                        "has_media": False,
                        "playing": False,
                        "paused": None,
                        "title": "",
                        "artist": "",
                        "doc_title": "",
                    }
                if "el.click()" in script:
                    return False
                return None

        child = _FakeFrame(has_media=True, playing=True, title="Iframe Video")
        detached_child = _FakeFrame(has_media=True, playing=True, title="Detached", detached=True)
        host_page = _IframeHostPage("https://example.com/embed", [child, detached_child])
        self.mgr._browser = _FakeBrowser([_FakeContext([host_page])])

        # /status inspects child iframe and exposes cast_active / cast_audio_output
        resp = await self.client.request("GET", "/status")
        self.assertEqual(resp.status, 200)
        st = await resp.json()
        self.assertTrue(st["has_media"])
        self.assertFalse(st["media_paused"])
        self.assertEqual(st["media_title"], "Iframe Video")
        self.assertIn("cast_active", st)
        self.assertIn("cast_audio_output", st)
        self.assertFalse(st["cast_active"])
        self.assertEqual(st["cast_audio_output"], "station")

        # /session/control pause pauses media inside child iframe
        resp = await self.client.request("POST", "/session/control", json={"action": "pause"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertTrue(data["paused"])
        self.assertFalse(child.playing)

        # Opaque player (has_media=False) with matching pause selector clicks selector, never presses Space/k, returns ok=True
        class _OpaqueClickablePage(_IframeHostPage):
            def __init__(self, url: str) -> None:
                super().__init__(url, [])
                self.clicked = False

            async def evaluate(self, script: str, arg=None):
                if "el.click()" in script:
                    self.clicked = True
                    return True
                return await super().evaluate(script, arg)

        opaque_clickable = _OpaqueClickablePage("https://example.com/opaque-player")
        self.mgr._browser = _FakeBrowser([_FakeContext([opaque_clickable])])
        resp = await self.client.request("POST", "/session/control", json={"action": "pause"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertTrue(opaque_clickable.clicked)
        self.assertEqual(opaque_clickable.keyboard.pressed, [])

        # Plain non-media page (has_media=False) without matching selector never presses Space/k and returns ok=False
        opaque_plain = _IframeHostPage("https://music.youtube.com/watch?v=opaque", [])
        self.mgr._browser = _FakeBrowser([_FakeContext([opaque_plain])])
        resp = await self.client.request("POST", "/session/control", json={"action": "pause"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertFalse(data["ok"])
        self.assertEqual(opaque_plain.keyboard.pressed, [])

        # Stubborn playing media (has_media=True, paused=False) that ignores el.pause() and selector click uses keyboard fallback
        class _StubbornPausePage(_IframeHostPage):
            def __init__(self, url: str) -> None:
                super().__init__(url, [])
                self.playing = True

            async def evaluate(self, script: str, arg=None):
                if "doc_title" in script:
                    return {
                        "has_media": True,
                        "playing": self.playing,
                        "paused": not self.playing,
                        "title": "Stubborn",
                        "artist": "",
                        "doc_title": "",
                    }
                if "el.pause()" in script or "el.click()" in script:
                    return False
                return None

        class _PauseKeyboard(_FakeKeyboard):
            def __init__(self, page: _StubbornPausePage) -> None:
                super().__init__()
                self.page = page

            async def press(self, key: str) -> None:
                await super().press(key)
                self.page.playing = False

        stubborn_yt = _StubbornPausePage("https://music.youtube.com/watch?v=stubborn")
        stubborn_yt.keyboard = _PauseKeyboard(stubborn_yt)
        self.mgr._browser = _FakeBrowser([_FakeContext([stubborn_yt])])
        resp = await self.client.request("POST", "/session/control", json={"action": "pause"})
        self.assertEqual(resp.status, 200)
        data = await resp.json()
        self.assertTrue(data["ok"])
        self.assertTrue(data["paused"])
        self.assertEqual(stubborn_yt.keyboard.pressed, ["MediaPlayPause"])

    async def test_pulse_sink_inputs_parsing_and_status_audio_activity(self) -> None:
        sinks_out = "0\tauto_null\tmodule-null-sink.c\ts16le 2ch 44100Hz\tIDLE\n1\tengram_browser\tmodule-null-sink.c\ts16le 2ch 48000Hz\tRUNNING\n"
        inputs_out = (
            "Sink Input #10\n"
            "\tSink: 1\n"
            "\tCorked: no\n"
            "\tMute: no\n"
            "Sink Input #11\n"
            "\tSink: 1\n"
            "\tCorked: yes\n"
            "\tMute: no\n"
            "Sink Input #12\n"
            "\tSink: 0\n"
            "\tCorked: no\n"
            "\tMute: no\n"
        )
        self.assertEqual(
            bridge_server.parse_active_pulse_sink_inputs(sinks_out, inputs_out, "engram_browser"),
            1,
        )
        corked_only = "Sink Input #11\n\tSink: 1\n\tCorked: yes\n"
        self.assertEqual(
            bridge_server.parse_active_pulse_sink_inputs(sinks_out, corked_only, "engram_browser"),
            0,
        )
        self.assertEqual(
            bridge_server.parse_active_pulse_sink_inputs(sinks_out, "", "engram_browser"),
            0,
        )
        # Missing target sink with active sink-input on a foreign sink must return 0
        foreign_sinks_only = "0\tauto_null\tmodule-null-sink.c\ts16le 2ch 44100Hz\tRUNNING\n"
        foreign_input = "Sink Input #12\n\tSink: 0\n\tCorked: no\n\tMute: no\n"
        self.assertEqual(
            bridge_server.parse_active_pulse_sink_inputs(
                foreign_sinks_only, foreign_input, "engram_browser"
            ),
            0,
        )
        self.assertEqual(
            bridge_server.parse_active_pulse_sink_inputs("", foreign_input, "engram_browser"),
            0,
        )

        # default_pulse_sink_inputs_checker must return None when `pactl list short sinks` fails
        class _FakeProc:
            def __init__(self, returncode: int, stdout: bytes) -> None:
                self.returncode = returncode
                self._stdout = stdout

            async def communicate(self):
                return self._stdout, b""

        async def _fake_exec(_bin: str, *args: str, **_kwargs):
            if args == ("list", "short", "sinks"):
                return _FakeProc(1, b"")
            return _FakeProc(0, foreign_input.encode("utf-8"))

        with (
            mock.patch("bridge_server.shutil.which", return_value="/usr/bin/pactl"),
            mock.patch("bridge_server.asyncio.create_subprocess_exec", side_effect=_fake_exec),
        ):
            self.assertIsNone(await bridge_server.default_pulse_sink_inputs_checker())

        # WebAudio / iframe page: DOM has_media=False, but PulseAudio reports 1 active sink-input -> audio_active=True
        opaque_page = _FakePage("https://example.com/webaudio", has_media=False, playing=False)
        self.mgr._browser = _FakeBrowser([_FakeContext([opaque_page])])
        self.mgr._pulse_sink_inputs_checker = lambda: asyncio.sleep(0, result=1)
        resp = await self.client.request("GET", "/status")
        self.assertEqual(resp.status, 200)
        st = await resp.json()
        self.assertFalse(st["has_media"])
        self.assertEqual(st["pulse_active_sink_inputs"], 1)
        self.assertTrue(st["audio_active"])

        # Silent / paused: 0 sink-inputs and no DOM playing -> audio_active=False
        self.mgr._pulse_sink_inputs_checker = lambda: asyncio.sleep(0, result=0)
        resp = await self.client.request("GET", "/status")
        st = await resp.json()
        self.assertEqual(st["pulse_active_sink_inputs"], 0)
        self.assertFalse(st["audio_active"])

        # Probe unavailable on opaque page -> audio_active=None (conservative)
        self.mgr._pulse_sink_inputs_checker = lambda: asyncio.sleep(0, result=None)
        resp = await self.client.request("GET", "/status")
        st = await resp.json()
        self.assertIsNone(st["pulse_active_sink_inputs"])
        self.assertIsNone(st["audio_active"])

    async def test_audio_stream_ffmpeg_commands_endpoints_and_limits(self) -> None:
        flac_cmd = bridge_server.build_audio_stream_ffmpeg_cmd(
            "/usr/bin/ffmpeg", "engram_browser.monitor", "flac"
        )
        self.assertEqual(
            flac_cmd,
            [
                "/usr/bin/ffmpeg",
                "-hide_banner",
                "-loglevel",
                "warning",
                "-thread_queue_size",
                "512",
                "-f",
                "pulse",
                "-fragment_size",
                "3840",
                "-i",
                "engram_browser.monitor",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-c:a",
                "flac",
                "-compression_level",
                "0",
                "-frame_size",
                "1152",
                "-flush_packets",
                "1",
                "-f",
                "flac",
                "pipe:1",
            ],
        )

        mp3_cmd = bridge_server.build_audio_stream_ffmpeg_cmd(
            "/usr/bin/ffmpeg", "engram_browser.monitor", "mp3"
        )
        self.assertEqual(
            mp3_cmd,
            [
                "/usr/bin/ffmpeg",
                "-hide_banner",
                "-loglevel",
                "warning",
                "-thread_queue_size",
                "512",
                "-f",
                "pulse",
                "-fragment_size",
                "3840",
                "-i",
                "engram_browser.monitor",
                "-ac",
                "2",
                "-ar",
                "48000",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "192k",
                "-write_xing",
                "0",
                "-flush_packets",
                "1",
                "-f",
                "mp3",
                "pipe:1",
            ],
        )
        self.assertNotIn("-reservoir", mp3_cmd)

        # End-to-end /stream.flac and /stream.mp3 with stub ffmpeg and max_streams enforcement
        with tempfile.TemporaryDirectory() as tmp:
            args_log = Path(tmp) / "ffmpeg_args.txt"
            stub_ffmpeg = Path(tmp) / "ffmpeg"
            stub_ffmpeg.write_text(
                f"#!/bin/sh\n"
                f"printf '%s\\n' \"$@\" > {args_log}\n"
                f"printf 'fLaC-stub-audio-bytes'\n",
                encoding="utf-8",
            )
            stub_ffmpeg.chmod(0o755)

            mgr = bridge_server.BrowserSessionManager(
                max_streams=1,
                pulse_checker=lambda: asyncio.sleep(0, result=(True, "ok")),
                pulse_sink_inputs_checker=lambda: asyncio.sleep(0, result=0),
                auto_start_browser=False,
            )
            app = bridge_server.create_app(manager=mgr)
            with mock.patch("bridge_server.shutil.which", return_value=str(stub_ffmpeg)):
                async with TestClient(TestServer(app)) as client:
                    resp = await client.get("/stream.flac")
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.headers.get("Content-Type"), "audio/flac")
                    self.assertEqual(resp.headers.get("Cache-Control"), "no-store")
                    body = await resp.read()
                    self.assertEqual(body, b"fLaC-stub-audio-bytes")
                    self.assertEqual(mgr.active_streams, 0)
                    recorded = args_log.read_text(encoding="utf-8").splitlines()
                    self.assertIn("-compression_level", recorded)
                    self.assertIn("1152", recorded)

                    resp_mp3 = await client.get("/stream.mp3")
                    self.assertEqual(resp_mp3.status, 200)
                    self.assertEqual(resp_mp3.headers.get("Content-Type"), "audio/mpeg")
                    self.assertEqual(resp_mp3.headers.get("Cache-Control"), "no-store")
                    await resp_mp3.read()
                    recorded_mp3 = args_log.read_text(encoding="utf-8").splitlines()
                    self.assertIn("-write_xing", recorded_mp3)
                    self.assertNotIn("-reservoir", recorded_mp3)

                    # Max streams limit (429)
                    self.assertTrue(mgr.try_acquire_stream())
                    try:
                        resp_429 = await client.get("/stream.flac")
                        self.assertEqual(resp_429.status, 429)
                    finally:
                        mgr.release_stream()

    async def test_ffmpeg_stderr_warning_logging_filtering_and_rate_limit(self) -> None:
        reader = asyncio.StreamReader()
        lines = [
            b"Guessed Channel Layout for Input Stream #0.0 : stereo\n",
            b"[flac @ 0x1] unable to rewrite FLAC header.\n",
            b"[pulse @ 0x1] Thread message queue blocking; consider raising thread_queue_size\n",
            b"[pulse @ 0x1] Buffer overrun 1\n",
            b"[pulse @ 0x1] Buffer overrun 2\n",
            b"[pulse @ 0x1] Buffer overrun 3\n",
            b"[pulse @ 0x1] Buffer overrun 4\n",
        ]
        for line in lines:
            reader.feed_data(line)
        reader.feed_eof()

        tail: deque[str] = deque(maxlen=16)
        with self.assertLogs("browser_audio_bridge", level=logging.WARNING) as cm:
            await bridge_server._drain_stderr(
                reader,
                tail,
                label="ffmpeg-flac",
                log_warnings=True,
                rate_limit_window_sec=60.0,
                rate_limit_burst=2,
            )

        joined = "\n".join(cm.output)
        self.assertNotIn("Guessed Channel Layout", joined)
        self.assertNotIn("unable to rewrite FLAC header", joined)
        self.assertIn("Thread message queue blocking", joined)
        self.assertIn("Buffer overrun 1", joined)
        self.assertNotIn("Buffer overrun 4", joined)
        self.assertIn("suppressed 3 warning/error lines", joined)

    def test_entrypoint_disables_suspend_on_idle_and_pins_null_sink_format(self) -> None:
        entrypoint = (Path(__file__).resolve().parent / "entrypoint.sh").read_text(encoding="utf-8")
        self.assertIn("pactl unload-module module-suspend-on-idle", entrypoint)
        self.assertIn("module-null-sink", entrypoint)
        self.assertIn("rate=48000", entrypoint)
        self.assertIn("channels=2", entrypoint)
        self.assertIn("format=s16le", entrypoint)

    def test_inspect_page_js_fast_path_and_config_yaml_gpu_mappings(self) -> None:
        import config_yaml

        js = bridge_server._INSPECT_PAGE_JS
        self.assertIn("document.querySelectorAll('video, audio')", js)
        self.assertIn("if (!domPlaying && msState !== 'playing')", js)
        self.assertLess(
            js.index("document.querySelectorAll('video, audio')"),
            js.index("document.querySelectorAll('*')"),
        )

        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "media:\n"
                "  browser_bridge:\n"
                "    gpu: disabled\n"
                "    cast_encoder: libx264\n",
                encoding="utf-8",
            )
            values, _ = config_yaml.resolve_bridge_yaml_values({"ENGRAM_CONFIG": str(cfg)})
            self.assertEqual(values["BROWSER_GPU"], "disabled")
            self.assertEqual(values["BROWSER_CAST_ENCODER"], "libx264")


if __name__ == "__main__":
    unittest.main()
