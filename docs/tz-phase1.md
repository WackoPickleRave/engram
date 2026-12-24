# Техническое задание: ENGRAM Core (Фаза 1) и контракты Фаз 2–3

> Версия: 1.0 · Дата: 2026-12-02  
> Целевая платформа сервера: **Linux `aarch64`** (без CUDA).  
> Среда разработки: **macOS (Apple Silicon)**.  
> Станция: Яндекс Станция 2 (`station-midi / yandexmidi`, прошивка `0.369.1.46.4793639783.20261020.295`, `Pulsar`).  
> Контур: **без Home Assistant**.

---

## 1. Целевая структура репозитория

```text
engram/
├── AGENTS.md
├── README.md
├── .env.example
├── docs/
│   ├── concept.md
│   ├── architecture-and-tz.md
│   ├── phase0-validation.md
│   └── tz-phase1.md
├── core/                         # Фаза 1: engram-core (Python 3.11+, asyncio)
│   ├── pyproject.toml
│   └── src/engram_core/
│       ├── main.py               # Точка входа, DI, graceful shutdown
│       ├── config.py             # Загрузка конфигурации из .env / env
│       ├── station/
│       │   └── esphome_client.py # Клиент aioesphomeapi (голос, Announce, LED, кнопки)
│       ├── voice/
│       │   ├── vad.py            # Silero VAD (ONNX, 16 kHz)
│       │   ├── stt.py            # STTEngine + GigaAM ONNX / faster-whisper int8
│       │   ├── tts.py            # TTSEngine + Silero TTS / Piper ONNX
│       │   ├── chunker.py        # Нарезка стрима текста на фразы для TTS
│       │   └── http_audio.py     # Локальный HTTP-сервер раздачи WAV/PCM-фраз для Pulsar
│       ├── opencode/
│       │   ├── client.rs         # HTTP REST + SSE клиент к `opencode serve` (`127.0.0.1:4096`)
│       │   └── approvals.rs      # Политика подтверждений опасных команд
│       ├── dialogue/
│       │   └── fsm.rs            # Автомат состояний диалога, barge-in, follow-up
│       └── tasks/
│           └── manager.rs        # Менеджер фоновых сессий OpenCode и уведомлений (Фаза 3)
├── mcp/                          # Фазы 2–3: независимые MCP-серверы (`mcp.servers.*` в `opencode.json`)
│   ├── engram_media_mcp/         # Управление Music Assistant + Browser Audio Bridge
│   ├── engram_tasks_mcp/         # Управление фоновыми задачами ENGRAM
│   └── engram_memory_mcp/        # Семантическая память Qdrant
├── deploy/                       # Docker Compose / systemd для Linux aarch64 (prod) и dev
└── tests/                        # Тесты критической бизнес-логики
```

---

## 2. Контракт `engram-core` ↔ `Pulsar` (ESPHome Native API)

`engram-core` подключается напрямую к `Pulsar` на `STATION_IP:6053` через библиотеку **`aioesphomeapi`** (без Home Assistant).

### 2.1. Входящий голосовой поток
1. При подключении `engram-core` вызывает `subscribe_voice_assistant(...)` с обработчиками `handle_start`, `handle_stop`, `handle_audio`.
2. При локальном срабатывании спотера на Станции (или кнопки действия) `Pulsar` приглушает канал `Music`/`Sendspin`, включает индикацию `listening` на LED-панели и начинает стримить **PCM 16 kHz, 16-bit signed LE, mono** (очищенный штатным VQE `yandexmidi`).
3. `engram-core` прогоняет фреймы (32 мс = 512 сэмплов) через **Silero VAD**:
   - начало речи: `speech_prob >= VAD_THRESHOLD` (по умолчанию `0.5`) минимум 150 мс;
   - конец фразы (end-of-utterance): тишина `>= 700 мс` после речи (настраиваемо);
   - защита от зависания: максимум `45 с` на одну реплику (без искусственного 15-секундного лимита Home Assistant); если речь так и не началась за `6 с` — мягкое завершение сессии.
4. По окончании фразы `engram-core` отправляет `Pulsar` событие `VOICE_ASSISTANT_STT_END` (Станция прекращает передачу аудио и переводит LED в состояние `thinking`).

### 2.2. Потоковая озвучка ответа (TTS → `Announce`)
1. `engram-core` поднимает лёгкий локальный HTTP-сервер (`ENGRAM_TTS_HTTP_PORT`, слушает LAN-интерфейс сервера) с эндпоинтом `GET /tts/{clip_id}.wav` (одноразовый/TTL 60 с поток в памяти).
2. `SentenceChunker` накапливает дельты из `item/agentMessage/delta`:
   - первую фразу отрезает по `.` / `!` / `?` / `:` / `;` / `\n` (при длине >= 18 символов) или по запятой (если фраза > 80 символов), чтобы минимизировать time-to-first-audio;
   - далее озвучивает предложения конвейерно в очередь.
3. Первая фраза отправляется в `Pulsar` через `VOICE_ASSISTANT_TTS_START` / `VOICE_ASSISTANT_TTS_END` с URL локального HTTP-потока (или потоковым chunked WAV-ответом на один URL на весь ход, чтобы избежать пауз между предложениями — предпочтительный вариант: **один стриминговый HTTP WAV/PCM-ответ на реплику**, в который `TTSEngine` дописывает сгенерированные предложения по мере готовности!).
4. `Pulsar` воспроизводит ответ через канал `Announce` поверх приглушённого `Music`/`Sendspin` и уведомляет `engram-core` о завершении воспроизведения (`AnnounceFinished`).

> **Важно по стримингу одного HTTP-потока:** если GStreamer в Pulsar корректно играет chunked/бесразмерный WAV или OGG/MP3 поток без ожидания `Content-Length`, один HTTP-стрим на весь ответ даёт бесшовную речь без щелчков между предложениями. Это проверяется первым интеграционным тестом в начале Фазы 1; fallback — последовательные `announce` по предложениям.

### 2.3. Продолжение диалога и перебивание (Barge-in)
- **Продолжение диалога (Follow-up):** если ответ ассистента содержит вопрос или активен короткий режим диалога, по завершении `AnnounceFinished` `engram-core` запрашивает повторное прослушивание (`continue_conversation=True`) на окно `5–6 с` без необходимости снова произносить слово активации. Если тишина — возврат в `IDLE` и плавное восстановление громкости музыки.
- **Перебивание (Barge-in):** если во время `THINKING` или `SPEAKING` от `Pulsar` приходит новый `handle_start` (сработал спотер или кнопка):
  1. немедленно закрывается текущий HTTP TTS-стрим и останавливается синтез;
  2. в активную голосовую сессию `opencode serve` отправляется отмена хода (а в режиме `realtime` — `response.cancel` в WebSocket `qwen3.8-omni-flash-realtime`);
  3. FSM переходит в `LISTENING` для новой реплики пользователя (контекст треда при этом сохраняется).

---

## 3. Автомат состояний диалога (`Dialogue FSM`)

```mermaid
stateDiagram-v2
    [*] --> IDLE
    IDLE --> LISTENING: wake_word / action_button
    LISTENING --> IDLE: silence_timeout / cancel
    LISTENING --> THINKING: vad_end_of_speech -> STT
    THINKING --> SPEAKING: first_tts_chunk_ready
    THINKING --> LISTENING: barge_in (turn/interrupt)
    THINKING --> IDLE: error_announced
    SPEAKING --> FOLLOW_UP: announce_finished & expect_reply
    SPEAKING --> IDLE: announce_finished & !expect_reply
    SPEAKING --> LISTENING: barge_in (stop_tts + turn/interrupt)
    FOLLOW_UP --> THINKING: vad_end_of_speech -> STT
    FOLLOW_UP --> IDLE: followup_timeout (5-6s)
```

Инварианты FSM:
- В любой момент активен не более чем **один** интерактивный ход (`active_turn_id`) в треде `voice_main`.
- Фоновые задачи (`worker_*`) **никогда** не блокируют переходы FSM.
- Уведомление от завершившейся фоновой задачи озвучивается через `Announce` **только** когда FSM находится в `IDLE` (если FSM занят — уведомление ждёт в очереди и произносится после возврата в `IDLE` с паузой 1.5 с).

---

## 4. Контракт `OpenCodeClient` ↔ `opencode serve` (HTTP REST + SSE)

`engram-core` общается с локальным `opencode serve` (HTTP REST + SSE на `127.0.0.1:4096`) в рабочем каталоге `OPENCODE_WORKDIR`. Конфигурация генерируется в `opencode.json` (внутри `opencode_home`), API-ключ Alibaba Cloud Model Studio / DashScope подставляется через `{env:OPENCODE_PROVIDER_API_KEY}` из `opencode.api_key` в `engram.yaml` (без OAuth device-code login).

### 4.1. Основные операции и потоки
- **Старт и проверка готовности:**
  - Проверка доступности `opencode serve` и валидности конфигурации (`make opencode-status`, `/api/opencode/status`, перезагрузка через `/api/opencode/reload` и `/api/opencode/reload-status`).
- **Интерактивная голосовая сессия:**
  - Создание/возобновление постоянной голосовой сессии с системной инструкцией ENGRAM (краткий разговорный русский для озвучки, без markdown-таблиц/ссылок в голосе, делегирование долгих задач в `engram-tasks-mcp`, управление медиа через `engram-media-mcp`, память через `engram-memory-mcp`).
  - Используется модель `qwen3.8-omni-flash` через `/compatible-mode/v1/chat/completions` (`stream: true`, `reasoning_effort: "low"`, `tool_choice: "auto"`; вариант `-notools` без `tool_choice` используется для фоновой консолидации памяти).
  - В режиме `voice.pipeline_mode: "realtime"` голосовой тракт идёт через прямой WebSocket к `qwen3.8-omni-flash-realtime` (16 kHz mono PCM16 in / 24 kHz mono PCM16 out, `semantic_vad`, `response.cancel`, голос `Tina`) с единственным инструментом делегирования `ask_engram_agent`, перенаправляющим запросы в постоянную сессию OpenCode.
  - Передача уточнений и немедленная отмена активного хода при barge-in или команде «отмени/стоп».
- **События (SSE):**
  - Текстовые дельты ответа → подаются напрямую в `SentenceChunker` → TTS (в режиме `local`).
  - События выполнения инструментов → при долгом вызове (> 3 с) позволяют озвучить короткую обратную связь или обновить статус.
  - Завершение хода → финализация потока TTS и решение о `FOLLOW_UP`.
  - Запрос подтверждения опасной операции → обработка подтверждений безопасности.

### 4.2. Политика безопасности и подтверждений
- Безопасные read-only инструменты (поиск, чтение, управление медиа, просмотр статуса задач) выполняются автоматически.
- Потенциально деструктивные shell/системные команды, требующие подтверждения:
  - `engram-core` озвучивает короткий вопрос через `Announce` («Подтверди выполнение команды: … Скажи "подтверждаю" или "отмена"») и открывает короткое окно прослушивания;
  - при ответе «да/подтверждаю» → отправляет подтверждение; при «нет/отмена» или таймауте 15 с → отклоняет операцию.

---

## 5. Локальный голосовой стек (macOS dev + Linux `aarch64` prod)

Обязательное требование: **ноль зависимости от NVIDIA CUDA**, единые абстракции в `core/src/engram_core/voice/`.

| Этап | Интерфейс | Рекомендуемая реализация по умолчанию | Альтернатива (переключение конфигом) | Целевая задержка |
|---|---|---|---|---|
| **VAD** | `VADEngine` | `Silero VAD` (ONNX Runtime, 16 kHz) | — | < 5 мс/фрейм |
| **STT (RU)** | `STTEngine` | **`GigaAM` (`v2_rnnt` / `v2_ctc` ONNX, `onnx-asr`)** — специализирован под русский, быстрый на ARM64 CPU | `faster-whisper` (`small` / `medium`, `int8`, `cpu`) | 250–700 мс после конца речи |
| **TTS (RU)** | `TTSEngine` | **`Silero TTS` (RU)** или **`Piper` (`ru_RU` ONNX)** | `Kokoro` / `F5-TTS` (если позже появится ускорение) | 150–400 мс на первую фразу |

**Целевой бюджет задержки (end-to-end до начала голоса ассистента):**
- Конец речи (VAD) `700 мс` + STT `~400 мс` + первый токен/предложение OpenCode (`qwen3.8-omni-flash`) `~900–1500 мс` + TTS первой фразы `~250 мс` = **~2.3–2.9 с** на простых запросах (в режиме `realtime` ещё ниже за счёт прямого WebSocket к `qwen3.8-omni-flash-realtime`).

---

## 6. Контракты MCP-серверов (Фазы 2–3)

MCP-серверы (`engram-media-mcp`, `engram-tasks-mcp`, `engram-memory-mcp`) реализуются как стандартные stdio/HTTP MCP-серверы и регистрируются в `opencode.json` как `mcp.servers.*` без изменения логики оркестратора.

### 6.1. `engram-media-mcp` (Фаза 2)
- `media_search_and_play(query, media_type="track|album|playlist|radio|podcast", source="any")` — поиск и запуск через Music Assistant API на плеере Станции 2.
- `media_play_url(url, title=None)` — воспроизведение прямого аудиопотока/радио/URL (`yt-dlp` / прямой стрим) через Music Assistant.
- `media_play_browser_audio(action="start|stop", label=None)` — подключение/отключение вывода виртуального PipeWire sink (звук из Chromium Playwright) в Music Assistant / Sendspin.
- `media_control(action="pause|resume|stop|next|previous|seek|repeat|volume", value=None)` — управление текущим воспроизведением и громкостью.
- `media_now_playing()` — возвращает текущий трек/источник, позицию, состояние (`playing|paused|idle`), громкость и ближайшие элементы очереди.

### 6.2. `engram-tasks-mcp` (Фаза 3)
- `task_spawn(title, prompt, cwd=None)` — запускает отдельную фоновую сессию в `opencode serve`, немедленно возвращает `task_id` (не блокирует голосовой диалог).
- `task_list(include_completed=False)` — список текущих и недавних задач с их статусом (`running|waiting_approval|completed|failed|cancelled`).
- `task_status(task_id)` — подробный статус, последняя активность и итоговый результат задачи.
- `task_steer(task_id, instruction)` — передаёт уточнение в работающую фоновую задачу.
- `task_cancel(task_id)` — останавливает задачу.

---

## 7. Критерии приёмки и обязательные тесты (Фаза 1)

### Обязательные автоматические тесты (`tests/`)
1. `test_dialogue_fsm` — переходы `IDLE → LISTENING → THINKING → SPEAKING → FOLLOW_UP → IDLE`, barge-in из `THINKING` и `SPEAKING`, отложенная доставка уведомлений фоновых задач до `IDLE`.
2. `test_sentence_chunker` — корректная нарезка потоковых русских дельт (сокращения вроде «т.д.», «10.5», многоточия, знаки препинания, буфер до минимальной длины первой фразы).
3. `test_opencode_client` — мок HTTP REST + SSE `opencode serve`: создание сессии, стриминг SSE-дельт, отмена хода, обработка подтверждений (accept/decline/timeout).
4. `test_tasks_manager` — параллельное выполнение фоновых сессий, отмена, очередь уведомлений.

### Ручная приёмка Фазы 1 (dev-хост + Станция 2 с `Pulsar`)
- [ ] Станция 2 изолирована от интернета; обращение по ключевому слову запускает диалог с OpenCode (`qwen3.8-omni-flash` / `qwen3.8-omni-flash-realtime`).
- [ ] Первая фраза ответа начинает звучать ≤ 3.5 с на простом запросе.
- [ ] Работает продолжение диалога без повторного ключевого слова и прерывание ответа посреди фразы (barge-in).
- [ ] OpenCode успешно вызывает подключённый MCP-инструмент (например, поиск/браузер) и отвечает голосом по-русски.
