---
name: browser-cast
description: Stream the shared ENGRAM Chromium browser to any Google Cast receiver (TV, projector, monitor, smart display, media box) via engram-media-mcp. Audio defaults to Yandex Station 2 ('station') or can be routed into the Cast stream ('cast') without duplicating on the Station. Use when the user asks to show the browser on a TV/projector/screen, discover or bind Cast devices, stop casting, switch audio output, or adjust stream resolution/FPS/latency.
---

# Browser Google Cast

ENGRAM can stream the visible shared browser (`DISPLAY=:99`) to any Google Cast receiver (TV, projector, monitor with Chromecast, smart display, media box).

- **`audio_output="station"` (default):** video-only Cast stream (`-an`); all browser and assistant audio stays on Yandex Station 2.
- **`audio_output="cast"`:** real browser audio is transmitted in the Cast stream alongside video, and active browser audio playback on Station 2 is stopped so audio does not duplicate on the Station.

Stream settings (`1080p`/`720p`, `fps`, `latency_preset`, `transport`, `audio_output`) are unified between the Admin noVNC view and Google Cast.

## Available MCP Tools (`engram-media-mcp`)

- `cast_discover_devices(subnet_cidr?)` — scan LAN (mDNS + RFC1918 `/24` TCP probe) for Google Cast receivers.
- `cast_list_devices()` — list bound Cast receivers, default device, active cast session, and current unified stream settings.
- `cast_bind_device(host, name, aliases?, is_default?, port?)` — bind or update a Cast receiver by LAN IP and name.
- `cast_unbind_device(device)` — remove a bound Cast receiver by id or name.
- `cast_browser_start(device?, resolution?, fps?, latency_preset?, transport?, audio_output?)` — start Cast stream to an external display/receiver (uses default device if `device` is omitted).
- `cast_browser_stop()` — stop active Cast stream (browser and Station 2 audio continue running).
- `cast_update_stream_settings(resolution?, fps?, latency_preset?, transport?, audio_output?)` — update unified stream settings (restarts active Cast stream cleanly if running).

## Voice Scenarios & Behavior

1. **«Покажи браузер на телевизоре / проекторе / экране» / «Выведи браузер на внешний экран»:**
   - Call `cast_browser_start()` (or pass `device` if the user named a room or receiver, e.g. «в гостиной», «проектор»).
   - If it returns `no_default_cast_device`, immediately call `cast_discover_devices()`, speak the discovered device names concisely and naturally in Russian (omit technical UUIDs, ports, and raw JSON), and ask which one to bind and use.

2. **«Какие устройства / экраны / приёмники есть в сети?»:**
   - Call `cast_discover_devices()` (and optionally `cast_list_devices()` if helpful to note already bound ones).
   - Speak only human-readable names and models naturally (never read out UUIDs or port numbers).

3. **«Запомни / привяжи экран [название] по адресу [IP]»:**
   - Call `cast_bind_device(host=..., name=..., aliases=..., is_default=...)`.
   - Confirm concisely that the Cast receiver is saved.

4. **«Открой [сайт / видео / дашборд] и покажи на экране / телевизоре / проекторе»:**
   - Open/navigate to the page in the shared visible browser using `agent-browser` (via shell; CDP is configured automatically).
   - Call `cast_browser_start()` (and if `audio_output` is `"station"` and the user wants browser audio on Station 2, `media_play_browser_audio(action="start")`).

5. **«Переведи звук на трансляцию» / «Передай звук на экран»:**
   - Call `cast_update_stream_settings(audio_output="cast")`.
   - Confirm concisely that browser audio is now routed into the Cast stream (and not duplicated on Station 2).

6. **«Верни звук на станцию» / «Выводи звук только на Станцию»:**
   - Call `cast_update_stream_settings(audio_output="station")`.
   - Confirm concisely that Cast is video-only again and audio stays on Station 2.

7. **«Убери браузер с экрана» / «Выключи трансляцию»:**
   - Call `cast_browser_stop()`.
   - Mention briefly that casting is stopped while the browser and Station 2 audio keep running.

8. **«Сделай 1080p / 720p / 60 fps / минимальную задержку / переключи на HLS»:**
   - Call `cast_update_stream_settings(...)` with the requested fields (`resolution`, `fps`, `latency_preset`, `transport`, `audio_output`).
   - Confirm the updated settings naturally.
