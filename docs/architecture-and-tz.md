# ENGRAM — Архитектурное исследование, целевая архитектура и ТЗ

> Статус: Архитектурное направление согласовано, детальная проработка ТЗ — отдельным этапом · Дата: 2026-12-02  
> Целевое устройство: Яндекс Станция 2 (`station-midi / yandexmidi`, прошивка `0.369.1.46.4793639783.20261020.295`, root + SSH + защита от OTA уже получены).  
> Целевой сервер: **Linux aarch64, без NVIDIA GPU**; разработка ведётся на **macOS (Apple Silicon)**.  
> Контур: **без Home Assistant** (`engram-core` общается с `Pulsar` напрямую по ESPHome Native API).

---

## 1. Итоги исследования кандидатов (подтверждённые факты из исходного кода)

### 1.1. ПО на Станции (`ENGRAM Station`)

| Кандидат | Подход | Статус на Станции 2 | Вердикт |
|---|---|---|---|
| **[Morvex885/pulsar](https://github.com/Morvex885/pulsar)** (Rust, AGPL-3.0) | Полная замена `maind` на нативный демон; вызывает родные библиотеки прошивки (`VQE`, спотеры, `GStreamer`, `ALSA`/`hardvold`, `/dev/fb0`, `midi_touch`, `SW_MUTE_DEVICE`) | **Слит PR #58** (2026-11-04), проверен на **той же прошивке `0.369.1.46.4793639783.20261020.295`** (статус: экспериментальный) | **Приоритетная основа (использовать без изменений на этапе 0–1)** |
| **[darkdarin/yandex-quasar](https://github.com/darkdarin/yandex-quasar)** (Python, MIT) | Локальный эмулятор Quasar backend поверх штатного `maind` + HACS интеграция | Проверен на Миди (`cucumber`) и Лайт 2 (`plum`); Станция 2 не проверялась | **План B**, если PoC Pulsar на живой Станции 2 выявит неразрешимый дефект VQE/звука |
| **[amirilivice/quasard](https://github.com/amirilivice/quasard)** (Python) | Локальный Quasar backend (`/uni.ws`, Ogg/Opus → Silero VAD → GigaAM → LLM → F5-TTS) | Завязан на протокол `maind` | **Референс** пайплайна фразового стриминга (GigaAM + Silero VAD + chunked TTS) |
| **[e2ret/noema-alice](https://github.com/e2ret/noema-alice)** (Python, MIT) | Локальный мост для Станции Мини 1 | Только Мини 1 | **Не брать** (архитектурный референс сетевой изоляции) |
| **[v3rt3p/quasar-server](https://github.com/v3rt3p/quasar-server)** & **[quasar-protos](https://github.com/v3rt3p/quasar-protos)** | Эмулятор Quasar WS/HTTP + proto-схемы (включая `yandexmidi`) | Протокольные референсы | **Не брать в рантайм**, оставить как справочник при отладке |
| **[derangedabbot/yandex-station-2-airplay](https://github.com/derangedabbot/yandex-station-2-airplay)** & **[zvuk-yandex-station-player](https://github.com/derangedabbot/zvuk-yandex-station-player)** | Наработки поверх `maind` для Станции 2 (AirPlay 2, аудио-арбитраж, `/dev/fb0`, IPC) | Проверены на Станции 2 | **Референс** по железу Станции 2; при использовании Pulsar не требуются |
| **[dimap/yapanel-web](https://github.com/dimap/yapanel-web)** | Веб-панель поверх ADB/Алисы | Частично Станция 2 | **Не брать** (рассчитана на работу поверх стоковой Алисы) |

**Ключевые подтверждённые преимущества `Pulsar` (по исходникам `docs/station2.md`, `pulsar-media/src/player.rs`, `pulsar-sendspin/`):**
- **Штатный звук и VQE сохранены полностью:** 4 микрофона + 2 аппаратных референс-канала АЦП `TLV320ADC3101` → родной пресет VQE `yandexmidi` → очищенный 16 кГц поток; воспроизведение через штатный `default` PCM и кривую громкости `hardvold` / `SY6045S`.
- **Двухканальное микширование и автоприглушение (ducking) уже реализованы:** канал `Music` (GStreamer и нативный `Sendspin`-плеер) автоматически приглушается во время прослушивания речи и озвучки канала `Announce` (TTS, уведомления, earcons), после чего плавно восстанавливается.
- **Локальные команды и спотеры:** штатные модели активации («Алиса», «Яндекс», «Ясмина») и локальные команды («стоп», «пауза», «громче», «тише», «продолжи») работают на колонке без сервера.
- **Нулевая зависимость от интернета и облака Яндекса:** `maind` остановлен; трафик колонки ограничен локальной сетью (`ESPHome Native API :6053` + `Sendspin`).
- **Непроверенные пункты PR #58 (обязательны к проверке в Phase 0 на нашей Станции 2):**
  1. Состояние `SPK mute` на `hw:0` после загрузки без `maind`.
  2. Инициализация `Master Playback Volume` до первого открытия `soft_volume`.
  3. Воспроизведение MP3-earcons и якорь пре-ролла `spotter_get_unhandled_nbytes`.
  4. Качество эхоподавления (barge-in и ducking) при одновременном Sendspin + голос.
  5. Лицензия Pulsar — **AGPL-3.0** (для личного использования без проблем; при публикации форка изменения нужно открывать под AGPL-3.0).

---

### 1.2. Интеллектуальное ядро и голос (`OpenCode` V2 + `Qwen 3.8 Omni`)

| Компонент | Подтверждённые факты | Вердикт |
|---|---|---|
| **OpenCode V2 (`opencode serve`)** | Локальный агентный сервер (HTTP REST + SSE на `127.0.0.1:4096`): поддерживает постоянные и фоновые сессии, потоковые SSE-дельты, отмену хода, скиллы (`<opencode.home>/config/opencode/skills`, `$HOME/.agents/skills`) и MCP-серверы (`mcp.servers.*` в генерируемом `opencode.json`). Авторизация — через API-ключ `opencode.api_key` (`{env:OPENCODE_PROVIDER_API_KEY}`), без OAuth device-code login | **Основное интеллектуальное ядро ENGRAM** |
| **Alibaba Cloud Model Studio / DashScope (`Qwen 3.8 Omni`)** | Пара родственных моделей: **`qwen3.8-omni-flash`** через `/compatible-mode/v1/chat/completions` (`stream: true`, `reasoning_effort: "low"`, `tool_choice: "auto"`; вариант `-notools` без `tool_choice` для консолидации памяти) и **`qwen3.8-omni-flash-realtime`** по прямому WebSocket (`wss://{workspace_id}.{region}.maas.aliyuncs.com/api-ws/v1/realtime`, 16 kHz mono PCM16 in / 24 kHz mono PCM16 out, `semantic_vad`, `response.cancel`, голос по умолчанию `Tina`, без WebRTC/Opus). Обе модели нужны вместе, так как Model Studio не отдаёт `qwen3.8-omni-flash-realtime` через Chat Completions и не включает `reasoning`/`tool_choice` на Realtime WebSocket | **Целевая связка моделей для `realtime` и `local` режимов** |
| **[rison1337/Alisa-ChatGPT-voice-assistant](https://github.com/rison1337/Alisa-ChatGPT-voice-assistant)** | Работает либо нативно на колонке (нарушает требование сетевой изоляции), либо через веб-интерфейс в Chromium (нет агентных инструментов, нет MCP, хрупкий UI-мост) | **Не брать** |
| **Home Assistant Assist как основной оркестратор** | Ограничения, подтверждённые в `pulsar/docs/voice.md`: жёсткий лимит 15 с на STT VAD, синхронный цикл «вопрос → ответ», отсутствие нативной многозадачности/управления фоновыми агентными задачами | **Не делать обязательным ядром.** `engram-core` говорит с Pulsar напрямую по ESPHome Native API (`crates/engram-esphome`). HA можно подключить позже как опциональный MCP-инструмент для умного дома |

---

### 1.3. Мультимедиа (`Music Assistant` + `Sendspin` + Browser Audio)

- **[Music Assistant](https://github.com/music-assistant/server)** (`ghcr.io/music-assistant/server`) нативно интегрирован с **Sendspin** (уже встроен в Pulsar), даёт очередь, поиск, локальную медиатеку, радио, подкасты и стриминговые провайдеры без разработки медиасервера с нуля.
- **Произвольный веб-контент из браузера (Playwright):**
  - Если сайт отдаёт прямой поток/URL (`yt-dlp`, радио, медиассылка) → OpenCode передаёт URL напрямую в Music Assistant.
  - Если контент воспроизводится только внутри браузера (защищённый веб-плеер, видео на произвольном сайте) → headless Chromium (управляемый агентом через Playwright CLI) выводит звук в виртуальный **PipeWire/PulseAudio sink** на ENGRAM Server, а лёгкий мост (`pipewire → ffmpeg/Sendspin` или локальный HTTP-поток в Music Assistant) гонит этот звук на Станцию 2 с сохранением ducking и управления громкостью.

---

## 2. Целевая архитектура ENGRAM

```mermaid
flowchart LR
    subgraph Station["ENGRAM Station (Яндекс Станция 2 · LAN only, без интернета)"]
        HW["Микрофоны (4) + VQE (AEC) + Спотер\nДинамики (hardvold/ALSA) + LED /dev/fb0 + Кнопки"]
        Pulsar["Pulsar (Rust, без изменений)\n• ESPHome Native API :6053\n• Sendspin Player (Music)\n• GStreamer Announce (TTS) + Ducking"]
        HW <--> Pulsar
    end

    subgraph Server["ENGRAM Server (Linux · LAN + Internet)"]
        Core["engram-core (Rust)\n• ESPHome API Client (engram-esphome)\n• Dialogue FSM (barge-in, follow-up)\n• Qwen Realtime WS Client (16k/24k PCM16)\n• Background Task Manager & TTS Stream"]
        Voice["Локальный голосовой контур (ml-worker :8093)\n• Silero VAD\n• STT: GigaAM / faster-whisper\n• TTS: Silero TTS / Piper"]
        OpenCode["OpenCode V2 (opencode serve :4096)\n• HTTP REST + SSE\n• qwen3.8-omni-flash (DashScope API key)\n• Persistent Voice Session + Worker Sessions"]
        Tools["MCP & Инструменты (mcp.servers.*)\n• engram-media-mcp\n• engram-tasks-mcp\n• engram-memory-mcp (Qdrant)\n• playwright-cli / Skills"]
        MA["Music Assistant (Docker)\n• Провайдеры, очереди, радио, файлы\n• Sendspin Server"]
        BrowserAudio["Browser Audio Bridge\n• Chromium (Playwright) -> PipeWire Sink\n• Stream -> Music Assistant / Sendspin"]

        Core <--> Voice
        Core <--> OpenCode
        OpenCode <--> Tools
        Tools <--> MA
        Tools <--> BrowserAudio
        BrowserAudio --> MA
    end

    Pulsar <-->|"ESPHome Native API :6053\n(16 kHz VQE PCM, TTS Announce, LED, кнопки)"| Core
    MA -->|"Sendspin Audio (LAN)\n(Музыка / Браузер -> авто-ducking)"| Pulsar
```

### Принцип разделения задач и многозадачности
1. **Интерактивная голосовая сессия (режим `realtime` и `local`):** в режиме `realtime` прямой WebSocket к `qwen3.8-omni-flash-realtime` обеспечивает живой приём речи (`semantic_vad`, 16 kHz PCM16 → 24 kHz PCM16, голос `Tina`) и делегирует действия через единственный инструмент `ask_engram_agent` в постоянную сессию OpenCode (`qwen3.8-omni-flash`). В режиме `local` локальный STT/TTS работает напрямую с OpenCode.
2. **Фоновые агентные сессии (`worker_*`):** для долгих задач (поиск и анализ в браузере через Playwright, сложные многоэтапные поручения) OpenCode или оркестратор запускает отдельную асинхронную сессию в `opencode serve`. Пользователь может продолжать разговаривать, управлять музыкой, спрашивать статус («как там задача?») и отменять задачи. По завершении фоновой задачи `engram-core` мягко уведомляет голосом через канал `Announce` (если пользователь сейчас не в активном диалоге).
3. **Низкая задержка ответа (Sentence Streaming):** в режиме `local` `engram-core` подписывается на SSE-поток `opencode serve`, режет текст по границам предложений и сразу синтезирует первую фразу в TTS → отдаёт в Pulsar `Announce`, пока модель дописывает остальной ответ.
4. **Перебивание (Barge-in) и продолжение диалога:**
   - При срабатывании спотера/кнопки во время речи ассистента Pulsar прерывает `Announce`, а `engram-core` отменяет активный ход в OpenCode (и шлёт `response.cancel` в Realtime WebSocket) и начинает новую запись.
   - После завершения ответа `engram-core` при необходимости включает окно продолжения диалога (через `continue_conversation` в ESPHome API + Silero VAD), чтобы пользователь мог отвечать без повторного ключевого слова.
5. **Сетевая изоляция Станции 2:** на OpenWrt закрывается весь выход в WAN (IPv4 + IPv6) для MAC `AA:BB:CC:DD:EE:FF`; разрешён только трафик внутри LAN до ENGRAM Server.

---

## 3. Матрица «Без изменений / Адаптация / Своя разработка»

| Компонент | Статус | Что именно делаем |
|---|---|---|
| **Pulsar** (на Станции 2) | **Без изменений** (Phase 0–1) / точечный патч только при баге на Станции 2 | Ставим armhf-сборку, валидируем VQE/ducking/LED/кнопки; `maind` отключён |
| **OpenCode V2 (`opencode serve`)** | **Без изменений** | Запускаем на ENGRAM Server (`127.0.0.1:4096`) с генерируемым `opencode.json` и ключом `{env:OPENCODE_PROVIDER_API_KEY}` |
| **Music Assistant** | **Без изменений** (Docker) | Подключаем к Sendspin-плееру Pulsar, настраиваем нужные провайдеры |
| **Playwright CLI** | **Без изменений** | Подключаем как навык агента; запускаем Chromium с выводом в PipeWire virtual sink |
| **Silero VAD + STT (`GigaAM` ONNX / `faster-whisper` int8) + TTS (`Silero` / `Piper` / `Kokoro` ONNX)** | **Без изменений** (готовые движки/контейнеры, **aarch64 / CPU-ONNX**) | Без зависимости от CUDA: единая лёгкая связка работает локально на macOS (dev) и на Linux aarch64-сервере (prod) |
| **Browser Audio Bridge** | **Лёгкая обвязка (~100–200 строк / systemd + ffmpeg)** | Захват PipeWire virtual sink → локальный HTTP/ICY поток в Music Assistant (или Sendspin) |
| **`engram-core` + `engram-media-mcp` + `engram-tasks-mcp` + `engram-memory-mcp`** | **Собственная разработка (ядро проекта, Rust)** | Оркестратор: `engram-esphome` ↔ VAD/STT/TTS & Qwen Realtime WS ↔ `opencode serve` (HTTP REST + SSE) + менеджер фоновых задач + MCP-инструменты управления медиа, задачами и памятью Qdrant |
| **Кастомное слово активации «Энграмма»** | **Исследование (Phase 4)** | Не блокирует MVP; на MVP используются родные спотеры прошивки, затем проверяем `openWakeWord`/`microWakeWord` на 16 kHz VQE-потоке Станции 2 |

---

## 4. Техническое задание для инженерной команды (поэтапно)

### Фаза 0. Инфраструктура и стендовая валидация Pulsar на Станции 2 (2–3 дня)
- **Задачи:**
  1. Инициализировать репозиторий `engram` (структура: `docs/`, `core/`, `mcp/`, `deploy/`, `station/`).
  2. На OpenWrt закрыть WAN-доступ для MAC `AA:BB:CC:DD:EE:FF` (разрешена только LAN).
  3. Установить `Pulsar` на Станцию 2 (с сохранением возможности быстрого отката к стоку).
  4. Проверить чек-лист из `pulsar/docs/station2.md`:
     - захват VQE 16 kHz при тишине и при громкой музыке (60–80%);
     - работу `hardvold` и громкости до/после первого открытия `soft_volume`;
     - состояние `SPK mute`, физический переключатель микрофона, сенсорные кнопки, LED-панель `/dev/fb0`;
     - приём аудио по Sendspin из Music Assistant и автоприглушение (ducking) при `Announce`.
- **Критерий приёмки (Go / No-Go):**
  - Колонка полностью изолирована от интернета; VQE чисто выделяет речь поверх музыки по Sendspin; ducking срабатывает и восстанавливает громкость; физический mute полностью глушит микрофоны.
  - Если обнаружен критический дефект Pulsar на Станции 2 → оцениваем точечный PR в Pulsar vs переход на План B (`yandex-quasar`).

### Фаза 1. Минимальный голосовой контур ENGRAM (`engram-core` + `OpenCode`) (5–7 дней)
- **Задачи:**
  1. Реализовать клиент **ESPHome Native API** (`engram-esphome`) в `engram-core`: подключение к Pulsar, приём 16 kHz PCM после wake word, управление LED-состояниями, отправка аудио в канал `Announce`, обработка `continue_conversation` и barge-in.
  2. Подключить локальные **Silero VAD + STT + TTS** (с потоковой озвучкой по предложениям) и прямой WebSocket-клиент `qwen3.8-omni-flash-realtime`.
  3. Реализовать HTTP REST + SSE клиент к **`opencode serve`** (`127.0.0.1:4096`, авторизация через `opencode.api_key` → `{env:OPENCODE_PROVIDER_API_KEY}`, постоянная голосовая сессия, потоковые SSE-дельты, отмена хода, настраиваемый системный промпт ENGRAM).
  4. Реализовать политику безопасности: разграничение рабочих директорий/инструментов, голосовое подтверждение для опасных команд (или запрет деструктивных операций без явного подтверждения).
- **Критерий приёмки:**
  - Задержка до начала первой фразы ответа ≤ 2.5–3.5 с на простых запросах;
  - Работает диалог без повторного wake word и корректное перебивание;
  - Станция остаётся строго в LAN, аудио до wake word не покидает Станцию, ключ `opencode.api_key` хранится только на сервере.

### Фаза 2. Мультимедиа и одновременный голос (`Music Assistant` + `Browser Audio`) (4–6 дней)
- **Задачи:**
  1. Развернуть **Music Assistant** (Docker) и связать с Sendspin-плеером Pulsar.
  2. Разработать **`engram-media-mcp`** для OpenCode: поиск/воспроизведение через Music Assistant, воспроизведение произвольного URL (`yt-dlp` / радио / поток), управление паузой/перемоткой/очередью/громкостью, получение `now_playing`.
  3. Подключить **Playwright CLI** + **Browser Audio Bridge** (PipeWire virtual sink → поток в Music Assistant / Sendspin), чтобы OpenCode мог открыть любой веб-сайт/видео и вывести звук на колонку.
  4. Протестировать одновременную работу: музыка/браузер играет → wake word → музыка приглушается (не останавливается) → диалог → громкость плавно возвращается; явные команды «пауза/стоп/тише/дальше» имеют приоритет.
- **Критерий приёмки:**
  - Любой из 3 источников (Music Assistant, прямой URL, произвольный сайт в Playwright) играет на Станции 2;
  - Голосовой диалог работает поверх музыки без ложных срабатываний на собственный звук Станции.

### Фаза 3. Многозадачность и фоновые агентные задачи (3–5 дней)
- **Задачи:**
  1. Разработать **`engram-tasks-mcp`** и менеджер фоновых сессий OpenCode в `engram-core`: запуск независимой задачи, список активных задач, статус/прогресс, передача уточнения, отмена.
  2. Реализовать очередь неинвазивных голосовых уведомлений (озвучка результата фоновой задачи через `Announce`, когда диалог в состоянии `idle`, с мягким ducking музыки).
  3. Добавить базовую наблюдаемость: структурированные логи (задержки VAD/STT/OpenCode/TTS, состояние задач), systemd/Docker Compose, инструкция отката Станции 2.
- **Критерий приёмки:**
  - Во время выполнения долгой задачи (например, исследование в браузере 1–2 минуты) пользователь свободно ведёт обычный диалог и управляет музыкой, может спросить статус, отменить задачу и получает голосовое уведомление по завершении.

### Фаза 4. Исследование слова активации «Энграмма» и полировка (после MVP)
- Оценить обучение и запуск `openWakeWord` / `microWakeWord` на 16 kHz VQE-выходе Станции 2 (или вторым каскадом в Pulsar) и сравнить ложные срабатывания/задержку со штатным спотером Яндекса.

---

## 5. Ключевые риски и меры снижения

| Риск | Вероятность | Мера снижения |
|---|---|---|
| Экспериментальный статус PR #58 Pulsar на Станции 2 (непроверенные `SPK mute`, `soft_volume`, pre-roll) | Средняя | Вынесено в отдельный Phase 0 с жёстким Go/No-Go и сохранённым бэкапом стока; План B — `yandex-quasar` |
| Изменение протокола/API `opencode serve` или DashScope Realtime | Средняя | Изолированный адаптер-слой `OpenCodeClient` (HTTP REST + SSE) и отдельный прямой WebSocket-клиент `qwen3.8-omni-flash-realtime` с автоматическим `fallback_local` на локальный STT/TTS |
| Высокая задержка ответа на CPU-сервере (STT + TTS) | Средняя | Стриминг TTS по предложениям + подбор моделей строго под доступное железо (CPU: `Silero TTS` + `faster-whisper small/medium` или `GigaAM` ONNX; GPU: `GigaAM` + `F5-TTS`/быстрый нейроголос) |
| Утечка трафика Станции в интернет / автообновление | Низкая | Двойная защита: `yandex-noupdate.sh` на колонке + правило `REJECT WAN` по MAC на OpenWrt |
