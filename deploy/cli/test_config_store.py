"""Unit tests for ENGRAM CLI deployment topology and host environment mapping."""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from deploy.cli import engram_cli, system as cli_system
from deploy.cli.config_store import (
    DeploymentConfig,
    HostInfo,
    REPO_ROOT,
    build_host_browser_env,
    build_host_core_env,
    has_legacy_config,
    load_yaml_file,
    migrate_legacy_config,
    parse_deployment_config,
    update_yaml_scalars,
    upsert_deployment_section,
)
from sync_compose_env import _detect_dri_gpu, _fallback_parse_yaml, extract_compose_env  # type: ignore[import-not-found]


class DeploymentTopologyTests(unittest.TestCase):
    def test_hybrid_default_topology(self) -> None:
        with patch("deploy.cli.config_store.has_local_t3_cli", return_value=False):
            dep = parse_deployment_config({})
            self.assertEqual(dep.mode, "hybrid")
            self.assertEqual(dep.host_services(), ["browser", "core"])
            self.assertEqual(
                dep.docker_services(),
                ["music-assistant", "engram-qdrant", "engram-bark", "engram-ml-worker"],
            )
            self.assertFalse(dep.t3_bridge_enabled())

    def test_hybrid_enables_t3_bridge_auto_when_t3_cli_installed(self) -> None:
        with patch("deploy.cli.config_store.has_local_t3_cli", return_value=True):
            dep = parse_deployment_config({})
            self.assertEqual(dep.mode, "hybrid")
            self.assertTrue(dep.t3_bridge_enabled())
            self.assertEqual(dep.host_services(), ["browser", "t3-bridge", "core"])

    def test_docker_mode_enables_t3_bridge_auto(self) -> None:
        dep = parse_deployment_config({"deployment": {"mode": "docker"}})
        self.assertEqual(dep.host_services(), ["t3-bridge"])
        self.assertIn("engram-core", dep.docker_services())
        self.assertIn("browser-audio-bridge", dep.docker_services())
        self.assertIn("engram-ml-worker", dep.docker_services())
        self.assertTrue(dep.t3_bridge_enabled())

    def test_hybrid_with_docker_browser_and_host_ml(self) -> None:
        dep = parse_deployment_config(
            {
                "deployment": {
                    "mode": "hybrid",
                    "services": {
                        "core": "host",
                        "browser": "docker",
                        "ml_worker": "host",
                        "t3_bridge": "disabled",
                    },
                }
            }
        )
        self.assertEqual(dep.host_services(), ["ml-worker", "core"])
        self.assertIn("browser-audio-bridge", dep.docker_services())
        self.assertNotIn("engram-ml-worker", dep.docker_services())
        self.assertFalse(dep.t3_bridge_enabled())

    def test_compose_files_selection(self) -> None:
        linux_x64 = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        mac_arm = HostInfo(os_name="darwin", arch="arm64", docker_arch="arm64", is_ubuntu_debian=False)
        hybrid = DeploymentConfig(mode="hybrid")
        full_docker = DeploymentConfig(mode="docker")

        with patch("deploy.cli.config_store.has_dri_render_node", return_value=False):
            self.assertEqual(
                [p.name for p in hybrid.compose_files(linux_x64)],
                ["docker-compose.yml", "docker-compose.hybrid.yml", "docker-compose.hybrid.linux.yml"],
            )
            self.assertEqual(
                [p.name for p in hybrid.compose_files(mac_arm)],
                ["docker-compose.yml", "docker-compose.hybrid.yml"],
            )
            self.assertEqual(
                [p.name for p in full_docker.compose_files(linux_x64)],
                ["docker-compose.yml", "docker-compose.linux.yml"],
            )
            self.assertEqual(
                [p.name for p in full_docker.compose_files(mac_arm)],
                ["docker-compose.yml"],
            )

        with patch("deploy.cli.config_store.has_dri_render_node", return_value=True):
            self.assertEqual(
                [p.name for p in full_docker.compose_files(linux_x64)],
                ["docker-compose.yml", "docker-compose.linux.yml", "docker-compose.gpu.yml"],
            )
            # Hybrid with host browser does NOT append docker-compose.gpu.yml
            self.assertEqual(
                [p.name for p in hybrid.compose_files(linux_x64)],
                [
                    "docker-compose.yml",
                    "docker-compose.hybrid.yml",
                    "docker-compose.hybrid.linux.yml",
                ],
            )
            # Hybrid with docker browser DOES append docker-compose.gpu.yml
            hybrid_docker_browser = DeploymentConfig(mode="hybrid", browser="docker")
            self.assertEqual(
                [p.name for p in hybrid_docker_browser.compose_files(linux_x64)],
                [
                    "docker-compose.yml",
                    "docker-compose.hybrid.yml",
                    "docker-compose.hybrid.linux.yml",
                    "docker-compose.gpu.yml",
                ],
            )
            self.assertEqual(
                [p.name for p in full_docker.compose_files(mac_arm)],
                ["docker-compose.yml"],
            )
            disabled_gpu = parse_deployment_config(
                {"deployment": {"mode": "docker"}, "media": {"browser_bridge": {"gpu": "disabled"}}}
            )
            self.assertEqual(
                [p.name for p in disabled_gpu.compose_files(linux_x64)],
                ["docker-compose.yml", "docker-compose.linux.yml"],
            )

    def test_detect_dri_gpu_never_emits_gid_zero_and_skips_root_only_nodes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dri = Path(tmp)
            render_node = dri / "renderD128"
            card_node = dri / "card0"
            render_node.write_text("", encoding="utf-8")
            card_node.write_text("", encoding="utf-8")

            def _fake_stat(mode_by_name: dict[str, tuple[int, int]]):
                orig_stat = Path.stat

                def _stat(self_path: Path, *args, **kwargs):
                    if self_path.name in mode_by_name:
                        m, g = mode_by_name[self_path.name]
                        return type("S", (), {"st_mode": m, "st_gid": g})()
                    return orig_stat(self_path, *args, **kwargs)

                return _stat

            # 0600 root:root -> not accessible
            with patch.object(Path, "stat", _fake_stat({"renderD128": (0o20600, 0), "card0": (0o20600, 0)})):
                self.assertEqual(_detect_dri_gpu("auto", dri), (False, None, None))

            # 0660 root:root -> gid 0 must be ignored, not accessible without root group
            with patch.object(Path, "stat", _fake_stat({"renderD128": (0o20660, 0), "card0": (0o20660, 0)})):
                self.assertEqual(_detect_dri_gpu("auto", dri), (False, None, None))

            # 0666 root:root -> world-accessible, gid 0 still ignored (None -> default fallback)
            with patch.object(Path, "stat", _fake_stat({"renderD128": (0o20666, 0), "card0": (0o20660, 0)})):
                self.assertEqual(_detect_dri_gpu("auto", dri), (True, None, None))

            # 0660 root:105 + card0 root:44 -> detected with non-zero gids
            with patch.object(Path, "stat", _fake_stat({"renderD128": (0o20660, 105), "card0": (0o20660, 44)})):
                self.assertEqual(_detect_dri_gpu("auto", dri), (True, 44, 105))

    def test_upsert_deployment_section_preserves_comments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "# Top comment\n"
                "station:\n"
                '  ip: "192.168.1.10"\n'
                "\n"
                "deployment:\n"
                '  mode: "docker"\n'
                "  autostart: false\n",
                encoding="utf-8",
            )
            upsert_deployment_section(
                cfg,
                DeploymentConfig(mode="hybrid", core="host", browser="host", ml_worker="docker", autostart=True),
            )
            text = cfg.read_text(encoding="utf-8")
            self.assertIn("# Top comment", text)
            parsed = parse_deployment_config(load_yaml_file(cfg))
            self.assertEqual(parsed.mode, "hybrid")
            self.assertTrue(parsed.autostart)
            self.assertEqual(parsed.browser, "host")

    def test_build_host_core_env_remaps_container_paths_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp) / "state"
            cfg_path = Path(tmp) / "engram.yaml"
            cfg_path.write_text("station:\n  ip: '127.0.0.1'\n", encoding="utf-8")
            dep = DeploymentConfig(mode="hybrid", data_dir=str(data_dir))
            yaml_data = {
                "opencode": {"home": "/var/lib/engram/opencode", "workdir": "/workspace"},
                "memory": {"obsidian_vault_path": "/custom/host/vault"},
                "server": {"web": {"public_port": 18099}, "tts": {"public_port": 18095}},
            }
            with patch.dict(os.environ, {}, clear=True):
                env = build_host_core_env(cfg_path, yaml_data, dep)
            self.assertEqual(env["ENGRAM_DEFAULT_QDRANT_URL"], "http://127.0.0.1:6333")
            self.assertEqual(env["ENGRAM_DEFAULT_ML_WORKER_URL"], "http://127.0.0.1:8093")
            self.assertEqual(env["OPENCODE_HOME"], str(data_dir.resolve() / "opencode"))
            self.assertTrue(env["OPENCODE_WORKDIR"].startswith(str(data_dir.resolve())))
            self.assertIn("OPENCODE_SKILLS_HOST_DIR", env)
            self.assertIn("OPENCODE_SKILLS_DIR", env)
            # Explicit custom host path must NOT be overridden by container remapping
            self.assertNotIn("OBSIDIAN_VAULT_PATH", env)
            state_dir = data_dir.resolve() / "data"
            self.assertEqual(env["OPENCODE_VOICE_THREAD_FILE"], str(state_dir / "voice_thread.json"))
            self.assertEqual(env["MEMORY_SEMANTIC_CACHE_FILE"], str(state_dir / "semantic_memory_cache.json"))
            self.assertEqual(env["ENGRAM_DB_PATH"], str(state_dir / "engram.db"))
            self.assertNotIn("VOICE_THREAD_FILE", env)
            self.assertNotIn("SEMANTIC_MEMORY_CACHE_FILE", env)

    def test_build_host_core_env_respects_custom_yaml_and_legacy_env_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp) / "state"
            cfg_path = Path(tmp) / "engram.yaml"
            cfg_path.write_text("station:\n  ip: '127.0.0.1'\n", encoding="utf-8")
            dep = DeploymentConfig(mode="hybrid", data_dir=str(data_dir))

            # Custom host paths in engram.yaml must NOT be shadowed by default env vars.
            custom_yaml = {
                "opencode": {"voice_thread": {"file": "/custom/host/voice_thread.json"}},
                "memory": {
                    "semantic_cache_file": "/custom/host/semantic_cache.json",
                    "db_path": "/custom/host/engram.db",
                },
            }
            with patch.dict(os.environ, {}, clear=True):
                env_custom = build_host_core_env(cfg_path, custom_yaml, dep)
            self.assertNotIn("OPENCODE_VOICE_THREAD_FILE", env_custom)
            self.assertNotIn("MEMORY_SEMANTIC_CACHE_FILE", env_custom)
            self.assertNotIn("ENGRAM_DB_PATH", env_custom)

            # Explicit ENGRAM_DB_PATH env var must NOT be overwritten.
            with patch.dict(os.environ, {"ENGRAM_DB_PATH": "/override/engram.db"}, clear=True):
                env_override = build_host_core_env(cfg_path, {}, dep)
            self.assertEqual(env_override["ENGRAM_DB_PATH"], "/override/engram.db")

            # Legacy env vars must NOT be shadowed by canonical defaults.
            legacy_env = {
                "VOICE_THREAD_FILE": "/legacy/voice_thread.json",
                "SEMANTIC_MEMORY_CACHE_FILE": "/legacy/semantic_cache.json",
            }
            with patch.dict(os.environ, legacy_env, clear=True):
                env_legacy = build_host_core_env(cfg_path, {}, dep)
            self.assertEqual(env_legacy["VOICE_THREAD_FILE"], "/legacy/voice_thread.json")
            self.assertEqual(env_legacy["SEMANTIC_MEMORY_CACHE_FILE"], "/legacy/semantic_cache.json")
            self.assertNotIn("OPENCODE_VOICE_THREAD_FILE", env_legacy)
            self.assertNotIn("MEMORY_SEMANTIC_CACHE_FILE", env_legacy)

    def test_update_yaml_scalars_updates_nested_keys_and_preserves_comments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "# Header comment\n"
                "station:\n"
                '  ip: "192.168.x.x"\n'
                "  esphome_port: 6053\n"
                "server:\n"
                "  web:\n"
                "    public_port: 18099 # web port\n"
                "opencode:\n"
                '  working_model: "qwen3.8-omni-flash"  # working model comment\n',
                encoding="utf-8",
            )
            update_yaml_scalars(
                cfg,
                {
                    ("station", "ip"): "192.0.2.42",
                    ("station", "esphome_port"): 6054,
                    ("server", "web", "public_port"): 80,
                    ("opencode", "working_model"): "qwen3.8-omni-plus",
                    ("opencode", "region"): "us-east-1",
                },
            )
            text = cfg.read_text(encoding="utf-8")
            self.assertIn("# Header comment", text)
            self.assertIn("# web port", text)
            self.assertIn("# working model comment", text)
            parsed = load_yaml_file(cfg)
            self.assertEqual(parsed["station"]["ip"], "192.0.2.42")
            self.assertEqual(parsed["station"]["esphome_port"], 6054)
            self.assertEqual(parsed["server"]["web"]["public_port"], 80)
            self.assertEqual(parsed["opencode"]["working_model"], "qwen3.8-omni-plus")
            self.assertEqual(parsed["opencode"]["region"], "us-east-1")

    def test_migrate_legacy_codex_config_to_opencode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "# User header comment\n"
                "station:\n"
                '  ip: "192.0.2.50"\n'
                "\n"
                "voice:\n"
                "  # local | codex_realtime\n"
                '  pipeline_mode: "codex_realtime"\n'
                "  realtime:\n"
                '    voice: "marin"\n'
                "    fallback_local: true\n"
                "\n"
                "codex:\n"
                '  transport: "stdio"\n'
                '  bin: "codex"\n'
                '  workdir: "/custom/work"\n'
                '  home: "/var/lib/engram/codex"\n'
                '  skills_host_dir: "./my/skills"\n'
                '  ws_url: "ws://legacy"\n'
                '  ws_bearer_token: "secret-legacy-token"\n'
                '  working_model: "gpt-6.3-astra"\n'
                '  voice_service_tier: "fast"\n'
                '  interactive_effort: "medium"\n'
                '  reasoning_summary: "detailed"\n'
                '  approval_policy: "on-request"\n'
                '  sandbox_mode: "danger-full-access"\n'
                "  mock_mode: true\n"
                "  playwright_cli_enabled: false\n"
                "  voice_thread:\n"
                "    compact_tokens: 42000\n"
                "    compact_turns: 15\n"
                "    rotate_max_tokens: 80000\n"
                "    rotate_max_turns: 40\n"
                "    rotate_max_age_hours: 12\n"
                "    maintenance_idle_sec: 20.0\n"
                "\n"
                "dialogue:\n"
                "  follow_up_timeout_sec: 5.5\n",
                encoding="utf-8",
            )
            self.assertTrue(has_legacy_config(load_yaml_file(cfg)))
            self.assertTrue(migrate_legacy_config(cfg))

            text = cfg.read_text(encoding="utf-8")
            self.assertIn("# User header comment", text)
            self.assertNotIn("codex:", text)
            self.assertNotIn("ws_bearer_token", text)
            self.assertNotIn("sandbox_mode", text)
            self.assertNotIn("approval_policy", text)

            parsed = load_yaml_file(cfg)
            self.assertFalse(has_legacy_config(parsed))
            self.assertNotIn("codex", parsed)
            self.assertEqual(parsed["station"]["ip"], "192.0.2.50")
            self.assertEqual(parsed["dialogue"]["follow_up_timeout_sec"], 5.5)

            self.assertEqual(parsed["voice"]["pipeline_mode"], "realtime")
            self.assertEqual(parsed["voice"]["realtime"]["model"], "qwen3.8-omni-flash-realtime")
            self.assertEqual(parsed["voice"]["realtime"]["ws_url"], "")
            self.assertEqual(parsed["voice"]["realtime"]["voice"], "Tina")
            self.assertEqual(parsed["voice"]["realtime"]["turn_detection"], "semantic_vad")

            oc = parsed["opencode"]
            self.assertEqual(oc["transport"], "managed")
            self.assertEqual(oc["bin"], "opencode")
            self.assertEqual(oc["port"], 4096)
            self.assertEqual(oc["workdir"], "/custom/work")
            self.assertEqual(oc["home"], "/var/lib/engram/opencode")
            self.assertEqual(oc["skills_host_dir"], "./my/skills")
            self.assertEqual(oc["skills_dir"], "/var/lib/engram/skills")
            self.assertEqual(oc["provider"], "qwen")
            self.assertEqual(oc["region"], "ap-southeast-1")
            self.assertEqual(oc["working_model"], "qwen3.8-omni-flash")
            self.assertEqual(oc["front_model"], "")
            self.assertEqual(oc["front_effort"], "none")
            self.assertEqual(oc["brain_model"], "")
            self.assertEqual(oc["brain_effort"], "low")
            self.assertEqual(oc["interactive_effort"], "medium")
            self.assertEqual(oc["background_effort"], "low")
            self.assertEqual(oc["tool_choice"], "auto")
            self.assertEqual(oc["reasoning_summary"], "detailed")
            self.assertIn("# allow | ask | read-only", text)
            self.assertNotIn("# allow | ask | deny", text)
            self.assertEqual(oc["permission_mode"], "ask")
            self.assertTrue(oc["mock_mode"])
            self.assertFalse(oc["agent_browser_enabled"])
            self.assertNotIn("playwright_cli_enabled", oc)
            self.assertEqual(oc["voice_thread"]["compact_tokens"], 42000)
            self.assertEqual(oc["voice_thread"]["rotate_max_turns"], 40)

            # Second call is a clean no-op
            self.assertFalse(migrate_legacy_config(cfg))

            # Compose env sync uses opencode.skills_host_dir -> OPENCODE_SKILLS_HOST_DIR
            env_map = extract_compose_env(parsed, "./engram.yaml")
            self.assertEqual(env_map["OPENCODE_SKILLS_HOST_DIR"], "./my/skills")

    def test_migrate_legacy_maps_invalid_none_enums_to_schema_defaults(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "voice:\n"
                '  pipeline_mode: "codex_realtime"\n'
                "  realtime:\n"
                '    turn_detection: "none"\n'
                "codex:\n"
                '  interactive_effort: "none"\n'
                '  background_effort: "invalid"\n',
                encoding="utf-8",
            )
            self.assertTrue(migrate_legacy_config(cfg))
            parsed = load_yaml_file(cfg)
            self.assertEqual(parsed["opencode"]["interactive_effort"], "none")
            self.assertEqual(parsed["opencode"]["background_effort"], "low")
            self.assertEqual(parsed["voice"]["realtime"]["turn_detection"], "semantic_vad")

    def test_migrate_legacy_maps_invalid_interactive_effort_to_low(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "codex:\n"
                '  interactive_effort: "ultra"\n'
                '  background_effort: "medium"\n',
                encoding="utf-8",
            )
            self.assertTrue(migrate_legacy_config(cfg))
            parsed = load_yaml_file(cfg)
            self.assertEqual(parsed["opencode"]["interactive_effort"], "low")
            self.assertEqual(parsed["opencode"]["background_effort"], "medium")
            self.assertEqual(parsed["opencode"]["front_effort"], "none")
            self.assertEqual(parsed["opencode"]["brain_effort"], "medium")

    def test_hybrid_host_core_env_linux_and_macos(self) -> None:
        linux_x64 = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        mac_arm = HostInfo(os_name="darwin", arch="arm64", docker_arch="arm64", is_ubuntu_debian=False)

        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp) / "state"
            cfg_path = Path(tmp) / "engram.yaml"
            cfg_path.write_text("station:\n  ip: '127.0.0.1'\n", encoding="utf-8")
            yaml_data = {
                "server": {"tts": {"public_port": 18095}, "announce": {"public_host": "192.0.2.10"}},
                "media": {
                    "playback_mode": "browser",
                    "music_assistant": {"host_port": 8096},
                    "browser_bridge": {"host_port": 18098},
                },
            }

            # Linux hybrid: host-networked MA reaches both host and Docker browser bridges via loopback
            for browser_mode in ("host", "docker"):
                dep = DeploymentConfig(mode="hybrid", core="host", browser=browser_mode, data_dir=str(data_dir))
                with patch.dict(os.environ, {}, clear=True):
                    core_env = build_host_core_env(cfg_path, yaml_data, dep, host=linux_x64)
                self.assertEqual(core_env["ENGRAM_DEFAULT_MUSIC_ASSISTANT_URL"], "http://127.0.0.1:8095")
                self.assertEqual(core_env["ENGRAM_DEFAULT_BROWSER_AUDIO_BRIDGE_URL"], "http://127.0.0.1:18098")
                self.assertEqual(
                    core_env["ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL"],
                    "http://127.0.0.1:18098/stream.mp3",
                )
                self.assertEqual(core_env["ENGRAM_DEFAULT_MEDIA_CACHE_BASE_URL"], "http://127.0.0.1:18095")

            # macOS hybrid: bridge-mode MA uses configured host_port and Docker/host.docker.internal URLs
            for browser_mode, expected_stream in (
                ("host", "http://host.docker.internal:18098/stream.mp3"),
                ("docker", "http://browser-audio-bridge:8098/stream.mp3"),
            ):
                dep = DeploymentConfig(mode="hybrid", core="host", browser=browser_mode, data_dir=str(data_dir))
                with patch.dict(os.environ, {}, clear=True):
                    core_env = build_host_core_env(cfg_path, yaml_data, dep, host=mac_arm)
                self.assertEqual(core_env["ENGRAM_DEFAULT_MUSIC_ASSISTANT_URL"], "http://127.0.0.1:8096")
                self.assertEqual(core_env["ENGRAM_DEFAULT_BROWSER_AUDIO_BRIDGE_URL"], "http://127.0.0.1:18098")
                self.assertEqual(core_env["ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL"], expected_stream)
                self.assertEqual(
                    core_env["ENGRAM_DEFAULT_MEDIA_CACHE_BASE_URL"],
                    "http://host.docker.internal:18095",
                )

            # Empty/whitespace stream URL env var is populated with OS-appropriate default
            dep_host = DeploymentConfig(mode="hybrid", core="host", browser="host", data_dir=str(data_dir))
            for host_info, expected_stream in (
                (linux_x64, "http://127.0.0.1:18098/stream.mp3"),
                (mac_arm, "http://host.docker.internal:18098/stream.mp3"),
            ):
                with patch.dict(os.environ, {"ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL": "   "}, clear=True):
                    blank_core_env = build_host_core_env(cfg_path, yaml_data, dep_host, host=host_info)
                self.assertEqual(blank_core_env["ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL"], expected_stream)

            # Host browser bridge binds strictly to loopback (no docker0 exposure)
            with patch.dict(os.environ, {}, clear=True):
                browser_env = build_host_browser_env(cfg_path, yaml_data, dep_host)
            self.assertEqual(browser_env["BRIDGE_HOST"], "127.0.0.1")

    def test_linux_and_hybrid_compose_music_assistant_modes(self) -> None:
        # Fallback parser handles Compose's `!reset []` tag cleanly
        hybrid_text = (REPO_ROOT / "docker-compose.hybrid.yml").read_text(encoding="utf-8")
        hybrid = _fallback_parse_yaml(hybrid_text)
        hybrid_linux = _fallback_parse_yaml(
            (REPO_ROOT / "docker-compose.hybrid.linux.yml").read_text(encoding="utf-8")
        )
        linux = _fallback_parse_yaml((REPO_ROOT / "docker-compose.linux.yml").read_text(encoding="utf-8"))

        # Base hybrid override keeps bridge mode + host.docker.internal for macOS
        hybrid_ma = hybrid["services"]["music-assistant"]
        self.assertNotIn("network_mode", hybrid_ma)
        self.assertIn("extra_hosts", hybrid_ma)
        self.assertIn("host.docker.internal:host-gateway", hybrid_text.split("  music-assistant:", 1)[1])

        # Linux overrides (hybrid + full-Docker) switch music-assistant to host networking
        for name, compose in (
            ("docker-compose.hybrid.linux.yml", hybrid_linux),
            ("docker-compose.linux.yml", linux),
        ):
            ma = compose["services"]["music-assistant"]
            self.assertEqual(ma.get("network_mode"), "host", msg=name)
            self.assertEqual(ma.get("ports"), "!reset []", msg=name)

        self.assertEqual(hybrid_linux["services"]["music-assistant"].get("extra_hosts"), "!reset []")
        self.assertNotIn("extra_hosts", linux["services"]["music-assistant"])

        core_env = linux["services"]["engram-core"]["environment"]
        self.assertEqual(core_env["ENGRAM_DEFAULT_MUSIC_ASSISTANT_URL"], "http://127.0.0.1:8095")
        self.assertEqual(
            core_env["ENGRAM_DEFAULT_BROWSER_AUDIO_STREAM_URL"],
            "http://127.0.0.1:${BROWSER_BRIDGE_HOST_PORT:-18098}/stream.mp3",
        )
        self.assertEqual(
            core_env["ENGRAM_DEFAULT_MEDIA_CACHE_BASE_URL"],
            "http://127.0.0.1:${ENGRAM_PUBLIC_PORT:-18095}",
        )

    def test_render_systemd_unit_orders_only_core_after_docker(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dep = DeploymentConfig(mode="hybrid", data_dir=tmp)
            cfg = Path(tmp) / "engram.yaml"
            browser_unit = cli_system.render_systemd_unit("browser", cfg, dep)
            core_unit = cli_system.render_systemd_unit("core", cfg, dep)
            t3_unit = cli_system.render_systemd_unit("t3-bridge", cfg, dep)
            self.assertIn("After=network-online.target\n", browser_unit)
            self.assertIn("After=network-online.target engram-docker.service\n", core_unit)
            self.assertIn("After=network-online.target\n", t3_unit)

    def test_ufw_offer_opens_lan_ports_with_ma_8095_and_no_docker_bridge_rules(self) -> None:
        linux_x64 = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)

        def run_offer(yaml_text: str) -> list[tuple[list[tuple[int, str]], str]]:
            calls: list[tuple[list[tuple[int, str]], str]] = []

            def fake_configure(ports, subnet):
                calls.append((list(ports), subnet))
                return True

            with tempfile.TemporaryDirectory() as tmp:
                cfg = Path(tmp) / "engram.yaml"
                cfg.write_text(yaml_text, encoding="utf-8")
                with (
                    patch.object(engram_cli, "ufw_is_enabled", return_value=True),
                    patch.object(engram_cli, "detect_lan_ip", return_value="192.0.2.10"),
                    patch.object(engram_cli, "_prompt_bool", return_value=True),
                    patch.object(engram_cli, "configure_ufw_lan_ports", side_effect=fake_configure),
                ):
                    engram_cli._offer_ufw_lan_ports(cfg, linux_x64)
            return calls

        for mode in ("hybrid", "docker"):
            yaml_text = (
                "deployment:\n"
                f'  mode: "{mode}"\n'
                "server:\n"
                "  tts:\n"
                "    public_port: 18095\n"
                "  web:\n"
                "    public_port: 18099\n"
                "media:\n"
                "  music_assistant:\n"
                "    host_port: 8096\n"
            )
            calls = run_offer(yaml_text)
            self.assertEqual(len(calls), 1)
            ports, subnet = calls[0]
            self.assertEqual(subnet, "192.0.2.0/24")
            self.assertEqual(
                ports,
                [
                    (18095, "ENGRAM LAN TTS"),
                    (18099, "ENGRAM Web UI"),
                    (8095, "ENGRAM Music Assistant"),
                ],
            )
            self.assertFalse(any(s == "172.16.0.0/12" for _, s in calls))

    def test_status_reports_ma_port_8095_on_linux_and_host_port_on_macos(self) -> None:
        linux_x64 = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        mac_arm = HostInfo(os_name="darwin", arch="arm64", docker_arch="arm64", is_ubuntu_debian=False)

        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "engram.yaml"
            for mode in ("hybrid", "docker"):
                cfg.write_text(
                    "deployment:\n"
                    f'  mode: "{mode}"\n'
                    "media:\n"
                    "  music_assistant:\n"
                    "    host_port: 8096\n",
                    encoding="utf-8",
                )
                for host_info, expected_url in (
                    (linux_x64, "http://127.0.0.1:8095"),
                    (mac_arm, "http://127.0.0.1:8096"),
                ):
                    buf = io.StringIO()
                    with (
                        patch.object(engram_cli.HostInfo, "detect", return_value=host_info),
                        patch.object(engram_cli, "docker_container_status", return_value="running"),
                        patch.object(engram_cli, "_host_service_status", return_value="stopped"),
                        contextlib.redirect_stdout(buf),
                    ):
                        rc = engram_cli.cmd_status(argparse.Namespace(config=str(cfg)))
                    self.assertEqual(rc, 0, msg=f"mode={mode} os={host_info.os_name}")
                    self.assertIn(expected_url, buf.getvalue(), msg=f"mode={mode} os={host_info.os_name}")

    def test_example_yaml_and_schema_effort_and_mode_defaults(self) -> None:
        repo_root = Path(__file__).resolve().parents[2]
        example = load_yaml_file(repo_root / "engram.example.yaml")
        schema = json.loads((repo_root / "engram.schema.json").read_text(encoding="utf-8"))

        self.assertEqual(example["opencode"]["front_model"], "")
        self.assertEqual(example["opencode"]["front_effort"], "none")
        self.assertEqual(example["opencode"]["brain_model"], "")
        self.assertEqual(example["opencode"]["brain_effort"], "low")
        self.assertEqual(example["opencode"]["interactive_effort"], "low")
        self.assertEqual(example["opencode"]["background_effort"], "low")
        self.assertEqual(example["media"]["playback_mode"], "link")
        self.assertEqual(example["voice"]["pipeline_mode"], "realtime")

        oc_props = schema["properties"]["opencode"]["properties"]
        self.assertEqual(oc_props["front_model"]["default"], "")
        self.assertEqual(oc_props["front_effort"]["default"], "none")
        self.assertEqual(oc_props["front_effort"]["enum"], ["none", "low", "medium", "high"])
        self.assertEqual(oc_props["brain_model"]["default"], "")
        self.assertEqual(oc_props["brain_effort"]["default"], "low")
        self.assertEqual(oc_props["brain_effort"]["enum"], ["none", "low", "medium", "high"])
        self.assertEqual(oc_props["interactive_effort"]["default"], "low")
        self.assertEqual(oc_props["interactive_effort"]["enum"], ["none", "low", "medium", "high"])
        self.assertEqual(oc_props["background_effort"]["default"], "low")
        self.assertEqual(oc_props["background_effort"]["enum"], ["none", "low", "medium", "high"])
        self.assertEqual(schema["properties"]["media"]["properties"]["playback_mode"]["default"], "link")
        self.assertEqual(schema["properties"]["voice"]["properties"]["pipeline_mode"]["default"], "realtime")
        self.assertTrue(example["opencode"]["agent_browser_enabled"])
        self.assertNotIn("playwright_cli_enabled", example["opencode"])
        self.assertIn("agent_browser_enabled", oc_props)
        self.assertIn("playwright_cli_enabled", oc_props)
        br_props = schema["properties"]["media"]["properties"]["browser_bridge"]["properties"]
        self.assertEqual(br_props["gpu"]["enum"], ["auto", "enabled", "disabled"])
        self.assertEqual(br_props["shm_size"]["default"], "2g")
        self.assertEqual(br_props["cast_encoder"]["enum"], ["auto", "vaapi", "libx264"])
        self.assertEqual(example["media"]["browser_bridge"]["gpu"], "auto")
        self.assertEqual(example["media"]["browser_bridge"]["shm_size"], "2g")
        self.assertEqual(example["media"]["browser_bridge"]["cast_encoder"], "auto")

    def test_doctor_accepts_xtigervnc_and_reports_gpu(self) -> None:
        linux_x64 = HostInfo(os_name="linux", arch="x86_64", docker_arch="amd64", is_ubuntu_debian=True)
        with tempfile.TemporaryDirectory() as tmp:
            data_dir = Path(tmp) / "data"
            venv_py = data_dir / "venvs" / "browser-bridge" / "bin" / "python"
            venv_py.parent.mkdir(parents=True)
            venv_py.write_text("", encoding="utf-8")
            cfg = Path(tmp) / "engram.yaml"
            cfg.write_text(
                "deployment:\n"
                '  mode: "hybrid"\n'
                "  services:\n"
                '    core: "docker"\n'
                '    browser: "host"\n'
                '    ml_worker: "docker"\n'
                '    t3_bridge: "disabled"\n'
                f'  data_dir: "{data_dir}"\n',
                encoding="utf-8",
            )
            fake_bins = {
                "docker": "/usr/bin/docker",
                "Xtigervnc": "/usr/bin/Xtigervnc",
                "openbox": "/usr/bin/openbox",
                "pulseaudio": "/usr/bin/pulseaudio",
            }
            buf = io.StringIO()
            with (
                patch.object(engram_cli.HostInfo, "detect", return_value=linux_x64),
                patch.object(engram_cli.shutil, "which", side_effect=lambda name: fake_bins.get(name)),
                patch.object(engram_cli.subprocess, "run", return_value=type("R", (), {"returncode": 0})()),
                patch.object(engram_cli, "inspect_host_toolchains", return_value=[]),
                contextlib.redirect_stdout(buf),
            ):
                rc = engram_cli.cmd_doctor(argparse.Namespace(config=str(cfg)))
            out = buf.getvalue()
            self.assertEqual(rc, 0, msg=out)
            self.assertIn("Xtigervnc", out)
            self.assertIn("GPU (/dev/dri)", out)


if __name__ == "__main__":
    unittest.main()
