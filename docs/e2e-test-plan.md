# ENGRAM — План автоматического и аппаратного E2E-тестирования (Фазы 1–4)

> Документ описывает обязательные контрактные/E2E автотесты (**AT-01..AT-04**) и живые стендовые проверки (**TC-01..TC-10**) для связки **Яндекс Станция 2 (`Pulsar`) + Docker Compose (`engram-core`, `music-assistant`, `browser-audio-bridge`)**.

---

## 1. Автоматические контрактные и E2E-тесты (`tests/test_voice_e2e_contract.py`)

Запуск перед любым релизом или проверкой на живой Станции 2:

```bash
.venv/bin/pytest -v tests/
```

| ID | Название | Что проверяет | Критерий прохождения |
|---|---|---|---|
| **AT-01** | Реальный контракт `aioesphomeapi` | Сигнатуры `APIClient.subscribe_voice_assistant`, `send_voice_assistant_event`, `send_voice_assistant_announcement_await_response`; реальная диспетчеризация protobuf `VoiceAssistantRequest`, `VoiceAssistantAudio` (2 аргумента `data, data2` и `end=True -> handle_stop(False)`), `VoiceAssistantAnnounceFinished` | `PulsarClient` принимает и декодирует все события без `TypeError` и расхождений арности |
| **AT-02** | Полный E2E Voice Loop через локальный HTTP | `handle_wake_or_start` → `SileroVADEngine` (произвольные чанки `640B`/`1024B`/`2048B`, речь `>=150 мс` + тишина `>=700 мс`) → STT → OpenCode SSE deltas → `SentenceChunker` → TTS → реальный `GET /tts/{clip_id}.wav` на `EngramHTTPServer` → `AnnounceFinished` → `FOLLOW_UP` (на `?`) и `IDLE` (на `.`) | HTTP `200`, `audio/wav`, корректный стриминговый заголовок `RIFF....WAVE` (`0xFFFFFFFF`) + аудиоданные, корректные переходы FSM |
| **AT-03** | Barge-in поверх открытого HTTP WAV-стрима | Открытие `GET /tts/{clip_id}.wav` при `TTS_STREAMING_SINGLE_HTTP=1`, вызов `handle_wake_or_start` в состоянии `SPEAKING` | Открытый HTTP-стрим обрывается мгновенно (без ожидания 60 с TTL), в OpenCode уходит отмена активного хода (в `realtime` — `response.cancel`), FSM переходит в `LISTENING` с сохранением постоянной сессии |
| **AT-04** | Finite WAV fallback (`TTS_STREAMING_SINGLE_HTTP=0`) | Последовательная выдача статических WAV-клипов на ответ с `?` и `.` через реальный `EngramHTTPServer` | Точный размер `RIFF` (`len(wav) - 8`, не `0xFFFFFFFF`), валидный `wave.open`, переходы `FOLLOW_UP` (на `?`) и `IDLE` (на `.`) |

---

## 2. Живые аппаратные E2E тест-кейсы (`TC-01..TC-10`)

### Предусловия стенда
1. Станция 2 прошита `Pulsar` (`v0.7.0+`), на OpenWrt активно правило изоляции WAN (`ENGRAM-Station-Block-WAN`).
2. Заполнена конфигурация `engram.yaml` (`station.ip`, `station.mac`, `opencode.api_key`, при необходимости `server.announce.public_host`, `server.web.admin_token`), проверен статус OpenCode (`make opencode-status`).
3. Поднят стек: `docker compose up -d --build` (Docker bridge / macOS) или `docker compose -f docker-compose.yml -f docker-compose.linux.yml up -d --build` (на Linux-сервере с host-сетью).

### Матрица тест-кейсов

| ID | Сценарий | Шаги проверки | Ожидаемый результат (Go-критерий) |
|---|---|---|---|
| **TC-01** | Холодный старт, LAN-изоляция и ESPHome API | Перезагрузить Станцию 2 и стек Docker; проверить `curl -fsS http://127.0.0.1:8099/readyz`, `/api/opencode/status` и `netstat` на Станции | `readyz` = `200`, `station.connected=true`, OpenCode runtime готов (`opencode serve` на `127.0.0.1:4096`); на Станции 0 исходящих WAN-соединений |
| **TC-02** | GStreamer WAV Gate (`TTS_STREAMING_SINGLE_HTTP=1` vs `0`) и TTFA | Сказать «Алиса, какая сегодня погода?» при `TTS_STREAMING_SINGLE_HTTP=1`; при проблемах GStreamer переключить на `0` и повторить | При `=1` голос звучит без щелчков и пауз с первой фразы (TTFA `<= 3.5 s`). Если Pulsar/GStreamer не принимает chunked/indeterminate WAV (`0xFFFFFFFF`), режим `=0` воспроизводит конечные WAV без обрывов |
| **TC-03** | Продолжение диалога (`FOLLOW_UP`) | Задать вопрос, на который ассистент отвечает вопросом (`?`); в течение 5–6 с ответить без wake word; на следующий вопрос промолчать 6 с | Станция открывает прослушивание (`start_conversation=True`) без повторного «Алиса»; при тишине через 5.5 с возвращается в `IDLE` и восстанавливает громкость |
| **TC-04** | Перебивание (`Barge-in`) в `THINKING` и `SPEAKING` | 1) Задать длинный вопрос и перебить wake word во время `THINKING`; 2) дождаться озвучки длинного ответа и сказать «Алиса» в середине фразы | Текущий HTTP WAV-стрим и `Announce` немедленно обрываются, в OpenCode уходит отмена хода (в `realtime` — `response.cancel`), новая реплика продолжает ту же постоянную голосовую сессию |
| **TC-05** | Подтверждение опасных команд (`requestApproval`) | Вызвать команду, требующую `item/commandExecution/requestApproval`: проверить 1) «подтверждаю», 2) «отмена», 3) двусмысленную фразу, 4) 15 с таймаут, 5) кнопку Approve/Deny в Dashboard | Повторный/конкурентный клик возвращает `409`; таймаут (15 с) и двусмысленная фраза дают `decline` + фразу «Не подтверждено, действие отменено.» и возвращают FSM в `IDLE` |
| **TC-06** | Music Assistant + Sendspin + Ducking | Запустить трек в Music Assistant на плеер «Яндекс Станция 2»; активировать диалог; завершить диалог, а также проверить отмену/ошибку | Во время речи и `Announce` музыка приглушается (не останавливается), по возврате в `IDLE` (включая отмену и ошибки) громкость плавно восстанавливается |
| **TC-07** | Локальные команды поверх музыки | Во время музыки сказать: «пауза», «продолжи», «тише», «громче», «дальше», «назад», «стоп» | Команды срабатывают мгновенно локально (в `DialogueFSM` до вызова OpenCode, без задержки LLM) и восстанавливают ducking |
| **TC-08** | Browser Audio Bridge (`Playwright` -> `FFmpeg`) | Попросить открыть веб-радио/страницу со звуком через `media_play_browser_audio(start, url)`, затем остановить (`stop`) | Звук Chromium из `engram_browser.monitor` кодируется в `GET /stream.mp3` (48 kHz stereo MP3) и играет через Music Assistant/Sendspin на Станции 2; по `stop` процесс корректно завершается |
| **TC-09** | Фоновые задачи и мягкие уведомления | Запустить долгую задачу (`task_spawn`), во время выполнения вести обычный диалог, уточнить (`task_steer`), отменить вторую (`task_cancel`), дождаться завершения первой | Диалог и музыка не блокируются; завершение/ошибка задачи озвучивается строго в `IDLE` после 1.5 с тишины с коалесценцией 10–20 с (срочные `failed`/`waiting_approval` идут в приоритете) |
| **TC-10** | Изоляция портов, секреты и OpenCode Admin API | Проверить из внешней LAN-подсети порты `8095` и `8099`; проверить `GET /api/status` и `/api/opencode/status` на утечки секретов; проверить перезагрузку `/api/opencode/reload` + `/api/opencode/reload-status` | Порт `8095` отдаёт только `/tts/{clip_id}.wav` (однократно, TTL 60 с, затем `404`) и `/healthz`; порт `8099` привязан к `127.0.0.1` (при `ENGRAM_ADMIN_TOKEN` защищён Bearer); `/api/status` и `/api/opencode/status` не содержат `opencode.api_key`, IP/MAC/PSK/токенов |
