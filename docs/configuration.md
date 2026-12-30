# Справочник конфигурации ENGRAM (`engram.yaml`)

Этот документ описывает все параметры `engram.yaml`, их соответствие переменным окружения, значения по умолчанию, допустимые диапазоны и влияние на поведение системы.

## Приоритет источников конфигурации

При запуске `engram-core` значения объединяются в следующем порядке (каждый следующий уровень перекрывает предыдущий):

1. **Топологические значения по умолчанию** от Docker Compose / CLI (`ENGRAM_DEFAULT_<KEY>`).
2. **Файл `engram.yaml`** (валидируется по схеме `engram.schema.json`). Путь задаётся через `ENGRAM_CONFIG`, иначе ищется в стандартных путях.
3. **Явные переменные окружения ОС** (непустые значения имеют высший приоритет; для `SENDSPIN_PREFERRED_FORMAT` допускается и пустая строка, чтобы сбросить формат).

> **Примечание:** настройки, изменённые через веб-интерфейс (режим голосового контура, диалог, режим медиа), сохраняются в JSON-файлах состояния (`voice_settings.json`, `dialogue_settings.json`, `media_settings.json`) и имеют приоритет над стартовым значением из `engram.yaml`.

### Применение изменений и проверка

После правки `engram.yaml`:

```bash
make check-config
```

Для перезапуска:
- **Hybrid-режим (Linux + `autostart: true`):** `systemctl --user restart engram-core.service` (если менялись только параметры `engram-core`, Docker перезапускать не нужно).
- **Любой режим / изменение Docker-параметров:** `./engram restart`.

---

## `station` — Яндекс Станция 2 (Pulsar / ESPHome API)

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `station.ip` | `STATION_IP` | `""` | string | LAN IP или локальный хостнейм Станции 2 (например, `192.168.x.x` или `station2.lan`). |
| `station.mac` | `STATION_MAC` | `""` | string | MAC-адрес Станции 2 (используется для идентификации и шаблонов). |
| `station.esphome_port` | `STATION_ESPHOME_PORT` | `6053` | int `1–65535` | Порт ESPHome Native API на Pulsar. |
| `station.noise_psk` | `STATION_ESPHOME_NOISE_PSK` | `""` | string (base64) | Необязательный Noise PSK для шифрования канала ESPHome API. |
| `station.reconnect_min_sec` | `STATION_RECONNECT_MIN_SEC` | `1.0` | float `>= 0.1` | Начальная задержка перед переподключением к Станции при обрыве связи. |
| `station.reconnect_max_sec` | `STATION_RECONNECT_MAX_SEC` | `30.0` | float `>= 0.1` | Максимальная задержка экспоненциального backoff при переподключении. |
| `station.mock_mode` | `ENGRAM_STATION_MOCK` | `false` | bool | Включает эмуляцию Станции без реального подключения по сети. |
| `station.room_correction.url` | `STATION_ROOM_CORRECTION_URL` | `""` | string (URL) | Адрес HTTP-сервера CamillaDSP / room-calibrator на Станции (например, `http://station2.lan:1235`). Пусто — функция отключена. |
| `station.room_correction.timeout_secs` | `STATION_ROOM_CORRECTION_TIMEOUT_SECS` | `90` | int `>= 1` | Таймаут HTTP-запросов к room-calibrator (включая замеры/пересчёт фильтров). |

---

## `server` — HTTP-сервер, веб-интерфейс и announce URL

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `server.log_level` | `ENGRAM_LOG_LEVEL` | `"INFO"` | `TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR` | Уровень логирования `engram-core`. |
| `server.demo_mode` | `ENGRAM_DEMO_MODE` | `false` | bool | Запускает интерфейс и API в демонстрационном режиме (отключает проверку `announce.public_host`). |
| `server.tts.bind_host` | `ENGRAM_HOST` | `"0.0.0.0"` | string | Интерфейс, на котором слушает HTTP-сервер раздачи TTS WAV и Cast-потоков. |
| `server.tts.port` | `ENGRAM_TTS_HTTP_PORT` | `8095` | int `1–65535` | Внутренний порт слушателя TTS/аудио. |
| `server.tts.public_port` | `ENGRAM_PUBLIC_PORT` | `18095` | int `1–65535` | Внешний порт слушателя TTS/аудио на хосте (должен быть доступен со Станции 2). |
| `server.tts.clip_ttl_sec` | `ENGRAM_TTS_CLIP_TTL_SEC` | `60.0` | float `>= 1` | Время жизни временных сгенерированных TTS-клипов в памяти/буфере. |
| `server.web.bind_host` | `ENGRAM_ADMIN_BIND_HOST` / `ENGRAM_ADMIN_HOST` | `"0.0.0.0"` (YAML) / `"127.0.0.1"` (code) | string | Интерфейс единого веб-порта (Web UI, Backend API и reverse proxy для Bark). |
| `server.web.port` | `ENGRAM_ADMIN_HTTP_PORT` | `8099` | int `1–65535` | Внутренний порт веб-сервера. |
| `server.web.public_port` | `ENGRAM_ADMIN_PUBLIC_PORT` | `18099` (YAML/schema) / `server.web.port` (code) | int `1–65535` | Внешний порт на хосте. Можно указать `80`, чтобы открывать `http://engram.lan/` без порта. |
| `server.web.public_url` | `ENGRAM_ADMIN_PUBLIC_URL` | `""` | string (URL) | Публичный адрес для ссылок в интерактивных push-уведомлениях (например, `http://engram.lan/`). |
| `server.web.admin_token` | `ENGRAM_ADMIN_TOKEN` | `""` | string (secret) | Необязательный Bearer-токен для защиты изменяющих `/api/*` маршрутов. Пусто — без авторизации (для доверенной LAN). |
| `server.announce.public_base_url` | `ANNOUNCE_PUBLIC_BASE_URL` | `""` | string (URL) | Полный базовый URL, по которому Станция 2 забирает TTS/Cast аудио. Если задан, перекрывает `public_host` + `public_port`. |
| `server.announce.public_host` | `ANNOUNCE_PUBLIC_HOST` | `""` | string | LAN IP или локальное имя сервера, доступное со Станции 2. Обязательно вне `demo_mode`, если задан `station.ip`. |
| `server.announce.public_port` | `ANNOUNCE_PUBLIC_PORT` | `18095` | int `1–65535` | Порт для формирования announce URL (если не задан, наследует `server.tts.public_port`). |

---

## `notifications.bark` — Push-уведомления на телефон

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `notifications.bark.server_url` | `BARK_SERVER_URL` | `""` (встроенный) / `http://engram-bark:8080` | string (URL) | Адрес upstream Bark-сервера. Пусто — встроенный `engram-bark`, либо облачный `https://api.day.app`. |
| `notifications.bark.public_hosts` | `BARK_PUBLIC_HOST` | `[]` | string[] | Список доменов, которые на едином веб-порту проксируются напрямую на корень Bark (например, `["bark.engram.lan"]`). |
| `notifications.bark.device_key` | `BARK_DEVICE_KEY` | `""` | string (secret) | Ключ устройства из приложения Bark на iOS. |
| `notifications.bark.default_group` | `BARK_DEFAULT_GROUP` | `"ENGRAM"` | string | Имя группы уведомлений по умолчанию в Bark. |
| `notifications.bark.default_sound` | `BARK_DEFAULT_SOUND` | `""` | string | Имя звука уведомления в Bark (пусто — системный по умолчанию). |
| `notifications.bark.notify_background_tasks` | `BARK_NOTIFY_BACKGROUND_TASKS` | `true` | bool | Отправлять ли Bark-уведомления о завершении/ошибках фоновых задач. |
| `notifications.bark.timeout_sec` | `BARK_TIMEOUT_SEC` | `10.0` | float `1–60` | Таймаут HTTP-запроса при отправке push-уведомления (ограничивается в `1.0..=60.0`). |
| `notifications.bark.host_port` | `BARK_HOST_PORT` | `8085` | int `1–65535` | Loopback-порт контейнера `engram-bark` в режиме `docker-compose.linux.yml`. |

---

## `voice` — Голосовой контур (`local` и `realtime`)

### Общие настройки `voice`

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `voice.pipeline_mode` | `VOICE_PIPELINE_MODE` | `"realtime"` (YAML/schema) / `"local"` (code fallback) | `local`, `realtime` | `local` — локальный контур VAD → STT → OpenCode (`qwen3.8-omni-flash`) → TTS через `ml-worker`. `realtime` — потоковое голосовое общение напрямую по WebSocket с `qwen3.8-omni-flash-realtime` (16 kHz PCM16 in / 24 kHz PCM16 out, делегирование действий через `ask_engram_agent` в OpenCode). Переключается и в UI (`Система → Голос и Аудио`). |
| `voice.models_dir` | `ENGRAM_MODELS_DIR` | `"/var/lib/engram/models"` | string (path) | Каталог с локальными ML-моделями (VAD/STT/TTS/embeddings). |
| `voice.settings_file` | `VOICE_SETTINGS_FILE` | `"/var/lib/engram/data/voice_settings.json"` | string (path) | Файл сохранения выбранного в UI `pipeline_mode`. |

### `voice.vad` — Детектор речи (Silero VAD, режим `local`)

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `voice.vad.threshold` | `VAD_THRESHOLD` | `0.45` | float `0–1` | Порог вероятности речи. Выше — меньше ложных срабатываний на шум, но тихая речь может обрезаться. |
| `voice.vad.min_speech_ms` | `VAD_MIN_SPEECH_MS` | `150` | int `>= 1` | Минимальная длительность речи (мс), чтобы считать её началом высказывания. |
| `voice.vad.silence_end_ms` | `VAD_SILENCE_END_MS` | `900` | int `>= 1` | Пауза тишины (мс), после которой фраза считается завершённой. |
| `voice.vad.no_speech_timeout_sec` | `VAD_NO_SPEECH_TIMEOUT_SEC` | `6.0` | float `>= 0.5` | Сколько ждать начала речи после активации, прежде чем закрыть окно. |
| `voice.vad.max_utterance_sec` | `VAD_MAX_UTTERANCE_SEC` | `45.0` | float `>= 1` | Максимальная длительность одной непрерывной реплики пользователя. |
| `voice.vad.max_sessions` | `VAD_MAX_SESSIONS` | `4` | int `>= 1` | Лимит одновременных VAD-сессий в `ml-worker`. |

### `voice.stt` — Распознавание речи (режим `local`)

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `voice.stt.engine` | `STT_ENGINE` | `"gigaam_onnx"` | `gigaam_onnx`, `faster_whisper` | Движок распознавания речи. `gigaam_onnx` быстрее на CPU для русского языка; `faster_whisper` универсальнее. |
| `voice.stt.model` | `STT_MODEL` | `"v4_e2e_ctc"` | string | Идентификатор модели STT (для выбранного движка). |
| `voice.stt.quantization` | `STT_QUANTIZATION` | `"int8"` | `int8`, `none` | Квантование весов STT для ускорения инференса на CPU без GPU. |

### `voice.tts` — Синтез речи (режим `local`)

Частота дискретизации выбирается автоматически: каждый локальный движок всегда синтезирует в лучшем поддерживаемом качестве до 44100 Гц включительно (`supertonic` — 44100 Гц, `silero` — 24000 Гц, `piper` — нативная частота модели, по умолчанию 22050 Гц).

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `voice.tts.engine` | `TTS_ENGINE` | `"supertonic"` | `supertonic`, `silero`, `piper` | Движок локального синтеза речи (по умолчанию `supertonic` — Supertonic 3 ONNX CPU, без PyTorch). |
| `voice.tts.voice` | `TTS_VOICE` | `"F4"` | `M1–M5`, `F1–F5` | Пресет голоса для Supertonic 3 (приоритетнее `speaker` при `engine: "supertonic"`). |
| `voice.tts.speaker` | `TTS_SPEAKER` | `"baya"` | string | Имя голоса/спикера (для `silero`/`piper` или fallback, если `voice` не задан). |
| `voice.tts.speed` | `TTS_SPEED` | `1.05` | float `0.7–2.0` | Скорость речи для Supertonic 3. |
| `voice.tts.steps` | `TTS_SUPERTONIC_STEPS` | `7` | int `1–100` | Число шагов диффузии Supertonic 3 (`5` — быстрее на CPU, `7` — баланс по умолчанию, `8–12` — выше качество). |
| `voice.tts.num_threads` | `TTS_NUM_THREADS` | `null` | int `>= 1` или `null` | Число CPU-потоков для TTS (`null` = авто, `min(4, cpu_count)`). |
| `voice.tts.streaming_single_http` | `TTS_STREAMING_SINGLE_HTTP` | `true` | bool | Стримить ответ по предложениям в рамках одного HTTP-соединения для снижения задержки первого слова. |
| `voice.tts.normalization` | `TTS_NORMALIZATION` | `"tts"` | `none`, `tts`, `chat_and_tts` | Нормализация текста для озвучки (числа, символы, единицы измерения). |
| `voice.tts.chunker.min_first_chars` | `TTS_CHUNKER_MIN_FIRST_CHARS` | `18` | int `10–150` | Минимальная длина первого фрагмента до раннего разбиения по клаузе. |
| `voice.tts.chunker.min_first_words` | `TTS_CHUNKER_MIN_FIRST_WORDS` | `3` | int `1–12` | Минимальное число слов в первом фрагменте до раннего разбиения. |

### `voice.realtime` — Qwen 3.8 Omni Realtime (прямой WebSocket, без WebRTC/Opus)

Использует `qwen3.8-omni-flash-realtime` поверх прямого WebSocket (16 kHz mono PCM16 на вход, 24 kHz mono PCM16 на выход, `semantic_vad`, отмена ответа через `response.cancel`) с единственным инструментом `ask_engram_agent`, перенаправляющим сложные запросы и вызовы MCP/скиллов в постоянную сессию OpenCode (`qwen3.8-omni-flash`).

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `voice.realtime.model` | `REALTIME_MODEL` | `"qwen3.8-omni-flash-realtime"` | string | Идентификатор голосовой Realtime-модели Alibaba Cloud Model Studio / DashScope. |
| `voice.realtime.ws_url` | `REALTIME_WS_URL` | `""` (выводится как `wss://{workspace_id}.{region}.maas.aliyuncs.com/api-ws/v1/realtime`) | string (URL) | WebSocket endpoint Qwen 3.8 Omni Realtime. Если пусто — выводится автоматически из `opencode.workspace_id` и `opencode.region`. |
| `voice.realtime.voice` | `REALTIME_VOICE` | `"Tina"` | string | Имя голоса Realtime-сессии (по умолчанию `Tina`). |
| `voice.realtime.turn_detection` | `REALTIME_TURN_DETECTION` | `"semantic_vad"` | `semantic_vad`, `server_vad` | Режим детекции границ реплики на стороне Realtime WebSocket (по умолчанию `semantic_vad`). |
| `voice.realtime.fallback_local` | `REALTIME_FALLBACK_LOCAL` | `true` | bool | При сбое WebSocket автоматически переключаться на локальный контур STT/TTS. |
| `voice.realtime.idle_timeout_sec` | `REALTIME_IDLE_TIMEOUT_SEC` | `600.0` | float `>= 1` | Время простоя, после которого неактивная WebSocket-сессия закрывается. |
| `voice.realtime.input_gain` | `REALTIME_INPUT_GAIN` | `3.0` | float `0.5–8.0` | Базовое усиление **микрофона** (16 kHz PCM16 со Станции в Realtime WebSocket). На громкость ответа не влияет. Не-конечные значения сбрасываются на `3.0`. |
| `voice.realtime.agc_max_gain` | `REALTIME_AGC_MAX_GAIN` | `48.0` | float `1.0–64.0` | Потолок автоматической регулировки усиления (AGC) микрофона. Помогает слышать тихую речь издалека. |
| `voice.realtime.noise_gate_peak` | `REALTIME_NOISE_GATE_PEAK` | `55` | int `1–4000` | Порог пиковой амплитуды PCM16 для шумоподавления микрофона (значения `0` заменяются на `55`). |
| `voice.realtime.output_gain` | `REALTIME_OUTPUT_GAIN` | `3.0` | float `0.5–10.0` | **Громкость голоса ответа** для обоих режимов (`realtime` и `local`). В `realtime` применяется напрямую к 24 kHz PCM16 потоку; в локальном TTS (`supertonic`, `silero`, `piper`) масштабируется относительно `3.0` = `1.0×` (`0.5` → `~0.17×`, `10.0` → `~3.33×`). Оба пути проходят через мягкий лимитер (`apply_soft_gain`: линейно до `0.85` шкалы, выше — плавное `tanh`-сжатие без жёсткого клиппинга). Сырой пик для детекции тишины в Realtime считается **до** усиления. |
| `voice.realtime.prompt` | `REALTIME_PROMPT` | встроенный русский промпт | string | Системная инструкция для голосовой Realtime-сессии. Если пусто — используется встроенный шаблон. |

> **Как сделать голос ассистента громче?**
> Увеличьте `voice.realtime.output_gain` (например, до `4.0–6.0`, максимум `10.0`) в Веб-интерфейсе («Система → Голос и Аудио → Режим и диалог → Громкость голоса», применяется сразу и сохраняется в `engram.yaml`) или вручную в `engram.yaml`. Параметр `loudness_leveling` (CamillaDSP) временно обходится только во время нативного дакинга Pulsar (`DuckingMode::PulsarNative`), но не при активном дакинге BrowserBridge/Cast.

### `voice.ml_worker` — Python ML-воркер (`:8093`)

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `voice.ml_worker.url` | `ML_WORKER_URL` | `""` / `http://engram-ml-worker:8093` | string (URL) | Адрес `services/ml-worker`. Пусто — адрес подставляется автоматически по топологии Compose/CLI. |
| `voice.ml_worker.timeout_sec` | `ML_WORKER_TIMEOUT_SEC` | `60.0` | float `>= 1` | Общий таймаут запросов к `ml-worker` (STT/TTS/embeddings). |
| `voice.ml_worker.vad_timeout_sec` | `ML_WORKER_VAD_TIMEOUT_SEC` | `5.0` | float `>= 0.5` | Короткий таймаут для частых VAD-вызовов. |
| `voice.ml_worker.mock_mode` | `ENGRAM_ML_MOCK` | `false` | bool | Включает заглушки вместо загрузки ML-моделей. |
| `voice.ml_worker.skip_warmup` | `ML_WORKER_SKIP_WARMUP` | `false` | bool | Пропускает прогрев моделей при старте `ml-worker` (быстрее старт, но медленнее первый запрос). |

---

## `opencode` — OpenCode V2 (`opencode serve`), Qwen 3.8 Omni и скиллы

`engram-core` общается с `opencode serve` по HTTP REST + SSE (`127.0.0.1:4096`), а быстрые разговорные ответы и озвучку итогов выполняет через `VoiceFrontClient` напрямую поверх OpenAI-совместимого `/chat/completions`. В генерируемый `opencode.json` подставляется ключ через `{env:OPENCODE_PROVIDER_API_KEY}`, регистрируются MCP-серверы `engram-media-mcp`, `engram-tasks-mcp`, `engram-memory-mcp` (`mcp.servers.*`), а для агентов `engram_voice` и `engram_worker` поддерживаются раздельные модели и `reasoning_effort` (`front_model`/`front_effort` по умолчанию `working_model` + `"none"`, `brain_model`/`brain_effort` по умолчанию `working_model` + `"low"`; вариант `-notools` без `tool_choice` используется для фоновой консолидации памяти). Статус и перезагрузка доступны через `/api/opencode/status`, `/api/opencode/reload`, `/api/opencode/reload-status`.

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `opencode.transport` | `OPENCODE_TRANSPORT` | `"managed"` | `managed`, `http` | Режим работы с `opencode serve`: `managed` — `engram-core` сам запускает и перезапускает процесс; `http` — подключение к внешнему серверу по `opencode.server_url`. |
| `opencode.bin` | `OPENCODE_BIN` | `"opencode"` | string | Путь или имя исполняемого файла OpenCode CLI (`opencode serve`). |
| `opencode.port` | `OPENCODE_PORT` | `4096` | int `1–65535` | Локальный порт `opencode serve` в режиме `managed`. |
| `opencode.server_url` | `OPENCODE_SERVER_URL` | `""` | string (URL) | Адрес HTTP REST + SSE сервера `opencode serve`. Если пусто — в режиме `managed` используется `http://127.0.0.1:<opencode.port>`. |
| `opencode.server_password` | `OPENCODE_SERVER_PASSWORD` (fallback `OPENCODE_PASSWORD`) | `""` | string (secret) | Пароль авторизации для `opencode serve`. Если пусто — в режиме `managed` генерируется автоматически при запуске. |
| `opencode.workdir` | `OPENCODE_WORKDIR` | `"/workspace"` | string (path) | Рабочая директория агента OpenCode. |
| `opencode.home` | `OPENCODE_HOME` | `"/var/lib/engram/opencode"` | string (path) | Каталог состояния и конфигурации OpenCode (том `opencode_home`, генерируемый `opencode.json`). |
| `opencode.skills_host_dir` | — (CLI/Compose) | `"./data/skills"` | string (path) | Хостовый каталог персональных скиллов (сидируется из `./core/skills`, не попадает в git). |
| `opencode.skills_dir` | `ENGRAM_SKILLS_DIR` | `"/var/lib/engram/skills"` | string (path) | Путь к каталогу скиллов в рантайме (линкуется в `<opencode.home>/config/opencode/skills` и `$HOME/.agents/skills`). |
| `opencode.provider` | `OPENCODE_PROVIDER` | `"qwen"` | string | Идентификатор LLM-провайдера в генерируемом `opencode.json`. |
| `opencode.api_key` | `OPENCODE_API_KEY` / `OPENCODE_PROVIDER_API_KEY` / `DASHSCOPE_API_KEY` | `""` | string (secret) | API-ключ Alibaba Cloud Model Studio / DashScope. Инжектируется в `opencode.json` как `{env:OPENCODE_PROVIDER_API_KEY}` (без OAuth device-code login). |
| `opencode.region` | `OPENCODE_REGION` | `"ap-southeast-1"` | string | Регион Alibaba Cloud Model Studio (например, `ap-southeast-1`, `cn-beijing`, `us-east-1`), используется вместе с `workspace_id` для автовывода `base_url` и `voice.realtime.ws_url`. |
| `opencode.workspace_id` | `OPENCODE_WORKSPACE_ID` | `""` | string | Идентификатор workspace в Alibaba Cloud Model Studio. Требуется для автоматического вывода `opencode.base_url` и `voice.realtime.ws_url` из `opencode.region` (если URL не заданы явно). |
| `opencode.base_url` | `OPENCODE_BASE_URL` | `""` | string (URL) | OpenAI-совместимый HTTP endpoint провайдера Alibaba Cloud Model Studio (например, `https://{workspace_id}.{region}.maas.aliyuncs.com/compatible-mode/v1`). Если пусто — выводится из `opencode.workspace_id` и `opencode.region`. (Для адреса локального `opencode serve` используйте `opencode.server_url`.) |
| `opencode.working_model` | `OPENCODE_WORKING_MODEL` | `"qwen3.8-omni-flash"` | string | Базовая модель OpenCode по умолчанию (используется как fallback для `front_model` и `brain_model`, а также для консолидации `-notools` и делегирования из `realtime`). |
| `opencode.front_model` | `OPENCODE_FRONT_MODEL` | `""` | string | Опциональная быстрая разговорная модель для `VoiceFrontClient` и агента `engram_voice`. Если пусто — используется `opencode.working_model`. |
| `opencode.front_effort` | `OPENCODE_FRONT_EFFORT` | `"none"` | `none`, `low`, `medium`, `high` | Уровень `reasoning_effort` для `VoiceFrontClient` и `engram_voice` (по умолчанию `"none"` — отключает thinking для минимальной задержки первого слова; для моделей Qwen также передаёт `enable_thinking: false`). |
| `opencode.brain_model` | `OPENCODE_BRAIN_MODEL` | `""` | string | Опциональная модель фонового исполнителя `engram_worker` (инструменты, браузер, многошаговые задачи). Если пусто — используется `opencode.working_model`. |
| `opencode.brain_effort` | `OPENCODE_BRAIN_EFFORT` | `"low"` | `none`, `low`, `medium`, `high` | Уровень `reasoning_effort` для фоновых воркеров `engram_worker` (по умолчанию `"low"`; если пусто — наследует `opencode.background_effort`). |
| `opencode.interactive_effort` | `OPENCODE_INTERACTIVE_EFFORT` | `"low"` | `none`, `low`, `medium`, `high` | Уровень `reasoning_effort` для прямых интерактивных вызовов OpenCode (fallback, когда `VoiceFrontClient` отключён). |
| `opencode.background_effort` | `OPENCODE_BACKGROUND_EFFORT` | `"low"` | `none`, `low`, `medium`, `high` | Устаревший алиас / fallback для `opencode.brain_effort` (уровень `reasoning_effort` фоновых воркеров `engram_worker`, по умолчанию `"low"`). |
| `opencode.tool_choice` | `OPENCODE_TOOL_CHOICE` | `"auto"` | string (`auto`, `required`, `none`) | Режим выбора MCP и встроенных инструментов моделью (по умолчанию `"auto"`). |
| `opencode.reasoning_summary` | `OPENCODE_REASONING_SUMMARY` | `"concise"` | `none`, `concise`, `auto`, `detailed` | Формат краткого резюме рассуждений агента. |
| `opencode.permission_mode` | `OPENCODE_PERMISSION_MODE` | `"allow"` | `allow`, `ask`, `read-only` | Политика выполнения инструментов/команд OpenCode (`allow` — без подтверждения, `ask` — запрашивать подтверждение, `read-only` — только чтение). |
| `opencode.tool_progress_feedback_sec` | `OPENCODE_TOOL_PROGRESS_SEC` | `3.0` | float `>= 0` | Задержка (с) перед голосовой/UI-индикацией прогресса, если инструмент выполняется долго. |
| `opencode.approval_timeout_sec` | `OPENCODE_APPROVAL_TIMEOUT_SEC` | `30.0` | float `>= 1` | Таймаут ожидания подтверждения tool-call внутри клиента OpenCode. |
| `opencode.mock_mode` | `ENGRAM_OPENCODE_MOCK` | `false` | bool | Включает mock-режим OpenCode без реального вызова `opencode serve`. |
| `opencode.agent_browser_enabled` | `AGENT_BROWSER_ENABLED` | `true` | bool | Разрешает агенту автоматизацию общего браузера через `agent-browser` (поддерживается устаревший алиас `opencode.playwright_cli_enabled`). |

### `opencode.voice_thread` — Жизненный цикл и обслуживание макросессии (`voice_main`)

Макросессия (`threads` в `engram.db`) управляется по двухконтурным порогам (мягкое сжатие, idle-ротация после тишины и жёсткие лимиты). При ротации старый тред закрывается в SQLite, для нового треда формируется zero-LLM **Soft Handoff** (`rolling_summary` + до 2 последних пар реплик, не более 1500 символов), а фоновая консолидация памяти в Qdrant/Obsidian выполняется отдельно `MemoryConsolidator` по водяным знакам `consolidated_at_ms` в `engram.db` под стабильным `episode_id` (`episode:thread:<thread_id>`).

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `opencode.voice_thread.compact_tokens` | `OPENCODE_VOICE_THREAD_COMPACT_TOKENS` | `160000` | int `>= 0` | Порог эффективных токенов для компактного сжатия истории активной сессии (`0` — отключено). |
| `opencode.voice_thread.compact_turns` | `OPENCODE_VOICE_THREAD_COMPACT_TURNS` | `40` | int `>= 0` | Порог числа ходов с момента старта/прошлого сжатия для запуска compaction (`0` — отключено). |
| `opencode.voice_thread.rotate_max_tokens` | `OPENCODE_VOICE_THREAD_ROTATE_MAX_TOKENS` | `320000` | int `>= 0` | Жёсткий лимит эффективных токенов, при достижении которого тред закрывается и открывается новый со Soft Handoff (`0` — отключено). |
| `opencode.voice_thread.rotate_max_turns` | `OPENCODE_VOICE_THREAD_ROTATE_MAX_TURNS` | `100` | int `>= 0` | Жёсткий лимит общего числа ходов в одном треде до ротации (`0` — отключено). |
| `opencode.voice_thread.rotate_max_age_hours` | `OPENCODE_VOICE_THREAD_ROTATE_MAX_AGE_HOURS` | `24` | int `>= 0` | Максимальный возраст треда (часы) до ротации (`0` — отключено). |
| `opencode.voice_thread.rotate_idle_sec` | `OPENCODE_VOICE_THREAD_ROTATE_IDLE_SEC` | `600.0` | float `>= 0` | Пауза тишины с последнего хода пользователя (сек), после которой срабатывает мягкая idle-ротация при накопленном контексте (`rotate_soft_tokens` / `rotate_soft_turns`). |
| `opencode.voice_thread.rotate_soft_tokens` | `OPENCODE_VOICE_THREAD_ROTATE_SOFT_TOKENS` | `60000` | int `>= 0` | Мягкий порог эффективных токенов для idle-ротации после `rotate_idle_sec` (`0` — отключено). |
| `opencode.voice_thread.rotate_soft_turns` | `OPENCODE_VOICE_THREAD_ROTATE_SOFT_TURNS` | `12` | int `>= 0` | Мягкий порог ходов для idle-ротации после `rotate_idle_sec` (`0` — отключено). |
| `opencode.voice_thread.stale_idle_hours` | `OPENCODE_VOICE_THREAD_STALE_IDLE_HOURS` | `4` | int `>= 0` | Простой (часы), после которого закрывается даже короткий активный тред (`>= 1` хода; `0` — отключено). |
| `opencode.voice_thread.maintenance_idle_sec` | `OPENCODE_VOICE_THREAD_MAINTENANCE_IDLE_SEC` | `15.0` | float `0–600` | Пауза простоя в `Idle` перед запуском фонового обслуживания треда (compaction/ротация), чтобы не тормозить живой разговор. |
| `opencode.voice_thread.file` | `OPENCODE_VOICE_THREAD_FILE` | `"/var/lib/engram/data/voice_thread.json"` | string (path) | Legacy-файл метаданных голосовой сессии (используется для однократного импорта при пустой БД `engram.db` и как fallback без БД). |

---

## `dialogue` — FSM диалога и голосовые уведомления

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `dialogue.follow_up_timeout_sec` | `FOLLOW_UP_TIMEOUT_SEC` | `5.5` (YAML/schema) / `4.0` (code fallback) | float `>= 0` | Базовое окно ожидания продолжения диалога без слова активации. |
| `dialogue.approval_timeout_sec` | `APPROVAL_TIMEOUT_SEC` | `15.0` | float `>= 1` | Таймаут голосового подтверждения опасного/важного действия в FSM. |
| `dialogue.notify_idle_silence_sec` | `NOTIFY_IDLE_SILENCE_SEC` | `1.5` | float `>= 0` | Сколько тишины в `IDLE` выждать перед произнесением фонового уведомления. |
| `dialogue.notify_coalesce_window_sec` | `NOTIFY_COALESCE_WINDOW_SEC` | `12.0` | float `>= 0` | Окно группировки нескольких близких уведомлений в одну реплику. |
| `dialogue.notify_max_queue_size` | `NOTIFY_MAX_QUEUE_SIZE` | `32` | int `>= 1` | Максимальная длина очереди ожидающих голосовых уведомлений. |
| `dialogue.settings_file` | `DIALOGUE_SETTINGS_FILE` | `"/var/lib/engram/data/dialogue_settings.json"` | string (path) | Файл с настройками непрерывного диалога из веб-UI. |

---

## `media` — Музыка, Browser Audio Bridge, кэш и дискавери

### Общие настройки `media`

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `media.duck_volume` | `MEDIA_DUCK_VOLUME` | `20` | int `0–100` | Уровень приглушения фона (%) во время речи ассистента для BrowserBridge/Cast. На самой Станции Pulsar дополнительно дакит Sendspin нативно (до `0.15`). |
| `media.playback_mode` | `MEDIA_PLAYBACK_MODE` | `"link"` | `link`, `browser` | `link` — воспроизведение через Music Assistant и ссылки. `browser` — воспроизведение в общем Chromium + захват звука через `browser-audio-bridge`. |
| `media.browser_music_service` | `BROWSER_MUSIC_SERVICE` | `"youtube_music"` | string | Сервис по умолчанию в режиме `browser` (например, `youtube_music`). |
| `media.settings_file` | `MEDIA_SETTINGS_FILE` | `"/var/lib/engram/data/media_settings.json"` | string (path) | Файл сохранения настроек воспроизведения из веб-UI. |
| `media.cast_file` | `BROWSER_CAST_FILE` | `"/var/lib/engram/data/browser_cast.json"` | string (path) | Файл состояния привязки Google Cast устройств. |

### `media.music_assistant`

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `media.music_assistant.url` | `MUSIC_ASSISTANT_URL` | `""` / `http://music-assistant:8095` | string (URL) | Адрес Music Assistant API. |
| `media.music_assistant.token` | `MUSIC_ASSISTANT_TOKEN` | `""` | string (secret) | Токен API MA (если пусто — авто-bootstrap через `auth_file`). |
| `media.music_assistant.auth_file` | `MUSIC_ASSISTANT_AUTH_FILE` | `"/var/lib/engram/data/ma_auth.json"` | string (path) | Файл кэшированной авторизации Music Assistant. |
| `media.music_assistant.player_name` | `MUSIC_ASSISTANT_PLAYER_NAME` | `"Яндекс Станция 2"` | string | Имя целевого плеера Станции в Music Assistant. |
| `media.music_assistant.sendspin_preferred_format` | `SENDSPIN_PREFERRED_FORMAT` | `"opus:48000:16:2"` | string | Предпочитаемый формат Sendspin-потока. Пустая строка `""` оставляет формат MA по умолчанию. |
| `media.music_assistant.host_port` | `MUSIC_ASSISTANT_HOST_PORT` | `8096` | int `1–65535` | Порт на хосте в bridge-режиме (macOS); в Linux host-net MA слушает родной `8095`. |
| `media.music_assistant.log_level` | `MUSIC_ASSISTANT_LOG_LEVEL` | `"info"` | string | Уровень логирования контейнера Music Assistant. |

### `media.browser_bridge`

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `media.browser_bridge.url` | `BROWSER_AUDIO_BRIDGE_URL` | `""` / `http://browser-audio-bridge:8098` | string (URL) | HTTP API сервиса `browser-audio-bridge`. |
| `media.browser_bridge.stream_url` | `BROWSER_AUDIO_STREAM_URL` | `""` | string (URL) | Необязательное переопределение URL аудиопотока для Станции. |
| `media.browser_bridge.cdp_endpoint` | `BROWSER_CDP_ENDPOINT` | `""` | string (URL) | Chrome DevTools Protocol адрес общего браузера (автоматически выбирается по топологии). |
| `media.browser_bridge.host_port` | `BROWSER_BRIDGE_HOST_PORT` | `18098` | int `1–65535` | Порт `browser-audio-bridge` на хосте. |
| `media.browser_bridge.idle_stop_sec` | `BROWSER_AUDIO_IDLE_STOP_SEC` | `180` | int `>= 0` | Через сколько секунд тишины останавливать захват аудио (`0` — не останавливать). |
| `media.browser_bridge.max_streams` | `BRIDGE_MAX_STREAMS` | `2` | int `>= 1` | Максимум одновременных аудио/стрим-сессий. |
| `media.browser_bridge.xvfb_resolution` | `XVFB_RESOLUTION` | `"1920x1080x24"` | string | Разрешение виртуального дисплея Xvfb для общего Chromium. |
| `media.browser_bridge.window_size` | `BROWSER_WINDOW_SIZE` | `"1920,1080"` | string | Размер окна Chromium (`width,height`). |
| `media.browser_bridge.no_sandbox` | `BROWSER_NO_SANDBOX` | `false` | bool | Запуск Chromium с `--no-sandbox` (используется только если окружение требует этого). |
| `media.browser_bridge.gpu` | `BROWSER_GPU` | `"auto"` | `auto`, `enabled`, `disabled` | Режим аппаратного GPU-ускорения (`auto` автоматически подключает `docker-compose.gpu.yml` при наличии `/dev/dri/renderD*` на Linux). |
| `media.browser_bridge.shm_size` | `BROWSER_SHM_SIZE` | `"2g"` | string | Размер `/dev/shm` для Docker-контейнера `browser-audio-bridge`. |
| `media.browser_bridge.cast_encoder` | `BROWSER_CAST_ENCODER` | `"auto"` | `auto`, `vaapi`, `libx264` | Видеокодер для трансляции экрана браузера по Google Cast. |

### `media.cache` и `media.discovery`

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `media.cache.dir` | `MEDIA_CACHE_DIR` | `"/var/lib/engram/data/media_cache"` | string (path) | Каталог локального кэша медиафайлов. |
| `media.cache.max_bytes` | `MEDIA_CACHE_MAX_BYTES` | `1073741824` (1 GiB) | int `>= 0` | Максимальный размер медиа-кэша в байтах. |
| `media.cache.base_url` | `MEDIA_CACHE_BASE_URL` | `""` / `http://engram-core:8095` | string (URL) | Базовый URL для раздачи закэшированных медиафайлов. |
| `media.discovery.musicbrainz_base_url` | `MUSICBRAINZ_BASE_URL` | `"https://musicbrainz.org/ws/2"` | string (URL) | Базовый URL MusicBrainz API. |
| `media.discovery.listenbrainz_api_url` | `LISTENBRAINZ_API_URL` | `"https://api.listenbrainz.org/1"` | string (URL) | Базовый URL ListenBrainz API. |
| `media.discovery.listenbrainz_labs_url` | `LISTENBRAINZ_LABS_URL` | `"https://labs.api.listenbrainz.org"` | string (URL) | Базовый URL ListenBrainz Labs API (рекомендации/схожие треки). |
| `media.discovery.cache_dir` | `MUSIC_KNOWLEDGE_CACHE_DIR` | `"/var/lib/engram/data/music_knowledge_cache"` | string (path) | Каталог кэша музыкальной базы знаний. |
| `media.discovery.user_agent` | `MUSIC_KNOWLEDGE_USER_AGENT` | `"ENGRAM-Media-MCP/0.1.0 ..."` | string | Заголовок User-Agent для запросов к MusicBrainz. |
| `media.discovery.listenbrainz_token` | `LISTENBRAINZ_TOKEN` | `""` | string (secret) | Необязательный токен ListenBrainz. |
| `media.discovery.lastfm_api_key` | `LASTFM_API_KEY` | `""` | string (secret) | Необязательный API-ключ Last.fm для доп. метаданных и похожести. |

---

## `memory` — Долгосрочная память и журнал диалогов (SQLite + Obsidian + Qdrant)

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `memory.obsidian_vault_path` | `OBSIDIAN_VAULT_PATH` | `"/var/lib/engram/vault"` | string (path) | Путь к vault внутри `engram-core`/контейнера. |
| `memory.obsidian_vault_volume` | `OBSIDIAN_VAULT_VOLUME` | `"engram_vault"` | string | Имя именованного Docker-тома или путь на хосте (например, `/home/user/ObsidianVault`). |
| `memory.db_path` | `ENGRAM_DB_PATH` | `"/var/lib/engram/data/engram.db"` | string (path) | Путь к встроенной SQLite WAL-базе истории тредов, сообщений (FTS5), вызовов инструментов, фоновых задач и водяных знаков консолидации. |
| `memory.history_retention_days` | `MEMORY_HISTORY_RETENTION_DAYS` | `365` | int `>= 0` | Срок хранения закрытых тредов в `engram.db` в днях (`0` — хранить бессрочно). Активный тред не удаляется. |
| `memory.obsidian_history_enabled` | `MEMORY_OBSIDIAN_HISTORY_ENABLED` | `true` | bool | Включает дополнительное зеркалирование истории в Markdown-файлы Obsidian поверх основного журнала `engram.db`. |
| `memory.local_embedding_model` | `LOCAL_EMBEDDING_MODEL` | `"Xenova/multilingual-e5-small"` | string | Локальная модель эмбеддингов для семантического поиска памяти. |
| `memory.hf_home` | `HF_HOME` | `"/var/lib/engram/models/hf"` | string (path) | Каталог кэша Hugging Face моделей. |
| `memory.xdg_cache_home` | `XDG_CACHE_HOME` | `"/var/lib/engram/models/xdg"` | string (path) | XDG-кэш для моделей/рантайма. |
| `memory.semantic_cache_file` | `MEMORY_SEMANTIC_CACHE_FILE` | `"/var/lib/engram/data/semantic_memory_cache.json"` | string (path) | Файл кэша семантической памяти (поддерживается legacy `SEMANTIC_MEMORY_CACHE_FILE`). |
| `memory.consolidate_idle_sec` | `MEMORY_CONSOLIDATE_IDLE_SEC` | `60.0` | float `1–600` | Пауза простоя в `Idle` перед инкрементальной консолидацией необработанных дельт из `engram.db` в Qdrant/Obsidian под `episode_id` треда. |
| `memory.consolidate_max_turns` | `MEMORY_CONSOLIDATE_MAX_TURNS` | `12` | int `1–50` | Максимум ходов за один цикл консолидации памяти. |
| `memory.qdrant.url` | `QDRANT_URL` | `""` / `http://engram-qdrant:6333` | string (URL) | Адрес векторной БД Qdrant. |
| `memory.qdrant.collection` | `QDRANT_COLLECTION` | `"engram_memory"` | string | Имя коллекции Qdrant. |
| `memory.qdrant.api_key` | `QDRANT_API_KEY` | `""` | string (secret) | Необязательный API-ключ Qdrant. |
| `memory.qdrant.mock_mode` | `QDRANT_MOCK` | `false` | bool | Включает in-memory mock вместо живого Qdrant. |

---

## `integrations.t3` — Мост к T3 Code

| Ключ YAML | Env-переменная | По умолчанию | Диапазон / тип | Описание и логика |
| --- | --- | --- | --- | --- |
| `integrations.t3.bridge_url` | `T3_BRIDGE_URL` | `""` / `http://host.docker.internal:18100` | string (URL) | Адрес локального T3 Code bridge. |
| `integrations.t3.bridge_token` | `T3_BRIDGE_TOKEN` | `""` | string (secret) | Токен аутентификации моста T3 Code. |
| `integrations.t3.connect_timeout_ms` | `T3_BRIDGE_CONNECT_TIMEOUT_MS` | `2500` | int `>= 100` | Таймаут установки соединения (мс). |
| `integrations.t3.request_timeout_ms` | `T3_BRIDGE_REQUEST_TIMEOUT_MS` | `30000` | int `>= 100` | Таймаут HTTP-запроса к мосту (мс). |
| `integrations.t3.watch_poll_interval_sec` | `T3_WATCH_POLL_INTERVAL_SEC` | `5` | int `>= 1` | Интервал опроса состояния наблюдаемых тредов T3 (сек). |

---

## `deployment` — Топология запуска (`./engram`)

Параметры этой секции используются CLI `./engram` и не мапятся напрямую в env-переменные `engram-core`.

| Ключ YAML | По умолчанию | Допустимые значения | Описание и логика |
| --- | --- | --- | --- |
| `deployment.mode` | `"hybrid"` | `hybrid`, `docker` | `hybrid` — `engram-core` и `opencode serve` работают на хосте, инфраструктура в Docker. `docker` — полный стек в Docker Compose. |
| `deployment.services.core` | `"host"` | `host`, `docker` | Где запускается `engram-core`. |
| `deployment.services.browser` | `"host"` | `host`, `docker` | Где запускается общий браузер / `browser-audio-bridge`. |
| `deployment.services.ml_worker` | `"docker"` | `host`, `docker` | Где запускается `ml-worker`. |
| `deployment.services.t3_bridge` | `"auto"` | `auto`, `host`, `disabled` | `auto` — включается в `docker`-режиме или если на хосте найден `t3` CLI. |
| `deployment.autostart` | `false` | bool | При `true` устанавливает/включает автозапуск через `systemd --user` (Linux) или `launchd` (macOS). |
| `deployment.data_dir` | `""` | string (path) | Базовый каталог данных/логов/venv для host-сервисов. Пусто — `~/.local/share/engram`. |
