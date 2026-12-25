# ENGRAM: Непрерывный голосовой диалог через Яндекс Станцию 2 (Pulsar)

## Обзор

ENGRAM поддерживает естественный многоходовый голосовой диалог на Яндекс Станции 2 (Pulsar / ESPHome Native API) без повторного произнесения «Алиса» между репликами в рамках одной сессии.

### Жизненный цикл сессии

- **Wake (`Idle -> Listening`)**: Слово «Алиса» открывает сессию; `ml-worker` получает профиль `Listening` (`threshold=0.50`, `min_speech_ms=150`, `silence_end_ms=850`, `no_speech_timeout_sec=6.0`).
- **Response (`Thinking -> Speaking`)**:
  - В режиме `Local` LLM начинает ответ со служебного префикса `[[D:ASK]]`, `[[D:CONT]]` или `[[D:END]]`.
  - Потоковый фильтр `DialogueDirectiveFilter` снимает тег **до** `SentenceChunker` (TTS), `StateStore` (Web Admin SSE/история) и `HistoryArchiver` (Obsidian).
  - Флаг `start_conversation` для `VoiceAssistantAnnounceRequest` вычисляется до первого `announce()` через `DialogueContinuationPolicy::decide_pre_announce(...)`, устраняя костыль с 50ms тихим WAV на 99% ходов.
  - В режиме `realtime` (`qwen3.8-omni-flash-realtime` по прямому WebSocket) `CompletedTurnContext` сохраняет транскрипты до очистки буферов в `AssistantTurnDone`, чтобы `handle_announcement_finished` корректно оценивал продолжение диалога.
- **Follow-Up (`Speaking -> FollowUp`)**:
  - Адаптивное окно $T_{\text{fu}}(t) \in [T_{\min}, T_{\max}]$ зависит от наличия вопроса, импульса диалога $m(t) = 1 - e^{-0.5(t-1)}$ и уверенности $C_t = \sigma(z_t)$.
  - Синхронизация трёх таймеров: `DialogueFsm` ($T_{\text{fu}}(t)$), `ml-worker` (`no_speech_timeout_sec = T_fu(t) + 1.0`) и Pulsar `Follow-up duration` ($\ge \lceil T_{\max} \rceil$).
- **3-уровневая защита открытого микрофона (DDSD)**:
  - **Tier 1 (Acoustic Gate)**: повышенные пороги VAD в `FollowUp` (`threshold=0.55`, `min_speech_ms=220`).
  - **Tier 2 (Noise Gate)**: тихий отброс пустых/мусорных распознаваний и ультракоротких клипов (`<300ms`, низкий RMS) без вызова OpenCode и без ответа «Я вас не поняла».
  - **Tier 3 (Fast-Path Closing)**: мгновенное закрытие по стоп-словам или вежливому прощанию (с учётом Adjacency-Pair Guardrail: *«хорошо»/«ок»* после вопроса не закрывает диалог).
- **Закрытие (`FollowUp -> Idle`)**: Вызывает `send_run_end()`, сбрасывает счётчик ходов `turn_count`, но **сохраняет** долгосрочную сессию OpenCode и память Obsidian/Qdrant.

## Три уровня сессий и единый `Idle`-координатор (`engram.db`)

В ENGRAM жизненный цикл диалога разделён на три независимых слоя, чтобы обрывы аудио или паузы не ломали контекст и память:

1. **Микросессия (`FollowUp`, секунды):** окно открытого микрофона между соседними репликами. Управляется `DialogueContinuationPolicy` и 3-уровневой защитой DDSD; закрывается переходом в `Idle` без сброса контекста беседы.
2. **Макросессия (`voice_main` / тред в `engram.db`, минуты–часы):** логический диалог и связанная сессия OpenCode. Живёт до мягкой idle-ротации (`60k` эффективных токенов или `12` ходов после `600s` тишины; либо `4h` простоя для любого непустого треда) или жёстких потолков (`320k` токенов / `100` ходов / `24h`), с промежуточным сжатием на `160k` токенов / `40` ходов. При ротации старый тред закрывается, а новый получает компактный zero-LLM **Soft Handoff** (`rolling_summary` + до 2 последних пар реплик, ≤ 1500 символов).
3. **Транспортная Realtime WS-сессия (`qwen3.8-omni-flash-realtime`):** потоковый голосовой канал, отвязанный от истории треда. При простое (`realtime.idle_timeout_sec`) или сетевом сбое WebSocket пересоздаётся без потери истории макросессии, а сложные действия и доступ к инструментам делегируются в OpenCode (`ask_engram_agent`).

### Единый `Idle`-координатор и журнал `engram.db`

- **Хранилище `engram.db` (SQLite WAL + FTS5):** единый источник истины для тредов (`threads`), дословных сообщений (`messages` + полнотекстовый индекс `messages_fts`), вызовов инструментов (`tool_calls` с редактированием секретов и обрезкой payload), фоновых задач (`background_tasks`) и водяных знаков консолидации (`consolidated_at_ms`).
- **Упорядоченное обслуживание в `Idle`:** при каждом возврате FSM в `Idle` запускается единый координатор:
  - через `maintenance_idle_sec` (`15s`) — оценивает необходимость compaction/ротации активного треда;
  - через `consolidate_idle_sec` (`60s`) — `MemoryConsolidator` забирает неконсолидированные дельты из `engram.db`, обновляет граф памяти Qdrant/Obsidian под единым `episode_id` треда (`episode:thread:<thread_id>`) и только после подтверждения записи коммитит водяной знак `consolidated_at_ms` и `rolling_summary`;
  - по расписанию — удаляет закрытые треды старше `history_retention_days` (если `> 0`).

## Настройка и API

- Runtime-настройки хранятся атомарно в `dialogue_settings.json` (fallback на `DialogueConfig` из `.env`).
- `GET /api/dialogue/settings` / `POST /api/dialogue/settings` — чтение и горячее обновление режима (`continuous` | `question_only` | `off`), окна ожидания и стиля закрытия (`brief` | `silent`).
- `GET /api/threads`, `GET /api/threads/{id}/messages`, `GET /api/threads/search`, `POST /api/dialogue/reset`, `POST /api/memory/consolidate` — история тредов с курсорной пагинацией, FTS5-поиск, ручной сброс диалога и ручной запуск консолидации памяти.
- `StatusSnapshot.dialogue` включает `mode`, `turn_count`, `continuation_score`, `follow_up_window_sec`, `last_close_reason`, а также телеметрию макросессии и памяти (`voice_thread_id`, `thread_turns`, `thread_effective_tokens`, `thread_idle_sec`, `pending_memory_turns`, `consolidating`, `last_consolidated_at_ms`).
