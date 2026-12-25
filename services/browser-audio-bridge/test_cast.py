"""Focused unit tests for Google Cast video-only encoder, discovery, and auth."""

from __future__ import annotations

import asyncio
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from aiohttp.test_utils import AioHTTPTestCase

import bridge_server
import cast_controller


class TestFfmpegCastCommand(unittest.TestCase):
    def test_default_1080p_fmp4_no_audio(self) -> None:
        cmd = cast_controller.build_ffmpeg_cast_command(
            display=":99",
            capture_size=(1920, 1080),
            resolution="1080p",
            fps=30,
            latency_preset="ultra_low",
            transport="fmp4",
            silent_audio_fallback=False,
        )
        joined = " ".join(cmd)
        self.assertIn("-use_wallclock_as_timestamps 1 -probesize 32M -analyzeduration 0 -thread_queue_size 256 -f x11grab", joined)
        self.assertIn("-video_size 1920x1080", joined)
        self.assertIn("-fps_mode cfr", joined)
        self.assertIn("-preset superfast", joined)
        self.assertIn("-tune zerolatency", joined)
        self.assertIn("-bf 0", joined)
        self.assertIn("-b:v 4500k -maxrate 5310k -bufsize 9000k", joined)
        self.assertIn("-an", cmd)
        self.assertIn("-movflags frag_keyframe+empty_moov+default_base_moof", joined)
        self.assertNotIn("faststart", joined)
        self.assertIn("-f mp4 pipe:1", joined)
        self.assertNotIn("-vf", cmd)
        self.assertNotIn("engram_browser.monitor", joined)
        self.assertNotIn("pulse", joined)

    def test_auto_transport_defaults_to_hls(self) -> None:
        self.assertEqual(cast_controller.resolve_cast_transport("auto", "ultra_low"), "hls")
        self.assertEqual(cast_controller.resolve_cast_transport("auto", "balanced"), "hls")
        self.assertEqual(cast_controller.resolve_cast_transport("fmp4", "ultra_low"), "fmp4")

    def test_720p_hls_and_silent_audio_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cmd = cast_controller.build_ffmpeg_cast_command(
                display=":99",
                capture_size=(1920, 1080),
                resolution="720p",
                fps=60,
                latency_preset="compatible",
                transport="auto",
                silent_audio_fallback=True,
                hls_dir=Path(tmp),
            )
            joined = " ".join(cmd)
            self.assertIn("-use_wallclock_as_timestamps 1 -probesize 32M -analyzeduration 0 -thread_queue_size 256 -f x11grab", joined)
            self.assertIn("-vf scale=1280:720", joined)
            self.assertIn("-f hls", joined)
            self.assertIn("-hls_time 4.0", joined)
            self.assertIn("-hls_list_size 6", joined)
            self.assertIn("-hls_delete_threshold 3", joined)
            self.assertIn("-hls_flags delete_segments+independent_segments+omit_endlist+temp_file", joined)
            self.assertIn("-g 240 -keyint_min 240 -sc_threshold 0", joined)
            self.assertIn("-fps_mode cfr", joined)
            self.assertIn("-preset superfast", joined)
            self.assertNotIn("-tune zerolatency", joined)
            self.assertIn("-re -f lavfi -i anullsrc=r=44100:cl=stereo", joined)
            self.assertIn("-c:a aac -b:a 16k -af aresample=async=1:first_pts=0", joined)
            self.assertNotIn("-an", cmd)
            self.assertNotIn("engram_browser.monitor", joined)

    def test_hls_presets_gop_and_libx264_tuning(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for preset, expected_time, expected_gop in (
                ("ultra_low", "2.0", 60),
                ("balanced", "3.0", 90),
                ("compatible", "4.0", 120),
            ):
                cmd = cast_controller.build_ffmpeg_cast_command(
                    capture_size=(1920, 1080),
                    resolution="1080p",
                    fps=30,
                    latency_preset=preset,
                    transport="hls",
                    hls_dir=Path(tmp),
                )
                joined = " ".join(cmd)
                self.assertIn(f"-hls_time {expected_time}", joined)
                self.assertIn("-hls_list_size 6", joined)
                self.assertIn("-hls_delete_threshold 3", joined)
                self.assertIn("temp_file", joined)
                self.assertIn(f"-g {expected_gop} -keyint_min {expected_gop} -sc_threshold 0", joined)
                self.assertNotIn("-tune zerolatency", joined)
                self.assertIn("-bf 0", joined)
                self.assertIn("-preset superfast", joined)
                self.assertIn("-b:v 4500k -maxrate 5310k -bufsize 9000k", joined)

            cmd_720 = cast_controller.build_ffmpeg_cast_command(
                capture_size=(1920, 1080),
                resolution="720p",
                fps=30,
                latency_preset="ultra_low",
                transport="hls",
                hls_dir=Path(tmp),
            )
            self.assertIn("-b:v 2500k -maxrate 3000k -bufsize 5000k", " ".join(cmd_720))

    def test_default_cast_hls_dir_shm_and_fallback(self) -> None:
        with (
            patch.object(Path, "is_dir", return_value=True),
            patch("cast_controller.os.access", return_value=True),
        ):
            self.assertEqual(cast_controller.default_cast_hls_dir(), Path("/dev/shm/engram-cast-hls"))

        with (
            patch.object(Path, "is_dir", return_value=False),
            patch("cast_controller.os.access", return_value=False),
        ):
            self.assertEqual(cast_controller.default_cast_hls_dir(), Path("/tmp/pulse-engram/cast-hls"))

        with (
            patch.object(Path, "is_dir", return_value=True),
            patch("cast_controller.os.access", return_value=False),
        ):
            self.assertEqual(cast_controller.default_cast_hls_dir(), Path("/tmp/pulse-engram/cast-hls"))

    def test_audio_output_station_vs_cast_fmp4_and_hls(self) -> None:
        cmd_station = cast_controller.build_ffmpeg_cast_command(
            capture_size=(1920, 1080),
            resolution="1080p",
            fps=30,
            transport="fmp4",
            audio_output="station",
        )
        joined_station = " ".join(cmd_station)
        self.assertIn("-an", cmd_station)
        self.assertNotIn("pulse", joined_station)
        self.assertNotIn("engram_browser.monitor", joined_station)

        cmd_cast_fmp4 = cast_controller.build_ffmpeg_cast_command(
            capture_size=(1920, 1080),
            resolution="1080p",
            fps=30,
            transport="fmp4",
            audio_output="cast",
        )
        joined_cast_fmp4 = " ".join(cmd_cast_fmp4)
        self.assertIn("-thread_queue_size 1024 -f pulse -i engram_browser.monitor", joined_cast_fmp4)
        self.assertIn("-map 0:v:0 -map 1:a:0 -c:a aac -b:a 128k -ac 2 -ar 48000", joined_cast_fmp4)
        self.assertIn("-f mp4 pipe:1", joined_cast_fmp4)
        self.assertNotIn("-an", cmd_cast_fmp4)

        with tempfile.TemporaryDirectory() as tmp:
            cmd_cast_hls = cast_controller.build_ffmpeg_cast_command(
                capture_size=(1920, 1080),
                resolution="720p",
                fps=30,
                latency_preset="compatible",
                transport="hls",
                audio_output="cast",
                hls_dir=Path(tmp),
            )
            joined_cast_hls = " ".join(cmd_cast_hls)
            self.assertIn("-thread_queue_size 1024 -f pulse -i engram_browser.monitor", joined_cast_hls)
            self.assertIn("-map 0:v:0 -map 1:a:0 -c:a aac -b:a 128k -ac 2 -ar 48000", joined_cast_hls)
            self.assertIn("-f hls", joined_cast_hls)
            self.assertNotIn("-an", cmd_cast_hls)

        with self.assertRaises(ValueError):
            cast_controller.build_ffmpeg_cast_command(audio_output="invalid")

    def test_libx264_threads_cap_and_vaapi_command_generation(self) -> None:
        for cpu_cnt, expected_threads in ((16, "4"), (4, "4"), (2, "2"), (None, "2")):
            with patch("cast_controller.os.cpu_count", return_value=cpu_cnt):
                cmd = cast_controller.build_ffmpeg_cast_command(
                    capture_size=(1920, 1080),
                    resolution="1080p",
                    fps=30,
                    transport="hls",
                    encoder="libx264",
                )
            idx = cmd.index("-threads")
            self.assertEqual(cmd[idx + 1], expected_threads)

        # VA-API 1080p (same size -> no scale_vaapi)
        cmd_vaapi_1080 = cast_controller.build_ffmpeg_cast_command(
            capture_size=(1920, 1080),
            resolution="1080p",
            fps=30,
            latency_preset="ultra_low",
            transport="hls",
            encoder="vaapi",
            vaapi_device="/dev/dri/renderD128",
        )
        joined_1080 = " ".join(cmd_vaapi_1080)
        self.assertIn("-vaapi_device /dev/dri/renderD128", joined_1080)
        self.assertIn("-vf format=nv12,hwupload", joined_1080)
        self.assertNotIn("scale_vaapi", joined_1080)
        self.assertIn("-c:v h264_vaapi -bf 0 -g 60 -fps_mode cfr -profile:v high -level 4.1", joined_1080)
        self.assertIn("-b:v 4500k -maxrate 5310k -bufsize 9000k", joined_1080)
        self.assertNotIn("libx264", cmd_vaapi_1080)
        self.assertNotIn("-threads", cmd_vaapi_1080)
        self.assertNotIn("-preset", cmd_vaapi_1080)

        # VA-API 720p scaled from 1080p
        cmd_vaapi_720 = cast_controller.build_ffmpeg_cast_command(
            capture_size=(1920, 1080),
            resolution="720p",
            fps=30,
            transport="fmp4",
            encoder="h264_vaapi",
            vaapi_device="/dev/dri/renderD129",
        )
        joined_720 = " ".join(cmd_vaapi_720)
        self.assertIn("-vaapi_device /dev/dri/renderD129", joined_720)
        self.assertIn("-vf format=nv12,hwupload,scale_vaapi=w=1280:h=720:format=nv12", joined_720)
        self.assertIn("-c:v h264_vaapi", joined_720)

    def test_resolve_video_encoder_policy_and_probe_cache(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_node = Path(tmp) / "renderD128"
            fake_node.write_text("", encoding="utf-8")
            fake_node.chmod(0o660)
            cast_controller._VAAPI_PROBE_CACHE.pop(str(fake_node), None)
            try:
                with patch("cast_controller.probe_vaapi_h264", return_value=True) as mock_probe:
                    # Forced libx264 never probes VA-API
                    self.assertEqual(
                        cast_controller.resolve_video_encoder("libx264", render_node=str(fake_node)),
                        ("libx264", None),
                    )
                    self.assertFalse(mock_probe.called)

                    # Auto / vaapi picks h264_vaapi when probe succeeds
                    self.assertEqual(
                        cast_controller.resolve_video_encoder("auto", render_node=str(fake_node)),
                        ("h264_vaapi", str(fake_node)),
                    )
                    self.assertEqual(
                        cast_controller.resolve_video_encoder("vaapi", render_node=str(fake_node)),
                        ("h264_vaapi", str(fake_node)),
                    )

                with patch("cast_controller.probe_vaapi_h264", return_value=False):
                    self.assertEqual(
                        cast_controller.resolve_video_encoder("auto", render_node=str(fake_node)),
                        ("libx264", None),
                    )

                # BROWSER_CAST_ENCODER takes precedence over legacy CAST_VIDEO_ENCODER
                with (
                    patch("cast_controller.probe_vaapi_h264", return_value=True),
                    patch.dict(
                        os.environ,
                        {"BROWSER_CAST_ENCODER": "libx264", "CAST_VIDEO_ENCODER": "vaapi"},
                        clear=False,
                    ),
                ):
                    self.assertEqual(
                        cast_controller.resolve_video_encoder(None, render_node=str(fake_node)),
                        ("libx264", None),
                    )
                with (
                    patch("cast_controller.probe_vaapi_h264", return_value=True),
                    patch.dict(
                        os.environ,
                        {"BROWSER_CAST_ENCODER": "", "CAST_VIDEO_ENCODER": "libx264"},
                        clear=False,
                    ),
                ):
                    self.assertEqual(
                        cast_controller.resolve_video_encoder(None, render_node=str(fake_node)),
                        ("libx264", None),
                    )

                # probe_vaapi_h264 uses 256x144 (above hardware encoder minimum frame sizes)
                cast_controller._VAAPI_PROBE_CACHE.pop(str(fake_node), None)
                with (
                    patch("cast_controller.shutil.which", return_value="/usr/bin/ffmpeg"),
                    patch(
                        "cast_controller.subprocess.run",
                        return_value=type("R", (), {"returncode": 0})(),
                    ) as mock_run,
                ):
                    self.assertTrue(cast_controller.probe_vaapi_h264(str(fake_node)))
                    self.assertIn("color=c=black:s=256x144:d=0.1", mock_run.call_args[0][0])
            finally:
                cast_controller._VAAPI_PROBE_CACHE.pop(str(fake_node), None)


class TestDiscoveryAndSafety(unittest.TestCase):
    def test_eureka_and_merge_dedup(self) -> None:
        eureka = cast_controller.parse_eureka_info(
            {
                "name": "Гостиная ТВ",
                "model_name": "Chromecast Ultra",
                "ssdp_udn": "uuid:11111111-2222-3333-4444-555555555555",
            },
            "192.168.1.50",
        )
        eureka["source"] = "tcp_scan"
        mdns = {
            "host": "192.168.1.50",
            "port": 8009,
            "name": "Гостиная ТВ",
            "model": None,
            "uuid": "11111111-2222-3333-4444-555555555555",
            "source": "mdns",
        }
        merged = cast_controller.merge_discovered_devices([mdns], [eureka])
        self.assertEqual(len(merged), 1)
        self.assertEqual(merged[0]["model"], "Chromecast Ultra")
        self.assertEqual(merged[0]["sources"], ["mdns", "tcp_scan"])

    def test_hls_filename_validation(self) -> None:
        self.assertTrue(cast_controller.is_valid_hls_filename("index.m3u8"))
        self.assertTrue(cast_controller.is_valid_hls_filename("seg_00001.ts"))
        self.assertFalse(cast_controller.is_valid_hls_filename("../secret.m3u8"))
        self.assertFalse(cast_controller.is_valid_hls_filename("sub/index.m3u8"))
        self.assertFalse(cast_controller.is_valid_hls_filename("index.mp4"))

    def test_rfc1918_validation(self) -> None:
        self.assertEqual(cast_controller.validate_rfc1918_ip("192.168.1.50"), "192.168.1.50")
        self.assertEqual(cast_controller.validate_rfc1918_ip("10.0.0.5"), "10.0.0.5")
        self.assertEqual(cast_controller.validate_rfc1918_ip("172.16.5.9"), "172.16.5.9")
        for bad in ("127.0.0.1", "169.254.1.1", "8.8.8.8", "localhost"):
            with self.assertRaises(ValueError):
                cast_controller.validate_rfc1918_ip(bad)


class _FakeStdout:
    def __init__(self, data: bytes | list[bytes], *, keep_open: bool = False) -> None:
        self._keep_open = keep_open
        self._q: asyncio.Queue[bytes] = asyncio.Queue()
        if isinstance(data, (bytes, bytearray)):
            if data:
                self._q.put_nowait(bytes(data))
        else:
            for c in data:
                if c:
                    self._q.put_nowait(c)

    def push(self, data: bytes) -> None:
        self._q.put_nowait(data)

    async def read(self, _n: int) -> bytes:
        if not self._q.empty():
            return self._q.get_nowait()
        if not self._keep_open:
            await asyncio.sleep(0.05)
            return b""
        return await self._q.get()


class _FakeStderr:
    def __init__(self, lines: list[bytes] | None = None) -> None:
        self._chunks = list(lines or [])

    async def read(self, _n: int = 4096) -> bytes:
        if self._chunks:
            return self._chunks.pop(0)
        return b""

    async def readline(self) -> bytes:
        if self._chunks:
            return self._chunks.pop(0)
        return b""


class _FakeProc:
    def __init__(
        self,
        fmp4_bytes: bytes | list[bytes] = b"",
        *,
        returncode: int | None = None,
        stderr_lines: list[bytes] | None = None,
        keep_stdout_open: bool = False,
    ) -> None:
        self.pid = 424242
        self.returncode: int | None = returncode
        self.stdout = _FakeStdout(fmp4_bytes, keep_open=keep_stdout_open)
        self.stderr = _FakeStderr(stderr_lines)
        self._exit_event = asyncio.Event()
        if returncode is not None:
            self._exit_event.set()

    def trigger_exit(self, code: int = 1, stderr_line: bytes | None = None) -> None:
        if stderr_line:
            self.stderr._chunks.append(stderr_line)
        self.returncode = code
        self._exit_event.set()

    async def wait(self) -> int:
        await self._exit_event.wait()
        return self.returncode if self.returncode is not None else 0


def _bmff_box(box_type: bytes, payload: bytes) -> bytes:
    size = 8 + len(payload)
    return size.to_bytes(4, "big") + box_type + payload


class TestCastManagerAndAuth(AioHTTPTestCase):
    async def get_application(self):
        self._old_token = os.environ.get("ENGRAM_ADMIN_TOKEN")
        self._old_cdp_proxy = os.environ.get("BROWSER_CDP_PROXY_ENABLED")
        os.environ["ENGRAM_ADMIN_TOKEN"] = "test-secret-token"
        os.environ["BROWSER_CDP_PROXY_ENABLED"] = "0"
        self.cast_mgr = cast_controller.CastManager()
        return bridge_server.create_app(cast_manager=self.cast_mgr)

    async def asyncTearDown(self) -> None:
        await super().asyncTearDown()
        if self._old_token is None:
            os.environ.pop("ENGRAM_ADMIN_TOKEN", None)
        else:
            os.environ["ENGRAM_ADMIN_TOKEN"] = self._old_token
        if self._old_cdp_proxy is None:
            os.environ.pop("BROWSER_CDP_PROXY_ENABLED", None)
        else:
            os.environ["BROWSER_CDP_PROXY_ENABLED"] = self._old_cdp_proxy

    async def test_cast_endpoints_require_auth(self) -> None:
        resp = await self.client.get("/cast/status")
        self.assertEqual(resp.status, 401)

        resp_ok = await self.client.get(
            "/cast/status",
            headers={"Authorization": "Bearer test-secret-token"},
        )
        self.assertEqual(resp_ok.status, 200)
        data = await resp_ok.json()
        self.assertTrue(data["ok"])
        self.assertFalse(data["active"])

    async def test_cast_manager_start_and_stop_killpg(self) -> None:
        ftyp = b"\x00\x00\x00\x0cftypisom"
        moov = b"\x00\x00\x00\x08moov"
        fake_proc = _FakeProc(ftyp + moov)

        async def fake_factory(*_args, **_kwargs):
            return fake_proc

        mgr = cast_controller.CastManager(process_factory=fake_factory)
        with (
            patch.object(mgr, "_launch_cast_playback_sync", return_value=object()),
            patch.object(mgr, "_stop_cast_device_sync", return_value=None),
            patch("cast_controller.os.killpg", side_effect=lambda *_a: fake_proc.trigger_exit(0)) as mock_killpg,
        ):
            st = await mgr.start(
                host="192.168.1.50",
                name="Living Room TV",
                media_url="http://192.168.1.10:18095/cast/abc/stream.mp4",
                transport="fmp4",
            )
            self.assertTrue(st["active"])
            init_seg, q = await mgr.subscribe_fmp4()
            self.assertEqual(init_seg, ftyp + moov)
            mgr.unsubscribe_fmp4(q)

            st_after = await mgr.stop()
            self.assertFalse(st_after["active"])
            self.assertTrue(mock_killpg.called)

    async def test_hls_readiness_wait_succeeds_and_fails_fast(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            hls_dir = Path(tmp) / "hls"
            proc = _FakeProc()
            mgr = cast_controller.CastManager(
                hls_dir=hls_dir,
                hls_ready_timeout_sec=1.5,
                process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=proc),
            )

            async def write_hls_delayed() -> None:
                await asyncio.sleep(0.1)
                hls_dir.mkdir(parents=True, exist_ok=True)
                (hls_dir / "seg_00000.ts").write_bytes(b"\x47" * 188)
                (hls_dir / "index.m3u8").write_text("#EXTM3U\n#EXTINF:0.5,\nseg_00000.ts\n")

            writer_task = asyncio.create_task(write_hls_delayed())
            with (
                patch.object(mgr, "_launch_cast_playback_sync", return_value=object()) as mock_launch,
                patch.object(mgr, "_stop_cast_device_sync", return_value=None),
                patch("cast_controller.os.killpg", side_effect=lambda *_a: proc.trigger_exit(0)),
            ):
                st = await mgr.start(
                    host="192.168.1.50",
                    media_url="http://192.168.1.10:18095/cast/tok/hls/index.m3u8",
                    transport="hls",
                )
                self.assertTrue(st["active"])
                self.assertTrue(mock_launch.called)
                await mgr.stop()
            await writer_task

            # Early ffmpeg exit fails fast with stderr diagnostics
            dead_proc = _FakeProc(returncode=1, stderr_lines=[b"x11grab: cannot open display :99\n"])

            async def dead_factory(*_a, **_kw):
                return dead_proc

            mgr_fail = cast_controller.CastManager(
                hls_dir=hls_dir,
                hls_ready_timeout_sec=2.0,
                process_factory=dead_factory,
            )
            with (
                patch.object(mgr_fail, "_launch_cast_playback_sync") as mock_launch_dead,
                patch("cast_controller.os.killpg"),
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    await mgr_fail.start(
                        host="192.168.1.50",
                        media_url="http://192.168.1.10:18095/cast/tok/hls/index.m3u8",
                        transport="hls",
                    )
                self.assertIn("cannot open display", str(ctx.exception))
                self.assertFalse(mock_launch_dead.called)

            # Timeout when no playlist/segment appears
            timeout_proc = _FakeProc()
            mgr_timeout = cast_controller.CastManager(
                hls_dir=hls_dir,
                hls_ready_timeout_sec=0.15,
                process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=timeout_proc),
            )
            with patch("cast_controller.os.killpg", side_effect=lambda *_a: timeout_proc.trigger_exit(0)):
                with self.assertRaises(RuntimeError) as ctx_to:
                    await mgr_timeout.start(
                        host="192.168.1.50",
                        media_url="http://192.168.1.10:18095/cast/tok/hls/index.m3u8",
                        transport="hls",
                    )
                self.assertIn("not ready", str(ctx_to.exception))

    async def test_fmp4_init_readiness_fails_fast_on_early_exit(self) -> None:
        dead_proc = _FakeProc(b"", returncode=1, stderr_lines=[b"Invalid argument\n"])

        async def dead_factory(*_a, **_kw):
            return dead_proc

        mgr = cast_controller.CastManager(
            fmp4_ready_timeout_sec=1.5,
            process_factory=dead_factory,
        )
        with (
            patch.object(mgr, "_launch_cast_playback_sync") as mock_launch,
            patch("cast_controller.os.killpg"),
        ):
            with self.assertRaises(RuntimeError) as ctx:
                await mgr.start(
                    host="192.168.1.50",
                    media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                    transport="fmp4",
                )
            self.assertIn("Invalid argument", str(ctx.exception))
            self.assertFalse(mock_launch.called)

    async def test_generation_guard_and_disconnect_on_restart_and_switch(self) -> None:
        class _FakeMc:
            def __init__(self) -> None:
                self.stopped = 0

            def stop(self) -> None:
                self.stopped += 1

        class _FakeCast:
            def __init__(self) -> None:
                self.media_controller = _FakeMc()
                self.quit = 0
                self.disconnected = 0

            def quit_app(self) -> None:
                self.quit += 1

            def disconnect(self, timeout: float = 2.0) -> None:
                self.disconnected += 1

        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"head")
        dev1 = _FakeCast()
        dev2 = _FakeCast()
        dev3 = _FakeCast()
        devices = [dev1, dev2, dev3]

        created_procs: list[_FakeProc] = []

        async def proc_factory(*_a, **_kw):
            p = _FakeProc(ftyp + moov)
            created_procs.append(p)
            return p

        mgr = cast_controller.CastManager(process_factory=proc_factory)

        def fake_launch(*_args, **_kwargs):
            return devices.pop(0)

        def fake_killpg(*_args):
            for p in created_procs:
                if p.returncode is None:
                    p.trigger_exit(0)

        with (
            patch.object(mgr, "_launch_cast_playback_sync", side_effect=fake_launch),
            patch("cast_controller.os.killpg", side_effect=fake_killpg),
        ):
            await mgr.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/t1/stream.mp4",
                transport="fmp4",
            )
            gen1 = mgr._session_gen

            # Same-TV restart: dev1.disconnect() called, stop/quit_app NOT called
            await mgr.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/t2/stream.mp4",
                transport="fmp4",
            )
            self.assertEqual(dev1.disconnected, 1)
            self.assertEqual(dev1.media_controller.stopped, 0)
            self.assertEqual(dev1.quit, 0)

            # Stale listener from gen1 must NOT stop gen2
            await mgr.stop_if_generation(gen1)
            self.assertTrue(mgr.status_dict()["active"])

            # Switching to a different TV: dev2.stop() + quit_app() + disconnect() called
            await mgr.start(
                host="192.168.1.51",
                media_url="http://192.168.1.10:18095/cast/t3/stream.mp4",
                transport="fmp4",
            )
            self.assertEqual(dev2.media_controller.stopped, 1)
            self.assertEqual(dev2.quit, 1)
            self.assertEqual(dev2.disconnected, 1)
            await mgr.stop()

    async def test_fmp4_fragment_alignment_on_reconnect_and_overflow(self) -> None:
        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"head")
        styp = _bmff_box(b"styp", b"msdh")
        moof1 = _bmff_box(b"moof", b"mf1")
        mdat1 = _bmff_box(b"mdat", b"X" * 200)
        moof2 = _bmff_box(b"moof", b"mf2")
        mdat2 = _bmff_box(b"mdat", b"Y" * 200)

        frag1 = styp + moof1 + mdat1
        frag2 = moof2 + mdat2
        # Split frag1 right in the middle of mdat1 across read() calls
        split_at = len(ftyp + moov + styp + moof1) + 50
        stream_bytes = ftyp + moov + frag1
        chunks = [stream_bytes[:split_at], stream_bytes[split_at:]]

        proc = _FakeProc(chunks, keep_stdout_open=True)
        mgr = cast_controller.CastManager(process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=proc))
        with (
            patch.object(mgr, "_launch_cast_playback_sync", return_value=object()),
            patch.object(mgr, "_stop_cast_device_sync", return_value=None),
            patch("cast_controller.os.killpg", side_effect=lambda *_a: proc.trigger_exit(0)),
        ):
            await mgr.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                transport="fmp4",
            )
            await asyncio.sleep(0.05)

            # Second subscriber joins mid-stream, then frag2 arrives
            init_seg, q2 = await mgr.subscribe_fmp4()
            self.assertEqual(init_seg, ftyp + moov)
            proc.stdout.push(frag2)
            chunk = await asyncio.wait_for(q2.get(), timeout=1.0)
            self.assertEqual(chunk, frag2)
            self.assertEqual(chunk[4:8], b"moof")

            # Overflow drops whole fragments cleanly without splitting boxes
            small_q: asyncio.Queue[bytes | None] = asyncio.Queue(maxsize=1)
            mgr._subscribers.add(small_q)
            mgr._broadcast_chunk(frag1)
            mgr._broadcast_chunk(frag2)
            only = small_q.get_nowait()
            self.assertEqual(only, frag2)
            mgr.unsubscribe_fmp4(small_q)
            mgr.unsubscribe_fmp4(q2)
            await mgr.stop()

    async def test_head_cast_stream_mp4_active_and_inactive(self) -> None:
        resp_inactive = await self.client.head(
            "/cast/stream.mp4",
            headers={"Authorization": "Bearer test-secret-token"},
        )
        self.assertEqual(resp_inactive.status, 404)

        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"head")
        proc = _FakeProc(ftyp + moov)
        self.cast_mgr._process_factory = lambda *_a, **_kw: asyncio.sleep(0, result=proc)
        with (
            patch.object(self.cast_mgr, "_launch_cast_playback_sync", return_value=object()),
            patch.object(self.cast_mgr, "_stop_cast_device_sync", return_value=None),
            patch("cast_controller.os.killpg", side_effect=lambda *_a: proc.trigger_exit(0)),
        ):
            await self.cast_mgr.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                transport="fmp4",
            )
            resp_ok = await self.client.head(
                "/cast/stream.mp4",
                headers={"Authorization": "Bearer test-secret-token"},
            )
            self.assertEqual(resp_ok.status, 200)
            self.assertEqual(resp_ok.headers.get("Content-Type"), "video/mp4")
            self.assertEqual(resp_ok.headers.get("Cache-Control"), "no-store")
            await self.cast_mgr.stop()

    async def test_unexpected_ffmpeg_exit_cleans_up_fmp4_and_hls(self) -> None:
        # 1) fMP4 mode
        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"init")
        fmp4_proc = _FakeProc(ftyp + moov, keep_stdout_open=True)
        mgr_fmp4 = cast_controller.CastManager(
            process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=fmp4_proc)
        )
        with (
            patch.object(mgr_fmp4, "_launch_cast_playback_sync", return_value=object()),
            patch.object(mgr_fmp4, "_stop_cast_device_sync", return_value=None) as mock_stop_dev,
            patch("cast_controller.os.killpg"),
        ):
            await mgr_fmp4.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                transport="fmp4",
            )
            _init, q = await mgr_fmp4.subscribe_fmp4()
            fmp4_proc.trigger_exit(code=1, stderr_line=b"x11grab fatal error\n")
            await asyncio.sleep(0.1)
            st = mgr_fmp4.status_dict()
            self.assertFalse(st["active"])
            self.assertFalse(st["ffmpeg_running"])
            self.assertIn("code=1", st["last_error"] or "")
            self.assertIsNone(mgr_fmp4._init_segment)
            self.assertIsNone(await asyncio.wait_for(q.get(), timeout=1.0))
            self.assertTrue(mock_stop_dev.called)

        # 2) HLS mode
        with tempfile.TemporaryDirectory() as tmp:
            hls_dir = Path(tmp) / "hls"
            hls_dir.mkdir(parents=True, exist_ok=True)
            hls_proc = _FakeProc()
            mgr_hls = cast_controller.CastManager(
                hls_dir=hls_dir,
                hls_ready_timeout_sec=1.5,
                process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=hls_proc),
            )

            async def write_hls() -> None:
                await asyncio.sleep(0.05)
                hls_dir.mkdir(parents=True, exist_ok=True)
                (hls_dir / "seg_00000.ts").write_bytes(b"\x47" * 188)
                (hls_dir / "index.m3u8").write_text("#EXTM3U\n#EXTINF:1.0,\nseg_00000.ts\n")

            writer = asyncio.create_task(write_hls())
            with (
                patch.object(mgr_hls, "_launch_cast_playback_sync", return_value=object()),
                patch.object(mgr_hls, "_stop_cast_device_sync", return_value=None) as mock_stop_hls,
                patch("cast_controller.os.killpg"),
            ):
                await mgr_hls.start(
                    host="192.168.1.50",
                    media_url="http://192.168.1.10:18095/cast/tok/hls/index.m3u8",
                    transport="hls",
                )
                await writer
                hls_proc.trigger_exit(code=2, stderr_line=b"encoder crashed\n")
                await asyncio.sleep(0.1)
                st_hls = mgr_hls.status_dict()
                self.assertFalse(st_hls["active"])
                self.assertFalse(st_hls["ffmpeg_running"])
                self.assertIn("code=2", st_hls["last_error"] or "")
                self.assertTrue(mock_stop_hls.called)

    async def test_subscribe_fmp4_fails_fast_when_ffmpeg_dead(self) -> None:
        mgr = cast_controller.CastManager()
        mgr._state.active = True
        mgr._proc = _FakeProc(returncode=1)
        mgr._last_http_read_ts = 123.0
        with self.assertRaises(RuntimeError) as ctx:
            await mgr.subscribe_fmp4()
        self.assertIn("cast_session_inactive", str(ctx.exception))
        self.assertEqual(mgr._last_http_read_ts, 123.0)

    async def test_media_listener_handles_idle_error_before_playing(self) -> None:
        class _Status:
            def __init__(self, ps: str, idle_reason: str | None = None, content_id: str | None = None):
                self.player_state = ps
                self.idle_reason = idle_reason
                self.content_id = content_id

        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"init")
        proc = _FakeProc(ftyp + moov, keep_stdout_open=True)
        mgr = cast_controller.CastManager(
            process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=proc)
        )
        media_url = "http://192.168.1.10:18095/cast/tok/hls/index.m3u8"
        with (
            patch.object(mgr, "_launch_cast_playback_sync", return_value=object()),
            patch.object(mgr, "_stop_cast_device_sync", return_value=None),
            patch("cast_controller.os.killpg", side_effect=lambda *_a: proc.trigger_exit(0)),
        ):
            await mgr.start(host="192.168.1.50", media_url=media_url, transport="fmp4")
            listener = mgr._make_media_listener(mgr._session_gen, media_url)

            # Benign initial IDLE does not stop the session
            listener.new_media_status(_Status("IDLE", None, None))
            listener.new_media_status(_Status("IDLE", "NONE", None))
            await asyncio.sleep(0.05)
            self.assertTrue(mgr.status_dict()["active"])

            # IDLE + ERROR after play_media stops session and records error
            listener.mark_play_sent()
            listener.new_media_status(_Status("IDLE", "ERROR", media_url))
            await asyncio.sleep(0.1)
            st = mgr.status_dict()
            self.assertFalse(st["active"])
            self.assertIn("error", (st["last_error"] or "").lower())

    async def test_encoder_stats_parsing_and_stderr_tail_filtering(self) -> None:
        progress_block = (
            b"frame=60\n"
            b"fps=29.95\n"
            b"stream_0_0_q=24.0\n"
            b"bitrate=4321.5kbits/s\n"
            b"total_size=1080000\n"
            b"out_time_us=2000000\n"
            b"out_time_ms=2000000\n"
            b"out_time=00:00:02.000000\n"
            b"dup_frames=1\n"
            b"drop_frames=2\n"
            b"speed=1.02x\n"
            b"progress=continue\n"
        )
        cr_stats_line = (
            b"frame=   90 fps=30.0 q=25.0 size=N/A time=00:00:03.00 "
            b"bitrate=4500.0kbits/s dup=3 drop=4 speed=1.05x    \r"
        )
        warning_line = b"[libx264 @ 0x1234] real warning message\n"

        proc = _FakeProc(stderr_lines=[warning_line, progress_block])
        mgr = cast_controller.CastManager()
        await mgr._drain_stderr(proc)  # type: ignore[arg-type]

        st = mgr.status_dict()
        stats = st["encoder_stats"]
        self.assertAlmostEqual(stats["fps"], 29.95)
        self.assertAlmostEqual(stats["speed"], 1.02)
        self.assertAlmostEqual(stats["bitrate_kbps"], 4321.5)
        self.assertEqual(stats["dup_frames"], 1)
        self.assertEqual(stats["dropped_frames"], 2)
        self.assertIsNotNone(stats["updated_at"])
        self.assertEqual(st["ffmpeg_stderr_tail"], ["[libx264 @ 0x1234] real warning message"])

        # Also verify \r-delimited -stats lines update encoder_stats without polluting stderr tail
        proc_cr = _FakeProc(stderr_lines=[cr_stats_line])
        await mgr._drain_stderr(proc_cr)  # type: ignore[arg-type]
        st_cr = mgr.status_dict()
        self.assertAlmostEqual(st_cr["encoder_stats"]["fps"], 30.0)
        self.assertAlmostEqual(st_cr["encoder_stats"]["speed"], 1.05)
        self.assertAlmostEqual(st_cr["encoder_stats"]["bitrate_kbps"], 4500.0)
        self.assertEqual(st_cr["encoder_stats"]["dup_frames"], 3)
        self.assertEqual(st_cr["encoder_stats"]["dropped_frames"], 4)
        self.assertEqual(st_cr["ffmpeg_stderr_tail"], ["[libx264 @ 0x1234] real warning message"])

        # Exposed in /cast/status
        self.cast_mgr._encoder_stats = dict(st_cr["encoder_stats"])
        resp = await self.client.get(
            "/cast/status",
            headers={"Authorization": "Bearer test-secret-token"},
        )
        self.assertEqual(resp.status, 200)
        body = await resp.json()
        self.assertIn("encoder_stats", body)
        self.assertAlmostEqual(body["encoder_stats"]["fps"], 30.0)

    async def test_async_hls_file_serving_headers_validation_and_404(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            hls_dir = Path(tmp)
            (hls_dir / "index.m3u8").write_text("#EXTM3U\n#EXTINF:2.0,\nseg_00000.ts\n")
            (hls_dir / "seg_00000.ts").write_bytes(b"\x47\x40\x00\x10")
            self.cast_mgr.hls_dir = hls_dir

            # GET playlist
            resp = await self.client.get(
                "/cast/hls/index.m3u8",
                headers={"Authorization": "Bearer test-secret-token"},
            )
            self.assertEqual(resp.status, 200)
            self.assertEqual(resp.headers.get("Content-Type"), "application/vnd.apple.mpegurl")
            self.assertEqual(resp.headers.get("Cache-Control"), "no-store")
            self.assertEqual(resp.headers.get("Access-Control-Allow-Origin"), "*")
            self.assertIn(b"#EXTM3U", await resp.read())

            # HEAD segment
            head_resp = await self.client.head(
                "/cast/hls/seg_00000.ts",
                headers={"Authorization": "Bearer test-secret-token"},
            )
            self.assertEqual(head_resp.status, 200)
            self.assertEqual(head_resp.headers.get("Content-Type"), "video/mp2t")
            self.assertEqual(head_resp.headers.get("Content-Length"), "4")
            self.assertEqual(head_resp.headers.get("Cache-Control"), "no-store")

            # Missing / rotated segment returns 404 cleanly
            missing_resp = await self.client.get(
                "/cast/hls/seg_99999.ts",
                headers={"Authorization": "Bearer test-secret-token"},
            )
            self.assertEqual(missing_resp.status, 404)

            # Invalid filename / traversal returns 404
            bad_resp = await self.client.get(
                "/cast/hls/index.mp4",
                headers={"Authorization": "Bearer test-secret-token"},
            )
            self.assertEqual(bad_resp.status, 404)

    async def test_cast_ducking_save_clamp_idempotency_manual_change_and_stop_restore(self) -> None:
        class _FakeStatus:
            def __init__(self, volume_level: float | None, volume_muted: bool = False) -> None:
                self.volume_level = volume_level
                self.volume_muted = volume_muted

        class _FakeMc:
            def stop(self) -> None:
                pass

        class _FakeCast:
            def __init__(
                self,
                initial_volume: float | None = 0.60,
                *,
                async_status: bool = False,
                volume_muted: bool = False,
            ) -> None:
                self.status = _FakeStatus(initial_volume, volume_muted=volume_muted)
                self.volume_calls: list[float] = []
                self.media_controller = _FakeMc()
                self.fail_next_set = False
                self.async_status = async_status

            def set_volume(self, level: float) -> None:
                if self.fail_next_set:
                    self.fail_next_set = False
                    raise RuntimeError("cast rpc failed")
                self.volume_calls.append(level)
                if not self.async_status:
                    self.status.volume_level = level

            def quit_app(self) -> None:
                pass

            def disconnect(self, timeout: float = 2.0) -> None:
                pass

        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"head")
        fake_cast = _FakeCast(initial_volume=0.60)
        fake_proc = _FakeProc(ftyp + moov, keep_stdout_open=True)
        mgr = cast_controller.CastManager(
            process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=fake_proc)
        )

        with (
            patch.object(mgr, "_launch_cast_playback_sync", return_value=fake_cast),
            patch("cast_controller.os.killpg", side_effect=lambda *_a: fake_proc.trigger_exit(0)),
        ):
            await mgr.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                transport="fmp4",
                audio_output="cast",
            )

            # 1. Duck saves 0.60 and ducks with clamped factor (0.01 -> 0.05; 0.60 * 0.05 = 0.03 -> min floor 0.05)
            r1 = await mgr.set_ducking(True, factor=0.01)
            self.assertTrue(r1["ok"])
            self.assertTrue(r1["ducked"])
            self.assertAlmostEqual(r1["saved_volume"], 0.60)
            self.assertAlmostEqual(r1["applied_volume"], 0.05)
            self.assertEqual(fake_cast.volume_calls, [0.05])

            # 2. Idempotent second duck call does not overwrite saved volume or call set_volume again
            r2 = await mgr.set_ducking(True, factor=0.25)
            self.assertTrue(r2["ok"])
            self.assertTrue(r2["already_ducked"])
            self.assertEqual(fake_cast.volume_calls, [0.05])

            # 3. Restore restores original 0.60 and clears saved state
            r3 = await mgr.set_ducking(False)
            self.assertTrue(r3["ok"])
            self.assertTrue(r3["restored"])
            self.assertAlmostEqual(fake_cast.status.volume_level or 0.0, 0.60)
            self.assertEqual(fake_cast.volume_calls, [0.05, 0.60])

            # 4. Quantized receiver step within 0.06 of applied (0.12 -> 0.17, delta=0.05) still restores saved
            r4q = await mgr.set_ducking(True, factor=0.20)
            self.assertTrue(r4q["ducked"])
            self.assertAlmostEqual(r4q["applied_volume"], 0.12)
            fake_cast.status.volume_level = 0.17
            r4q_res = await mgr.set_ducking(False)
            self.assertTrue(r4q_res["ok"])
            self.assertTrue(r4q_res["restored"])
            self.assertAlmostEqual(fake_cast.status.volume_level or 0.0, 0.60)

            # 5. Real manual TV volume change (> 0.06 from applied AND > 0.03 from saved) skips restore
            r4 = await mgr.set_ducking(True, factor=0.20)
            self.assertTrue(r4["ducked"])
            self.assertAlmostEqual(r4["applied_volume"], 0.12)
            fake_cast.status.volume_level = 0.45
            r5 = await mgr.set_ducking(False)
            self.assertTrue(r5["ok"])
            self.assertFalse(r5["restored"])
            self.assertTrue(r5["user_changed_volume"])
            self.assertAlmostEqual(fake_cast.status.volume_level, 0.45)
            self.assertIsNone(mgr._duck_saved_volume)
            self.assertIsNone(mgr._duck_applied_volume)

            # 6. Error during set_volume clears saved state so ducking never gets stuck
            fake_cast.fail_next_set = True
            r_err = await mgr.set_ducking(True, factor=0.20)
            self.assertFalse(r_err["ok"])
            self.assertIsNone(mgr._duck_saved_volume)
            self.assertIsNone(mgr._duck_applied_volume)

            # 7. Muted TV must NOT call set_volume (which would unmute) or record duck state
            calls_before_mute = len(fake_cast.volume_calls)
            fake_cast.status.volume_level = 0.50
            fake_cast.status.volume_muted = True
            r_muted = await mgr.set_ducking(True, factor=0.20)
            self.assertTrue(r_muted["ok"])
            self.assertFalse(r_muted["ducked"])
            self.assertTrue(r_muted["skipped"])
            self.assertEqual(r_muted["reason"], "tv_muted")
            self.assertEqual(len(fake_cast.volume_calls), calls_before_mute)
            self.assertIsNone(mgr._duck_saved_volume)
            fake_cast.status.volume_muted = False

            # 8. cur <= 0.0 or target >= cur (e.g. cur = 0.02 or 0.05) skips set_volume & does not record duck state
            for low_vol in (0.0, 0.02, 0.05):
                calls_before = len(fake_cast.volume_calls)
                fake_cast.status.volume_level = low_vol
                r_low = await mgr.set_ducking(True, factor=0.20)
                self.assertTrue(r_low["ok"])
                self.assertFalse(r_low["ducked"])
                self.assertTrue(r_low["skipped"])
                self.assertEqual(len(fake_cast.volume_calls), calls_before)
                self.assertIsNone(mgr._duck_saved_volume)

            # 9. Manual mute mid-dialogue must NOT unmute TV on set_ducking(False) and clears duck state
            fake_cast.status.volume_level = 0.70
            r_dm = await mgr.set_ducking(True, factor=0.20)
            self.assertTrue(r_dm["ducked"])
            calls_before_mute_restore = len(fake_cast.volume_calls)
            fake_cast.status.volume_muted = True
            r_unmute_skip = await mgr.set_ducking(False)
            self.assertTrue(r_unmute_skip["ok"])
            self.assertFalse(r_unmute_skip["restored"])
            self.assertEqual(r_unmute_skip["reason"], "tv_muted")
            self.assertEqual(len(fake_cast.volume_calls), calls_before_mute_restore)
            self.assertIsNone(mgr._duck_saved_volume)
            self.assertIsNone(mgr._duck_applied_volume)
            fake_cast.status.volume_muted = False

            # 10. Stopping Cast while ducked restores saved volume before disconnect/quit
            fake_cast.status.volume_level = 0.70
            await mgr.set_ducking(True, factor=0.20)
            self.assertAlmostEqual(fake_cast.status.volume_level, 0.14)
            await mgr.stop()
            self.assertAlmostEqual(fake_cast.status.volume_level, 0.70)
            self.assertIsNone(mgr._duck_saved_volume)
            self.assertIsNone(mgr._duck_applied_volume)

        # 10b. Manual mute mid-dialogue must also NOT unmute TV during stop()
        muted_stop_cast = _FakeCast(initial_volume=0.70)
        muted_stop_proc = _FakeProc(ftyp + moov, keep_stdout_open=True)
        mgr_muted_stop = cast_controller.CastManager(
            process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=muted_stop_proc)
        )
        with (
            patch.object(mgr_muted_stop, "_launch_cast_playback_sync", return_value=muted_stop_cast),
            patch(
                "cast_controller.os.killpg",
                side_effect=lambda *_a: muted_stop_proc.trigger_exit(0),
            ),
        ):
            await mgr_muted_stop.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                transport="fmp4",
                audio_output="cast",
            )
            await mgr_muted_stop.set_ducking(True, factor=0.20)
            calls_before_stop = len(muted_stop_cast.volume_calls)
            muted_stop_cast.status.volume_muted = True
            await mgr_muted_stop.stop()
            self.assertEqual(len(muted_stop_cast.volume_calls), calls_before_stop)
            self.assertIsNone(mgr_muted_stop._duck_saved_volume)
            self.assertIsNone(mgr_muted_stop._duck_applied_volume)

        # 10. Async-status Cast (set_volume does NOT synchronously mutate status.volume_level):
        #     both set_ducking(False) and stop() must still restore saved volume.
        async_cast = _FakeCast(initial_volume=0.65, async_status=True)
        async_proc = _FakeProc(ftyp + moov, keep_stdout_open=True)
        mgr_async = cast_controller.CastManager(
            process_factory=lambda *_a, **_kw: asyncio.sleep(0, result=async_proc)
        )
        with (
            patch.object(mgr_async, "_launch_cast_playback_sync", return_value=async_cast),
            patch("cast_controller.os.killpg", side_effect=lambda *_a: async_proc.trigger_exit(0)),
        ):
            await mgr_async.start(
                host="192.168.1.50",
                media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                transport="fmp4",
                audio_output="cast",
            )
            r_ad = await mgr_async.set_ducking(True, factor=0.20)
            self.assertTrue(r_ad["ducked"])
            # Cached status is still stale at saved (0.65)
            self.assertAlmostEqual(async_cast.status.volume_level or 0.0, 0.65)
            r_au = await mgr_async.set_ducking(False)
            self.assertTrue(r_au["restored"])
            self.assertEqual(async_cast.volume_calls, [0.13, 0.65])

            # Same stale-status case during stop()
            await mgr_async.set_ducking(True, factor=0.20)
            await mgr_async.stop()
            self.assertEqual(async_cast.volume_calls, [0.13, 0.65, 0.13, 0.65])

        # 11. Fast path: set_ducking(True) returns immediately when _lock is held and _cast_device is None
        mgr_locked = cast_controller.CastManager()
        async with mgr_locked._lock:
            res_fast = await asyncio.wait_for(mgr_locked.set_ducking(True, factor=0.20), timeout=0.2)
            self.assertTrue(res_fast["ok"])
            self.assertFalse(res_fast["ducked"])
            self.assertTrue(res_fast["skipped"])

    async def test_session_duck_endpoint_cast_pulse_noop_and_validation(self) -> None:
        # Invalid payloads -> 400
        resp_bad = await self.client.post("/session/duck", json={"active": "yes"})
        self.assertEqual(resp_bad.status, 400)
        resp_bad_mode = await self.client.post(
            "/session/duck", json={"active": True, "mode": "bogus"}
        )
        self.assertEqual(resp_bad_mode.status, 400)

        # Auto mode while streaming to Station 2 -> clean no-op without pausing or pactl
        mgr = self.app[bridge_server.MANAGER_KEY]
        self.assertTrue(mgr.try_acquire_stream())
        try:
            with patch("bridge_server.set_pulse_sink_ducking") as mock_pulse:
                resp_noop = await self.client.post(
                    "/session/duck", json={"active": True, "factor": 0.2, "mode": "auto"}
                )
                self.assertEqual(resp_noop.status, 200)
                body = await resp_noop.json()
                self.assertTrue(body["ok"])
                self.assertEqual(body["mode"], "noop")
                self.assertFalse(mock_pulse.called)
        finally:
            mgr.release_stream()

        # Pulse mode invokes set_pulse_sink_ducking with clamped factor
        pulse_calls: list[tuple[bool, float]] = []

        async def fake_pulse(active: bool, factor: float):
            pulse_calls.append((active, factor))
            return {"ok": True, "ducked": active, "mode": "pulse", "factor": factor}

        with patch("bridge_server.set_pulse_sink_ducking", side_effect=fake_pulse):
            resp_pulse = await self.client.post(
                "/session/duck", json={"active": True, "factor": 0.95, "mode": "pulse"}
            )
            self.assertEqual(resp_pulse.status, 200)
            body = await resp_pulse.json()
            self.assertTrue(body["ok"])
            self.assertEqual(body["mode"], "pulse")
            self.assertAlmostEqual(body["factor"], 0.80)
            self.assertEqual(len(pulse_calls), 1)

            # P2-1: If streaming starts while Pulse is ducked, auto active=False MUST still restore Pulse
            self.assertTrue(mgr.try_acquire_stream())
            try:
                resp_restore = await self.client.post(
                    "/session/duck", json={"active": False, "mode": "auto"}
                )
                self.assertEqual(resp_restore.status, 200)
                body_restore = await resp_restore.json()
                self.assertTrue(body_restore["ok"])
                self.assertEqual(body_restore["mode"], "pulse")
                self.assertFalse(body_restore["ducked"])
                self.assertEqual(pulse_calls[-1][0], False)
            finally:
                mgr.release_stream()

    async def test_vaapi_early_exit_falls_back_to_libx264_once(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            hls_dir = Path(tmp) / "hls"
            seen_cmds: list[tuple[str, ...]] = []
            vaapi_dead = _FakeProc(returncode=1, stderr_lines=[b"h264_vaapi: driver error\n"])
            x264_ok = _FakeProc()

            async def factory(*cmd, **_kw):
                seen_cmds.append(cmd)
                if len(seen_cmds) == 1:
                    return vaapi_dead

                async def write_seg() -> None:
                    await asyncio.sleep(0.05)
                    hls_dir.mkdir(parents=True, exist_ok=True)
                    (hls_dir / "seg_00000.ts").write_bytes(b"\x47" * 188)
                    (hls_dir / "index.m3u8").write_text("#EXTM3U\n#EXTINF:2.0,\nseg_00000.ts\n")

                asyncio.create_task(write_seg())
                return x264_ok

            mgr = cast_controller.CastManager(
                hls_dir=hls_dir,
                hls_ready_timeout_sec=1.5,
                process_factory=factory,
            )
            dev_node = "/dev/dri/renderD128"
            cast_controller._VAAPI_PROBE_CACHE[dev_node] = True
            try:
                with (
                    patch("cast_controller.resolve_video_encoder", return_value=("h264_vaapi", dev_node)),
                    patch.object(mgr, "_launch_cast_playback_sync", return_value=object()),
                    patch.object(mgr, "_stop_cast_device_sync", return_value=None),
                    patch("cast_controller.os.killpg", side_effect=lambda *_a: x264_ok.trigger_exit(0)),
                ):
                    st = await mgr.start(
                        host="192.168.1.50",
                        media_url="http://192.168.1.10:18095/cast/tok/hls/index.m3u8",
                        transport="hls",
                    )
                    self.assertTrue(st["active"])
                    self.assertEqual(st["video_encoder"], "libx264")
                    self.assertEqual(len(seen_cmds), 2)
                    self.assertIn("h264_vaapi", seen_cmds[0])
                    self.assertIn("libx264", seen_cmds[1])
                    self.assertIs(cast_controller._VAAPI_PROBE_CACHE.get(dev_node), False)
                    await mgr.stop()
            finally:
                cast_controller._VAAPI_PROBE_CACHE.pop(dev_node, None)

    async def test_vaapi_fmp4_eof_and_timeout_fall_back_to_libx264_and_invalidate_cache(self) -> None:
        ftyp = _bmff_box(b"ftyp", b"isom")
        moov = _bmff_box(b"moov", b"head")
        dev_node = "/dev/dri/renderD129"

        # 1. fMP4 stdout EOF while process has not exited yet (returncode is None)
        eof_cmds: list[tuple[str, ...]] = []
        vaapi_eof = _FakeProc(b"", returncode=None, keep_stdout_open=False)
        x264_ok = _FakeProc(ftyp + moov, keep_stdout_open=True)

        async def eof_factory(*cmd, **_kw):
            eof_cmds.append(cmd)
            return vaapi_eof if len(eof_cmds) == 1 else x264_ok

        mgr_eof = cast_controller.CastManager(
            fmp4_ready_timeout_sec=1.0,
            process_factory=eof_factory,
        )
        cast_controller._VAAPI_PROBE_CACHE[dev_node] = True
        try:
            with (
                patch("cast_controller.resolve_video_encoder", return_value=("h264_vaapi", dev_node)),
                patch.object(mgr_eof, "_launch_cast_playback_sync", return_value=object()),
                patch.object(mgr_eof, "_stop_cast_device_sync", return_value=None),
                patch(
                    "cast_controller.os.killpg",
                    side_effect=lambda *_a: (
                        vaapi_eof.trigger_exit(0) if vaapi_eof.returncode is None else x264_ok.trigger_exit(0)
                    ),
                ),
            ):
                st = await mgr_eof.start(
                    host="192.168.1.50",
                    media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                    transport="fmp4",
                )
                self.assertTrue(st["active"])
                self.assertEqual(st["video_encoder"], "libx264")
                self.assertEqual(len(eof_cmds), 2)
                self.assertIn("h264_vaapi", eof_cmds[0])
                self.assertIn("libx264", eof_cmds[1])
                self.assertIs(cast_controller._VAAPI_PROBE_CACHE.get(dev_node), False)
                await mgr_eof.stop()

            # 2. Startup timeout while process hangs silently (returncode is None)
            to_cmds: list[tuple[str, ...]] = []
            vaapi_hang = _FakeProc(b"", returncode=None, keep_stdout_open=True)
            x264_ok2 = _FakeProc(ftyp + moov, keep_stdout_open=True)

            async def to_factory(*cmd, **_kw):
                to_cmds.append(cmd)
                return vaapi_hang if len(to_cmds) == 1 else x264_ok2

            mgr_to = cast_controller.CastManager(
                fmp4_ready_timeout_sec=0.15,
                process_factory=to_factory,
            )
            cast_controller._VAAPI_PROBE_CACHE[dev_node] = True
            with (
                patch("cast_controller.resolve_video_encoder", return_value=("h264_vaapi", dev_node)),
                patch.object(mgr_to, "_launch_cast_playback_sync", return_value=object()),
                patch.object(mgr_to, "_stop_cast_device_sync", return_value=None),
                patch(
                    "cast_controller.os.killpg",
                    side_effect=lambda *_a: (
                        vaapi_hang.trigger_exit(0) if vaapi_hang.returncode is None else x264_ok2.trigger_exit(0)
                    ),
                ),
            ):
                st2 = await mgr_to.start(
                    host="192.168.1.50",
                    media_url="http://192.168.1.10:18095/cast/tok/stream.mp4",
                    transport="fmp4",
                )
                self.assertTrue(st2["active"])
                self.assertEqual(st2["video_encoder"], "libx264")
                self.assertEqual(len(to_cmds), 2)
                self.assertIs(cast_controller._VAAPI_PROBE_CACHE.get(dev_node), False)
                await mgr_to.stop()
        finally:
            cast_controller._VAAPI_PROBE_CACHE.pop(dev_node, None)


if __name__ == "__main__":
    unittest.main()
