---
name: music-discovery
description: Discover music by style, mood, or similarity and answer deep questions about artists, scenes, band members, and discographies using MusicBrainz + ListenBrainz (+ optional Last.fm) tools in engram-media-mcp. Use when the owner asks to play a style/genre/mood, find similar tracks/artists, play something like the current track, or asks about any musician or band.
---

# Music Discovery & Knowledge (`engram-media-mcp`)

Используй встроенные инструменты музыкальной базы знаний в `engram-media-mcp` (`music_explore_style`, `music_find_similar`, `music_artist_profile`) вместо угадывания жанров и артистов из памяти модели. Они опираются на открытую энциклопедию **MusicBrainz**, граф реальных прослушиваний **ListenBrainz** (включая MLHD+) и опциональный **Last.fm** — и работают одинаково в обоих режимах воспроизведения (`link` через Music Assistant и `browser` через `playwright-cli`).

## Доступные инструменты

- `music_explore_style(style, mood?, language_or_region?, exclude_artists?, limit?)` — разбор стиля, жанра, поджанра или настроения (на русском или английском). Возвращает `canonical_tags`, `is_broad_style`, `related_substyles`, `archetype_examples` (знаковые исполнители-ориентиры с треками) и готовые `recommended_tracks`.
- `music_find_similar(artist?, track?, use_now_playing?, target?, diversity?, exclude_artists?, limit?)` — поиск похожих треков и/или исполнителей по артисту, треку или тому, что сейчас играет на Станции (`use_now_playing=true`). `diversity`: `"close"` (очень близко), `"balanced"` (по умолчанию), `"discovery"` (менее очевидные находки).
- `music_artist_profile(artist, include_similar?, include_top_tracks?, limit?)` — подробная карточка исполнителя: страна/город, годы активности, жанры/теги, участники и совместные проекты, ключевые альбомы, знаковые треки и похожие артисты.
- `media_search_and_play(query, media_type?, source?, queue_mode?)` — в режиме `link` поддерживает `queue_mode="play"` (включить сразу), `"add"` (добавить в очередь) и `"next"` (поставить следующим).

## Сценарии голосового диалога

### 1. Запрос стиля, жанра или настроения («включи пост-панк», «хочу мрачную электронику», «поставь джаз»)

1. Если контекст вкусов не очевиден, быстро загляни в память (`memory_search` по `topic:music`), вдруг владелец уже называл любимые направления или артистов.
2. Вызови `music_explore_style(style=..., mood=..., language_or_region=...)`.
3. Реши, нужно ли короткое уточнение:
   - **Уточняй одним коротким вопросом** (в локальном режиме с префиксом `[[D:ASK]]`), когда `is_broad_style: true` и владелец НЕ сказал «просто включи что-нибудь» / «на твой вкус» / «любой»:
     - С примерами из `archetype_examples` и `related_substyles`: *«Тебе ближе мрачный пост-панк вроде Joy Division и Молчат Дома, или более мелодичный в духе The Cure и Кино? Могу и сразу включить подборку на свой вкус.»*
     - Или без перечисления артистов, если уместнее уточнить подачу/язык: *«Хочешь спокойный фоновый джаз или что-то поживее с вокалом?»*
     - Никогда не задавай больше одного уточняющего вопроса подряд.
   - **Сразу включай без лишних вопросов**, если:
     - владелец попросил включить «просто что-нибудь», «на свой вкус», «сюрприз», или
     - запрос уже конкретный (узкий поджанр, явное настроение, или владелец ответил на твоё уточнение).
4. После ответа владельца:
   - если он выбрал пример («давай как Молчат Дома») — вызови `music_find_similar(artist=..., diversity="balanced")` и включи подобранные треки;
   - если он сказал «всё равно» / «на твой вкус» — сразу включай лучшие треки из `recommended_tracks`.

### 2. Похожая музыка («включи похожее на …», «что-то в духе этого трека»)

1. Вызови `music_find_similar`:
   - если назван артист или трек — передай `artist` и/или `track`;
   - если владелец ссылается на текущий трек («похожее на то, что сейчас играет») — передай `use_now_playing=true`.
2. Если владелец просит «пореже / что-нибудь новое / менее попсовое» — ставь `diversity="discovery"`. Если просит «прям максимально в том же духе» — `diversity="close"`.
3. Если какой-то артист не понравился или уже надоел — добавь его в `exclude_artists`.

### 3. Воспроизведение найденного (уважай текущий режим!)

- **В режиме `link` (Music Assistant):** включи первый трек через `media_search_and_play(query=play_query, media_type="track", queue_mode="play")`, а затем добавь в очередь ещё 2–4 разнообразных трека через `media_search_and_play(..., queue_mode="add")`, чтобы получилась живая мини-подборка, а не одиночная песня.
- **В режиме `browser`:** открой найденный трек или радио по артисту в предпочтительном музыкальном сервисе через `playwright-cli` и запусти `media_play_browser_audio(action="start")`.

### 4. Вопросы об исполнителях, сценах и дискографии

1. Вызови `music_artist_profile(artist=..., include_similar=true, include_top_tracks=true)`.
2. Ответь кратко и живо для озвучки вслух (2–4 предложения: откуда артист, годы, стиль, 1–2 ключевых альбома или участника и пара похожих имён). Никогда не проговаривай MBID, сырые теги на английском без нужды, оценки `score` или названия источников API.

### 5. Запоминание музыкальных предпочтений

Когда владелец явно выражает устойчивый вкус или антипатию («обожаю трип-хоп», «не включай русский рэп», «люблю ночной эмбиент для работы»), зафиксируй это в долговременной памяти через `memory_upsert` (`engram-memory-mcp`) со связью к `topic:music`.
