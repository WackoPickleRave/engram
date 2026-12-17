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

### 1.2. Интеллектуальное ядро и голос (`Codex App Server` vs `Native Voice`)

| Компонент | Подтверждённые факты | Вердикт |
|---|---|---|
| **[openai/codex (`codex-rs/app-server`)](https://github.com/openai/codex/tree/main/codex-rs/app-server)** | Официальный JSON-RPC сервер Codex: работает с подпиской ChatGPT через `codex login` (`account/chatgptAuthTokens/refresh`), поддерживает `thread/*`, `turn/*`, потоковые дельты (`item/agentMessage/delta`), отмену/перебивание, MCP-серверы (`mcpServer/*`), память тредов (`thread/memory/read`) и подтверждение опасных команд (`item/commandExecution/requestApproval`) | **Основное интеллектуальное ядро ENGRAM** |
| **[AurelioB/ha-codex-voice](https://github.com/AurelioB/ha-codex-voice)** | Показывает, что экспериментальный нативный WebRTC realtime-голос Codex (`conversation_mode: native`) **не поддерживает инструменты/MCP (tool-free)** и нестабилен. Сам автор рекомендует гибрид: локальный STT + Codex Conversation + локальный TTS | **Использовать как референс OAuth/App-Server; нативный realtime voice НЕ брать в качестве основы** |
| **[rison1337/Alisa-ChatGPT-voice-assistant](https://github.com/rison1337/Alisa-ChatGPT-voice-assistant)** | Работает либо нативно на колонке (нарушает требование сетевой изоляции), либо через веб-ChatGPT в Chromium (нет агентных инструментов Codex, нет MCP, хрупкий UI-мост) | **Не брать** |
| **Home Assistant Assist как основной оркестратор** | Ограничения, подтверждённые в `pulsar/docs/voice.md`: жёсткий лимит 15 с на STT VAD, синхронный цикл «вопрос → ответ», отсутствие нативной многозадачности/управления фоновыми агентными задачами | **Не делать обязательным ядром.** `engram-core` говорит с Pulsar напрямую по ESPHome Native API (`aioesphomeapi`). HA можно подключить позже как опциональный MCP-инструмент для умного дома |

---

### 1.3. Мультимедиа (`Music Assistant` + `Sendspin` + Browser Audio)

- **[Music Assistant](https://github.com/music-assistant/server)** (`ghcr.io/music-assistant/server`) нативно интегрирован с **Sendspin** (уже встроен в Pulsar), даёт очередь, поиск, локальную медиатеку, радио, подкасты и стриминговые провайдеры без разработки медиасервера с нуля.
- **Произвольный веб-контент из браузера (Playwright):**
  - Если сайт отдаёт прямой поток/URL (`yt-dlp`, радио, медиассылка) → Codex передаёт URL напрямую в Music Assistant.
  - Если контент воспроизводится только внутри браузера (защищённый веб-плеер, видео на произвольном сайте) → headless Chromium (управляемый Codex через Playwright MCP / CLI) выводит звук в виртуальный **PipeWire/PulseAudio sink** на ENGRAM Server, а лёгкий мост (`pipewire → ffmpeg/Sendspin` или локальный HTTP-поток в Music Assistant) гонит этот звук на Станцию 2 с сохранением ducking и управления громкостью.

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
        Core["engram-core (Python/asyncio)\n• ESPHome API Client (aioesphomeapi)\n• Dialogue FSM (barge-in, follow-up)\n• Background Task Manager\n• Sentence-streaming TTS Queue"]
        Voice["Локальный голосовой контур\n• Silero VAD\n• STT: GigaAM / faster-whisper\n• TTS: Silero TTS / Piper / F5-TTS"]
        Codex["Codex App Server (JSON-RPC)\n• ChatGPT OAuth (codex login)\n• Interactive Thread + Worker Threads\n• Approvals & Memory"]
        Tools["MCP & Инструменты\n• engram-media-mcp\n• engram-tasks-mcp\n• Playwright MCP / CLI\n• Web Search / Shell / Custom MCP"]
        MA["Music Assistant (Docker)\n• Провайдеры, очереди, радио, файлы\n• Sendspin Server"]
        BrowserAudio["Browser Audio Bridge\n• Chromium (Playwright) -> PipeWire Sink\n• Stream -> Music Assistant / Sendspin"]

        Core <--> Voice
        Core <--> Codex
        Codex <--> Tools
        Tools <--> MA
        Tools <--> BrowserAudio
        BrowserAudio --> MA
    end

    Pulsar <-->|"ESPHome Native API :6053\n(16 kHz VQE PCM, TTS Announce, LED, кнопки)"| Core
    MA -->|"Sendspin Audio (LAN)\n(Музыка / Браузер -> авто-ducking)"| Pulsar
```

### Принцип разделения задач и многозадачности
1. **Интерактивный голосовой тред (`voice_main`):** быстрый отклик, ведение диалога, уточнения, мгновенный вызов простых инструментов (музыка, громкость, быстрый факт, статус фоновых задач).
2. **Фоновые агентные треды (`worker_*`):** для долгих задач (поиск и анализ в браузере через Playwright, сложные многоэтапные поручения) Codex или оркестратор запускает отдельный асинхронный тред в `codex app-server`. Пользователь может продолжать разговаривать, управлять музыкой, спрашивать статус («как там задача?») и отменять задачи. По завершении фоновой задачи `engram-core` мягко уведомляет голосом через канал `Announce` (если пользователь сейчас не в активном диалоге).
3. **Низкая задержка ответа (Sentence Streaming):** `engram-core` подписывается на `item/agentMessage/delta` от `codex app-server`, режет поток по границам предложений и сразу синтезирует первую фразу в TTS → отдаёт в Pulsar `Announce` пока Codex дописывает остальной ответ.
4. **Перебивание (Barge-in) и продолжение диалога:**
   - При срабатывании спотера/кнопки во время речи ассистента Pulsar прерывает `Announce`, а `engram-core` шлёт `turn/interrupt` в активный голосовой тред Codex и начинает новую запись.
   - После завершения ответа `engram-core` при необходимости включает окно продолжения диалога (через `continue_conversation` в ESPHome API + Silero VAD), чтобы пользователь мог отвечать без повторного ключевого слова.
5. **Сетевая изоляция Станции 2:** на OpenWrt закрывается весь выход в WAN (IPv4 + IPv6) для MAC `AA:BB:CC:DD:EE:FF`; разрешён только трафик внутри LAN до ENGRAM Server.

---

## 3. Матрица «Без изменений / Адаптация / Своя разработка»

| Компонент | Статус | Что именно делаем |
|---|---|---|
| **Pulsar** (на Станции 2) | **Без изменений** (Phase 0–1) / точечный патч только при баге на Станции 2 | Ставим armhf-сборку, валидируем VQE/ducking/LED/кнопки; `maind` отключён |
| **Codex App Server** | **Без изменений** | Запускаем на ENGRAM Server с авторизацией через `codex login` |
| **Music Assistant** | **Без изменений** (Docker) | Подключаем к Sendspin-плееру Pulsar, настраиваем нужные провайдеры |
| **Playwright MCP / CLI** | **Без изменений** | Подключаем как инструмент к Codex; запускаем Chromium с выводом в PipeWire virtual sink |
| **Silero VAD + STT (`GigaAM` ONNX / `faster-whisper` int8) + TTS (`Silero` / `Piper` / `Kokoro` ONNX)** | **Без изменений** (готовые движки/контейнеры, **aarch64 / CPU-ONNX**) | Без зависимости от CUDA: единая лёгкая связка работает локально на macOS (dev) и на Linux aarch64-сервере (prod) |
| **Browser Audio Bridge** | **Лёгкая обвязка (~100–200 строк / systemd + ffmpeg)** | Захват PipeWire virtual sink → локальный HTTP/ICY поток в Music Assistant (или Sendspin) |
| **`engram-core` + `engram-media-mcp` + `engram-tasks-mcp`** | **Собственная разработка (ядро проекта)** | Оркестратор: `aioesphomeapi` ↔ VAD/STT/TTS ↔ `codex app-server` (JSON-RPC) + менеджер фоновых задач + MCP-инструменты управления медиа и задачами |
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

### Фаза 1. Минимальный голосовой контур ENGRAM (`engram-core` + `Codex App Server`) (5–7 дней)
- **Задачи:**
  1. Реализовать клиент **ESPHome Native API** (`aioesphomeapi`) в `engram-core`: подключение к Pulsar, приём 16 kHz PCM после wake word, управление LED-состояниями, отправка аудио в канал `Announce`, обработка `continue_conversation` и barge-in.
  2. Подключить локальные **Silero VAD + STT + TTS** (с потоковой озвучкой по предложениям).
  3. Реализовать JSON-RPC клиент к **`codex app-server`** (авторизация через `codex login`, управление тредом `voice_main`, подписка на `item/agentMessage/delta`, `turn/interrupt`, настраиваемый системный промпт ENGRAM).
  4. Реализовать политику безопасности: разграничение рабочих директорий/инструментов, голосовое подтверждение для `item/commandExecution/requestApproval` (или запрет деструктивных операций без явного подтверждения).
- **Критерий приёмки:**
  - Задержка до начала первой фразы ответа ≤ 2.5–3.5 с на простых запросах;
  - Работает диалог без повторного wake word и корректное перебивание;
  - Используется только подписка ChatGPT (`codex login`), аудио до wake word не покидает Станцию.

### Фаза 2. Мультимедиа и одновременный голос (`Music Assistant` + `Browser Audio`) (4–6 дней)
- **Задачи:**
  1. Развернуть **Music Assistant** (Docker) и связать с Sendspin-плеером Pulsar.
  2. Разработать **`engram-media-mcp`** для Codex: поиск/воспроизведение через Music Assistant, воспроизведение произвольного URL (`yt-dlp` / радио / поток), управление паузой/перемоткой/очередью/громкостью, получение `now_playing`.
  3. Подключить **Playwright MCP/CLI** + **Browser Audio Bridge** (PipeWire virtual sink → поток в Music Assistant / Sendspin), чтобы Codex мог открыть любой веб-сайт/видео и вывести звук на колонку.
  4. Протестировать одновременную работу: музыка/браузер играет → wake word → музыка приглушается (не останавливается) → диалог → громкость плавно возвращается; явные команды «пауза/стоп/тише/дальше» имеют приоритет.
- **Критерий приёмки:**
  - Любой из 3 источников (Music Assistant, прямой URL, произвольный сайт в Playwright) играет на Станции 2;
  - Голосовой диалог работает поверх музыки без ложных срабатываний на собственный звук Станции.

### Фаза 3. Многозадачность и фоновые агентные задачи (3–5 дней)
- **Задачи:**
  1. Разработать **`engram-tasks-mcp`** и менеджер фоновых тредов Codex в `engram-core`: запуск независимой задачи, список активных задач, статус/прогресс, передача уточнения, отмена (`turn/interrupt`).
  2. Реализовать очередь неинвазивных голосовых уведомлений (озвучка результата фоновой задачи через `Announce`, когда диалог в состоянии `idle`, с мягким ducking музыки).
  3. Добавить базовую наблюдаемость: структурированные логи (задержки VAD/STT/Codex/TTS, состояние задач), systemd/Docker Compose, инструкция отката Станции 2.
- **Критерий приёмки:**
  - Во время выполнения долгой задачи (например, исследование в браузере 1–2 минуты) пользователь свободно ведёт обычный диалог и управляет музыкой, может спросить статус, отменить задачу и получает голосовое уведомление по завершении.

### Фаза 4. Исследование слова активации «Энграмма» и полировка (после MVP)
- Оценить обучение и запуск `openWakeWord` / `microWakeWord` на 16 kHz VQE-выходе Станции 2 (или вторым каскадом в Pulsar) и сравнить ложные срабатывания/задержку со штатным спотером Яндекса.

---

## 5. Ключевые риски и меры снижения

| Риск | Вероятность | Мера снижения |
|---|---|---|
| Экспериментальный статус PR #58 Pulsar на Станции 2 (непроверенные `SPK mute`, `soft_volume`, pre-roll) | Средняя | Вынесено в отдельный Phase 0 с жёстким Go/No-Go и сохранённым бэкапом стока; План B — `yandex-quasar` |
| Изменение протокола/политик `codex app-server` | Средняя | Изолированный адаптер-слой `CodexClient` с версионированием методов; опора только на стабильные JSON-RPC методы (`thread/*`, `turn/*`, `item/agentMessage/delta`), без зависимости от экспериментального WebRTC voice |
| Высокая задержка ответа на CPU-сервере (STT + TTS) | Средняя | Стриминг TTS по предложениям + подбор моделей строго под доступное железо (CPU: `Silero TTS` + `faster-whisper small/medium` или `GigaAM` ONNX; GPU: `GigaAM` + `F5-TTS`/быстрый нейроголос) |
| Утечка трафика Станции в интернет / автообновление | Низкая | Двойная защита: `yandex-noupdate.sh` на колонке + правило `REJECT WAN` по MAC на OpenWrt |
