.PHONY: help setup doctor status sync-compose-env check-config config config-linux config-hybrid up up-linux down down-linux logs logs-linux ps ps-linux opencode-status test clippy compile benchmark hygiene secrets-check secrets-dir

COMPOSE_ENV := .engram.compose.env
COMPOSE := docker compose --env-file $(COMPOSE_ENV)
COMPOSE_LINUX := docker compose --env-file $(COMPOSE_ENV) -f docker-compose.yml -f docker-compose.linux.yml
COMPOSE_LINUX_GPU_FLAG = $$(if grep -qx 'BROWSER_GPU_DETECTED=1' "$(COMPOSE_ENV)" 2>/dev/null && ls /dev/dri/renderD* >/dev/null 2>&1; then echo "-f docker-compose.gpu.yml"; fi)
COMPOSE_HYBRID := docker compose --env-file $(COMPOSE_ENV) -f docker-compose.yml -f docker-compose.hybrid.yml
PYTHON ?= python3
ENGRAM_CONFIG ?= engram.yaml

help:
	@echo "ENGRAM Make targets:"
	@echo "  make setup              Interactive CLI setup (hybrid host-first vs full Docker, autostart)"
	@echo "  make doctor             Check host dependencies, Docker, OpenCode, and config"
	@echo "  make status             Show status of all host and Docker services"
	@echo "  make check-config       Validate engram.yaml schema and runtime settings"
	@echo "  make config             Validate base docker-compose.yml"
	@echo "  make config-linux       Validate Linux host-net compose override"
	@echo "  make config-hybrid      Validate hybrid (host-first) compose override"
	@echo "  make up                 Build & start full Docker stack"
	@echo "  make up-linux           Build & start Linux host-net Docker stack"
	@echo "  make down               Stop Docker stack"
	@echo "  make down-linux         Stop Linux host-net Docker stack"
	@echo "  make logs               Follow Docker stack logs"
	@echo "  make logs-linux         Follow Linux host-net Docker logs"
	@echo "  make ps                 Show Docker container status"
	@echo "  make ps-linux           Show Linux host-net container status"
	@echo "  make opencode-status    Check OpenCode CLI version and core /api/opencode/status"
	@echo "  make clippy             Run cargo clippy across all Rust crates"
	@echo "  make compile            Check Rust workspace & Python syntax"
	@echo "  make test               Run Rust workspace, CLI, browser-bridge & ML worker tests"
	@echo "  make benchmark          Measure local CPU/ONNX VAD/STT/TTS latencies"
	@echo "  make hygiene            Check tracked files for accidental secrets/LAN IPs"
	@echo "  make secrets-check      Alias for make hygiene"
	@echo "  make secrets-dir        Create gitignored ./secrets (browser credentials vault)"

setup:
	./engram setup

doctor:
	./engram doctor

status:
	./engram status

secrets-dir:
	@mkdir -p secrets

sync-compose-env: secrets-dir
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)"

check-config:
	cargo run -q -p engram-core --bin engram-core -- --check-config "$(ENGRAM_CONFIG)"

config:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	$(COMPOSE) config -q && echo "docker-compose.yml: OK"

config-linux:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	@gpu_flag="$(COMPOSE_LINUX_GPU_FLAG)"; \
	$(COMPOSE_LINUX) $$gpu_flag config -q && echo "docker-compose.yml + docker-compose.linux.yml$${gpu_flag:+ + docker-compose.gpu.yml}: OK"

config-hybrid:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	$(COMPOSE_HYBRID) config -q && echo "docker-compose.yml + docker-compose.hybrid.yml: OK"
	$(COMPOSE_HYBRID) -f docker-compose.hybrid.linux.yml config -q && echo "docker-compose.yml + docker-compose.hybrid.yml + docker-compose.hybrid.linux.yml: OK"
	$(COMPOSE_HYBRID) -f docker-compose.hybrid.linux.yml -f docker-compose.gpu.yml config -q && echo "docker-compose.yml + docker-compose.hybrid.yml + docker-compose.hybrid.linux.yml + docker-compose.gpu.yml: OK"

up: sync-compose-env
	$(COMPOSE) up -d --build

up-linux: sync-compose-env
	@gpu_flag="$(COMPOSE_LINUX_GPU_FLAG)"; \
	$(COMPOSE_LINUX) $$gpu_flag up -d --build

down:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	$(COMPOSE) down

down-linux:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	@gpu_flag="$(COMPOSE_LINUX_GPU_FLAG)"; \
	$(COMPOSE_LINUX) $$gpu_flag down

logs:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	$(COMPOSE) logs -f

logs-linux:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	@gpu_flag="$(COMPOSE_LINUX_GPU_FLAG)"; \
	$(COMPOSE_LINUX) $$gpu_flag logs -f

ps:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	$(COMPOSE) ps

ps-linux:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	@gpu_flag="$(COMPOSE_LINUX_GPU_FLAG)"; \
	$(COMPOSE_LINUX) $$gpu_flag ps

opencode-status:
	$(PYTHON) deploy/scripts/sync_compose_env.py --config "$(ENGRAM_CONFIG)" --output "$(COMPOSE_ENV)" --allow-example
	$(COMPOSE) exec engram-core opencode --version
	$(COMPOSE) exec engram-core sh -c 'curl -fsS "http://127.0.0.1:$${ENGRAM_ADMIN_HTTP_PORT:-8099}/api/opencode/status" && echo ""'

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

compile:
	cargo check --workspace --all-targets
	$(PYTHON) -m compileall -q services/ml-worker services/browser-audio-bridge deploy/scripts deploy/cli engram

test:
	cargo test --workspace
	$(PYTHON) -m unittest discover -s deploy/cli -p "test_*.py" -v
	@if [ -x "$(HOME)/.local/share/engram/venvs/browser-bridge/bin/python" ]; then \
		"$(HOME)/.local/share/engram/venvs/browser-bridge/bin/python" -m unittest discover -s services/browser-audio-bridge -p "test_*.py" -v; \
	elif $(PYTHON) -c "import aiohttp" >/dev/null 2>&1; then \
		$(PYTHON) -m unittest discover -s services/browser-audio-bridge -p "test_*.py" -v; \
	else \
		echo "Skipping services/browser-audio-bridge tests: aiohttp not installed (no browser-bridge venv or system aiohttp)."; \
	fi
	cd services/ml-worker && pytest -v

benchmark:
	$(PYTHON) deploy/scripts/benchmark_voice.py

secrets-check: hygiene

hygiene:
	@echo "Checking for accidental private LAN IPs or secrets in tracked files..."
	@status=0; \
	git grep -nE '192\.168\.10\.[0-9]+|sk-[A-Za-z0-9]{20,}' || status=$$?; \
	if [ "$$status" -eq 0 ]; then \
	  echo "Secret hygiene check FAILED."; \
	  exit 1; \
	elif [ "$$status" -ne 1 ]; then \
	  echo "git grep error (exit $$status)."; \
	  exit "$$status"; \
	fi
	@echo "Secret hygiene check passed."
