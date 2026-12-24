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

## Настройка и API

- Runtime-настройки хранятся атомарно в `dialogue_settings.json` (fallback на `DialogueConfig` из `.env`).
- `GET /api/dialogue/settings` / `POST /api/dialogue/settings` — чтение и горячее обновление режима (`continuous` | `question_only` | `off`), окна ожидания и стиля закрытия (`brief` | `silent`).
- `StatusSnapshot.dialogue` включает `mode`, `turn_count`, `continuation_score`, `follow_up_window_sec`, `last_close_reason`.
