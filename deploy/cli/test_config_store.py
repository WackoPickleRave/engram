"""Unit tests for ENGRAM CLI deployment topology and host environment mapping."""

from __future__ import annotations

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from deploy.cli.config_store import (
    DeploymentConfig,
    HostInfo,
    build_host_core_env,
    load_yaml_file,
    parse_deployment_config,
    update_yaml_scalars,
    upsert_deployment_section,
)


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
        hybrid = DeploymentConfig(mode="hybrid")
        full_docker = DeploymentConfig(mode="docker")

        self.assertEqual([p.name for p in hybrid.compose_files(linux_x64)], ["docker-compose.yml", "docker-compose.hybrid.yml"])
        self.assertEqual([p.name for p in full_docker.compose_files(linux_x64)], ["docker-compose.yml", "docker-compose.linux.yml"])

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
                "codex": {"home": "/var/lib/engram/codex", "workdir": "/workspace"},
                "memory": {"obsidian_vault_path": "/custom/host/vault"},
                "server": {"web": {"public_port": 18099}, "tts": {"public_port": 18095}},
            }
            env = build_host_core_env(cfg_path, yaml_data, dep)
            self.assertEqual(env["ENGRAM_DEFAULT_QDRANT_URL"], "http://127.0.0.1:6333")
            self.assertEqual(env["ENGRAM_DEFAULT_ML_WORKER_URL"], "http://127.0.0.1:8093")
            self.assertTrue(env["CODEX_WORKDIR"].startswith(str(data_dir.resolve())))
            # Explicit custom host path must NOT be overridden by container remapping
            self.assertNotIn("OBSIDIAN_VAULT_PATH", env)
            state_dir = data_dir.resolve() / "data"
            self.assertEqual(env["CODEX_VOICE_THREAD_FILE"], str(state_dir / "voice_thread.json"))
            self.assertEqual(env["MEMORY_SEMANTIC_CACHE_FILE"], str(state_dir / "semantic_memory_cache.json"))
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
                "codex": {"voice_thread": {"file": "/custom/host/voice_thread.json"}},
                "memory": {"semantic_cache_file": "/custom/host/semantic_cache.json"},
            }
            with patch.dict(os.environ, {}, clear=True):
                env_custom = build_host_core_env(cfg_path, custom_yaml, dep)
            self.assertNotIn("CODEX_VOICE_THREAD_FILE", env_custom)
            self.assertNotIn("MEMORY_SEMANTIC_CACHE_FILE", env_custom)

            # Legacy env vars must NOT be shadowed by canonical defaults.
            legacy_env = {
                "VOICE_THREAD_FILE": "/legacy/voice_thread.json",
                "SEMANTIC_MEMORY_CACHE_FILE": "/legacy/semantic_cache.json",
            }
            with patch.dict(os.environ, legacy_env, clear=True):
                env_legacy = build_host_core_env(cfg_path, {}, dep)
            self.assertEqual(env_legacy["VOICE_THREAD_FILE"], "/legacy/voice_thread.json")
            self.assertEqual(env_legacy["SEMANTIC_MEMORY_CACHE_FILE"], "/legacy/semantic_cache.json")
            self.assertNotIn("CODEX_VOICE_THREAD_FILE", env_legacy)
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
                "codex:\n"
                '  working_model: "gpt-6.3-astra"  # working model comment\n',
                encoding="utf-8",
            )
            update_yaml_scalars(
                cfg,
                {
                    ("station", "ip"): "192.0.2.42",
                    ("station", "esphome_port"): 6054,
                    ("server", "web", "public_port"): 80,
                    ("codex", "working_model"): "gpt-5.4",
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
            self.assertEqual(parsed["codex"]["working_model"], "gpt-5.4")


if __name__ == "__main__":
    unittest.main()
