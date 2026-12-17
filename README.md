# ENGRAM

Персональный голосовой ИИ-ассистент на базе **OpenAI Codex**, использующий модифицированную **Яндекс Станцию 2** (`station-midi / yandexmidi`) как полностью локальный голосовой и мультимедийный терминал без доступа к интернету и облаку Яндекса.

## Интерфейс

### Пульт управления (Desktop)
Единая консоль управления Станцией 2: подсветка и яркость, медиаплеер, живой диалог с ассистентом, подтверждение действий и мониторинг фоновых агентных задач.

![Пульт управления ENGRAM](docs/screenshots/console-desktop.png)

### Граф семантической памяти (Qdrant)
Интерактивный граф тем, бесед, фактов и профиля владельца с весами связей и инспектором заметок.

![Граф памяти Qdrant](docs/screenshots/memory-graph.png)

### Библиотека и редактор скиллов Codex
Создание, редактирование и удаление скиллов прямо из веб-интерфейса с перезагрузкой контекста Codex.

![Редактор скиллов Codex](docs/screenshots/skills-editor.png)

### Встроенный онлайн-браузер и Google Cast
Просмотр и управление общим браузером агента в реальном времени (noVNC / CDP), переключение движков (`Chromium` / `Brave` / `Chrome`) и трансляция на Google Cast.

![Встроенный онлайн-браузер](docs/screenshots/system-browser.png)

### Мобильная версия и голосовой чат (Push-to-Talk)
Адаптивный мобильный интерфейс с компактными подтверждениями действий и голосовым вводом с озвучкой ответа прямо на телефоне.

<p align="center">
  <img src="docs/screenshots/console-mobile.png" alt="Мобильный интерфейс ENGRAM" width="320" />
</p>

## Зафиксированные параметры проекта

| Компонент | Решение / ограничения |
|---|---|
| **ENGRAM Station** | Яндекс Станция 2 (`station-midi / yandexmidi`), прошивка `0.369.1.46.4793639783.20261020.295` (root, SSH и защита от OTA получены). Работает строго в LAN без выхода в интернет. |
| **ENGRAM Server (prod)** | Сервер на **Linux (`x86_64` / `aarch64`)** без NVIDIA CUDA. Все серверные компоненты работают на CPU/ONNX. |
| **Среда разработки (dev)** | **macOS (Apple Silicon)** — разработка и локальная отладка до переноса на прод-сервер. |
| **Home Assistant** | **Не используется** в обязательном контуре: `engram-core` общается с `Pulsar` напрямую по ESPHome Native API. |
| **Авторизация Codex** | Штатная подписка ChatGPT (`codex login` / `codex app-server`), без обязательной отдельной оплаты OpenAI API. |

## Базовая архитектура (гибрид Rust Core + Python ML Worker)

- **Станция (`ENGRAM Station`):** [`Pulsar`](https://github.com/Morvex885/pulsar) без изменений (заменяет `maind`, переиспользует родные библиотеки VQE / AEC, спотеры, `hardvold`/ALSA, LED-панель `/dev/fb0`, кнопки и физический mute; даёт `ESPHome Native API` и `Sendspin` с встроенным ducking).
- **Ядро и MCP-серверы (Rust, `crates/`):**
  - `engram-esphome` — типизированный ESPHome Native API клиент (`prost` + `tokio` + `snow`, plaintext и Noise PSK).
  - `engram-core` — оркестратор диалога (FSM), barge-in, стриминг TTS WAV, JSON-RPC адаптер `codex app-server`, Web Device Auth, менеджер фоновых задач и изолированные HTTP-серверы (`:8095` LAN TTS / `:8099` loopback Admin & Dashboard `web/dashboard.html`).
  - `engram-media-mcp` и `engram-tasks-mcp` — нативные Rust MCP-серверы (`stdio` / HTTP JSON-RPC 2.0).
- **Тонкий ML-воркер (`services/ml-worker/`, Python CPU/ONNX, без CUDA):** изолированный внутренний HTTP-сервис (`:8093`) для `Silero VAD` (per-`session_id`), `GigaAM ONNX` / `faster-whisper int8` (STT) и `Silero TTS` / `Piper` (TTS).
- **Интеллектуальное ядро:** `OpenAI Codex` (`codex app-server`, JSON-RPC) — отдельный интерактивный голосовой тред + параллельные фоновые агентные треды, MCP, CLI.
- **Мультимедиа:** `Music Assistant` (`Sendspin`) + `Browser Audio Bridge` (`services/browser-audio-bridge/`) для произвольного веб-контента.

## Модели в голосовом контуре (`working_model` и `codex_realtime`)

В зависимости от `voice.pipeline_mode` в `engram.yaml` модели распределяются так:

- **Режим `codex_realtime` (двухуровневая схема):**
  1. **Голосовой слой (WebRTC Realtime v3)** — отдельная speech-to-speech модель на стороне OpenAI/Codex. Отвечает за живой приём речи, VAD, быструю голосовую реакцию и естественную озвучку результата. Выбирается на стороне Codex (`thread/realtime/start` без параметра `model`).
  2. **Рабочий / агентский слой (`codex.working_model`, по умолчанию `gpt-6.3-astra`)** — модель привязанного треда Codex и фоновых воркеров (`engram-tasks-mcp`). Когда realtime-слою нужно выполнить реальное действие (скиллы, MCP-инструменты, память Qdrant, браузер `playwright-cli`, код), задача делегируется в этот тред, а готовый результат возвращается в realtime для озвучки.
- **Режим `local` (и `fallback_local`):** локальный STT (`GigaAM ONNX` / `faster-whisper`) → напрямую `codex.working_model` (`gpt-6.3-astra`) → локальный TTS (`Silero` / `Piper`).

Рабочая модель задаётся в `engram.yaml` через `codex.working_model` (или `CODEX_WORKING_MODEL`, поддерживается legacy-алиас `voice_model` / `CODEX_VOICE_MODEL`).

## Ключевые принципы

- Максимальное переиспользование штатного звука, микрофонного массива, VQE/эхоподавления и железа Станции 2.
- Полная сетевая изоляция Станции от интернета и облака Яндекса (аудио до ключевой фразы не покидает локальную сеть).
- Голосовое общение поверх непрерывной музыки с автоматическим приглушением (ducking) и перебиванием (barge-in).
- Независимая многозадачность: долгие агентные задачи не блокируют диалог и управление музыкой.
- Приоритет готовых решений перед собственной разработкой и полная обратимость изменений на устройстве.

## Установка и управление через CLI (`./engram`)

Для настройки, сборки и запуска ENGRAM на сервере (Linux `x86_64` / `aarch64`) и macOS используется единый Python-CLI `./engram` (работает на стандартной библиотеке Python 3, без внешних зависимостей).

### Режимы работы

- **`hybrid` (host-first, рекомендуется для локального сервера):**
  - На хосте: `engram-core` (веб-сервер UI/API, TTS, MCP-серверы) + локальный `codex` (использует `~/.codex` без мостов), а также по выбору `browser-audio-bridge` и `ml-worker`.
  - В Docker ([docker-compose.hybrid.yml](docker-compose.hybrid.yml)): инфраструктурные сервисы `music-assistant`, `engram-qdrant`, `engram-bark` и по умолчанию `engram-ml-worker` (проброшены на `127.0.0.1`).
- **`docker` (всё в Docker):**
  - Полный стек через Docker Compose + автоматический запуск `engram-t3-bridge` на хосте (чтобы `codex` внутри контейнера мог обращаться к локальному `t3`).

### Первичная установка и настройка

```bash
# 1. Запустить интерактивный мастер установки и настройки:
#    - спросит режим (hybrid/docker), где запускать browser и ml-worker, и нужен ли автозапуск;
#    - в фоне начнёт скачивать Docker-образы и собирать Web UI / Rust-бинари / Python venvs
#      (подробный лог пишется в ~/.local/share/engram/logs/setup-build.log);
#    - пока идёт скачивание и сборка, пошагово с пояснениями и примерами поможет заполнить
#      engram.yaml (IP и порт Станции 2, LAN IP сервера, порты, режим голоса, working_model Codex,
#      имя плеера Music Assistant, опционально Bark) и проверит конфиг через --check-config.
./engram setup

# 2. Проверить окружение, Docker, codex login и доступность Станции 2:
./engram doctor

# 3. Запустить весь стек:
./engram up
```

Неинтерактивная настройка (например, для быстрой переконфигурации):

```bash
./engram setup --non-interactive \
  --mode hybrid \
  --browser host \
  --ml-worker docker \
  --autostart
```

### Основные команды CLI

| Команда | Назначение |
|---|---|
| `./engram setup` | Интерактивная настройка режима, фоновая загрузка/сборка + мастер заполнения `engram.yaml` и автозапуск |
| `./engram configure` | Интерактивный мастер редактирования параметров `engram.yaml` (IP Станции, порты, `working_model` и др.) |
| `./engram doctor` | Проверка зависимостей на хосте (`docker`, `codex`, `ffmpeg`, `chromium`, `Xvfb`, `pulseaudio`), конфига и Станции 2 |
| `./engram build [--install-apt]` | Сборка `web/dist`, Rust release-бинарей и Python `.venv` для хостовых сервисов (с `--install-apt` доставит пакеты на Ubuntu/Debian) |
| `./engram up [--build]` | Запуск Docker-инфраструктуры и всех хостовых сервисов выбранного режима |
| `./engram down` | Остановка хостовых сервисов и Docker-контейнеров |
| `./engram restart [--build]` | Перезапуск всего стека |
| `./engram update [--no-pull] [--no-build] [--no-restart] [--pull-images]` | Обновление из Git (`git pull --ff-only`), пересборка хостовых и Docker-компонентов (в обоих режимах) и перезапуск |
| `./engram status` | Таблица всех сервисов: где работает (`host` / `docker` / `disabled`), статус и endpoint |
| `./engram logs [service] [-f]` | Просмотр логов (`core`, `browser`, `ml-worker`, `t3-bridge` или имя Docker-сервиса) |
| `./engram install-cli` | Создать симлинк `~/.local/bin/engram`, чтобы запускать `engram` из любой директории |
| `./engram run <service>` | Запуск одного хостового сервиса в foreground (используется `systemd`/`launchd`) |
| `./engram station setup` | Пошаговая подготовка Яндекс Станции 2 по SSH (бэкап, `/usr/bin/stat`, Pulsar, CamillaDSP, SSH hardening, OpenWrt) |
| `./engram station status` | Диагностика Станции 2: прошивка, OTA-защита, Pulsar, CamillaDSP, порты LAN |
| `./engram station camilladsp` | Кросс-компиляция, деплой и подключение CamillaDSP + `room-calibrator` к Pulsar |
| `./engram station harden-ssh` | Проверка (`--dry-run`) или снятие флага `-B` (пустой пароль) в Dropbear на Станции 2 |
| `./engram station rollback` | Безопасный откат `--camilladsp`, `--stat-shim` или `--pulsar` (с сохранением OTA-защиты и SSH) |

По умолчанию CLI читает `./engram.yaml`; другой файл можно указать флагом `--config /path/to/engram.yaml`.

### Подготовка Яндекс Станции 2 через CLI (`./engram station`)

Для Станции 2 с открытым SSH (`root@<ip>:2222`) и защитой от OTA (`yandex-noupdate.sh`) все ручные правки на устройстве автоматизированы:

```bash
# 1. Интерактивный мастер подготовки Станции 2:
#    - проверяет прошивку, RAM, MAC и статус yandex-noupdate.sh;
#    - сохраняет бэкап стоковых файлов в backups/station2/ (игнорируется Git);
#    - при необходимости ставит POSIX-шим /usr/bin/stat (нужен для Pulsar на BusyBox);
#    - скачивает и ставит последний Pulsar и фиксирует auto_update=0;
#    - собирает (armhf через Docker) и подключает CamillaDSP + room-calibrator в /data/camilladsp
#      с идемпотентным патчем boot.sh / supervise.sh и бэкапом (не трогая /etc/asound.conf);
#    - проверяет Dropbear SSH (-B) и печатает готовые команды OpenWrt для блокировки WAN.
./engram station setup

# 2. Проверить состояние Станции 2 в любой момент:
./engram station status

# 3. При необходимости откатить изменения:
./engram station rollback --camilladsp
./engram station rollback --pulsar --reboot
```

### Автозапуск после перезагрузки и хранение данных на хосте

- **Linux (Ubuntu/Debian):** при `autostart: true` мастер создаёт user-юниты `systemd` в `~/.config/systemd/user/engram-*.service` и включает их. Чтобы сервисы стартовали сразу после перезагрузки сервера без входа по SSH, убедитесь, что выполнен `sudo loginctl enable-linger $USER` (CLI подскажет, если потребуются права).
- **macOS:** создаются агенты `launchd` в `~/Library/LaunchAgents/com.engram.*.plist`.
- **Данные и логи хостовых сервисов:** по умолчанию хранятся в `~/.local/share/engram/` (`data/`, `logs/`, `run/`, `venvs/`, `browser-profiles/`, `workspace/`, `vault/`), а авторизация Codex — в `~/.codex/`. Путь можно переопределить в `deployment.data_dir` в `engram.yaml`.

### Конфигурация режима в `engram.yaml`

Выбранная топология сохраняется в секции `deployment:` файла `engram.yaml` (см. [engram.example.yaml](engram.example.yaml)):

```yaml
deployment:
  mode: "hybrid"            # hybrid | docker
  services:
    core: "host"            # host | docker
    browser: "host"         # host | docker
    ml_worker: "docker"     # host | docker
    t3_bridge: "auto"       # auto | host | disabled
  autostart: false          # true = systemd --user / launchd
  data_dir: ""              # пусто = ~/.local/share/engram
```

## Голосовой чат в браузере (Push-to-Talk) и локальный HTTPS

В веб-чате доступна кнопка микрофона (Push-to-Talk): запись уходит на `engram-core` (`POST /api/dialogue/voice`), распознаётся через `ml-worker` STT, обрабатывается в общем треде Codex и озвучивается обратно **только на вашем телефоне/ноутбуке** (Станция 2 дома остаётся бесшумной). Также любое сообщение ассистента в чате можно озвучить кнопкой «Озвучить».

### Локальный HTTPS для домена `.lan` (без выхода в интернет)

Браузеры (iOS Safari, Chrome) разрешают доступ к микрофону только по **HTTPS** (или на `http://localhost`). Если ENGRAM работает строго в локальной сети на домене вроде `engram.lan` (и/или через ваш домашний VPN), самый простой способ поднять доверенный локальный HTTPS — поставить перед веб-портом лёгкий reverse proxy **Caddy** с внутренним CA:

```caddyfile
# /etc/caddy/Caddyfile
engram.lan {
    tls internal
    reverse_proxy 127.0.0.1:18099
}
```

После запуска Caddy один раз установите его локальный корневой сертификат (`/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt`) на ваши устройства:
- **iPhone / iPad:** отправьте `root.crt` на телефон → *Настройки → Профиль загружен → Установить* → *Основные → Об этом устройстве → Доверие сертификатам* → включите доверие для Caddy Local Authority.
- **macOS:** откройте `root.crt` в «Связке ключей» → «Система» → «Всегда доверять».

После этого `https://engram.lan` работает с доверенным HTTPS и микрофоном без проброса портов и без внешних сервисов.

## Документация

- [AGENTS.md](AGENTS.md) — правила и ограничения репозитория для команды и агентов
- [docs/concept.md](docs/concept.md) — концепция и бизнес-требования проекта
- [docs/architecture-and-tz.md](docs/architecture-and-tz.md) — исследование кандидатов, целевая архитектура и обзор этапов
- [docs/phase0-validation.md](docs/phase0-validation.md) — пошаговый runbook и чек-лист Go/No-Go валидации `Pulsar` на Станции 2
- [docs/tz-phase1.md](docs/tz-phase1.md) — детальное инженерное ТЗ (Фаза 1 + контракты MCP Фаз 2–3)
