---
name: playwright-cli
description: Automate the shared visible RDP browser in ENGRAM using playwright-cli over CDP. Supports both playback modes: in 'link' mode (default), FIRST use engram-media-mcp via Music Assistant and use playwright-cli only as fallback; in 'browser' mode, open and play music directly in the shared browser (defaulting to YouTube Music unless configured otherwise) and pair with media_play_browser_audio(action="start").
---

# Playwright CLI (ENGRAM Browser Audio Bridge)

Use `playwright-cli` in shell commands to inspect or automate web pages in the shared visible `browser-audio-bridge` browser (`DISPLAY=:99`, visible over noVNC/RDP).

## Music & Audio Routing Rules

ENGRAM supports two persistent music playback modes (`link` and `browser`, configured in the dashboard or via `/api/media/playback-mode`):

1. **In `link` mode (default):**
   - **FIRST use `engram-media-mcp`** (`media_search_and_play`, `media_control`, `media_now_playing`) via Music Assistant (`RadioBrowser` and connected providers) — it plays directly on Yandex Station 2 in 1–2 seconds.
   - **Use `playwright-cli` for music ONLY as a fallback** when the requested site or source is absent from Music Assistant or `media_search_and_play` finds no suitable match.
2. **In `browser` mode:**
   - **Open and play music directly in the shared visible browser** via `playwright-cli` — do **not** bypass the browser with `yt-dlp` or Music Assistant providers.
   - Start from the user's configured default music service (default: **YouTube Music** `https://music.youtube.com`; also supports `yandex_music`, `vk_music`, `youtube`, or `auto` by request context) unless the user explicitly asks for a different service.
3. **Mandatory bridge activation (both modes when playing from browser):**
   - Whenever an audio page is opened or started via `playwright-cli` in `browser-audio-bridge`, you **MUST** call `mcp__engram_media_mcp__media_play_browser_audio(action="start")` to route the browser audio stream (`stream.flac` / `stream.mp3`) to Yandex Station 2 — otherwise sound stays trapped inside `browser-audio-bridge`.

## Connection & Configuration

- `engram-core` automatically renders both `/workspace/.playwright/cli.config.json` and `$HOME/.playwright/cli.config.json` with `browser.cdpEndpoint` pointing to `$BROWSER_CDP_ENDPOINT` (default `http://browser-audio-bridge:9222`), so `playwright-cli` connects to the shared visible browser from any working directory.
- Do **not** launch a local Chromium binary; always connect to the remote CDP endpoint in `browser-audio-bridge`.

## Web Lookups & Tab Hygiene

- OpenCode's built-in `websearch` tool is disabled: use `playwright-cli` in the shared browser for live web lookups (prefer fast text `playwright-cli snapshot` over unnecessary screenshots). For simple structured lookups (weather, exchange rates, time), lightweight keyless HTTP APIs (e.g. `curl` to Open-Meteo or `wttr.in`) are also fine when faster.
- **Tab hygiene:** when a tab opened by the agent for a one-off task or search is no longer needed (not active music/cast playback, not a tab opened by the user, and not waiting for the user to log in or complete a CAPTCHA in noVNC), **close that tab** (`playwright-cli tab-close [index]`) before finishing the task. Do not use `playwright-cli close` for a single tab.
- If a CAPTCHA or anti-bot check appears, stop and ask the user to complete it manually in noVNC (never attempt to bypass or solve CAPTCHAs).

## Common Commands

```sh
playwright-cli open https://music.youtube.com
playwright-cli snapshot
playwright-cli click <ref>
playwright-cli fill <ref> "text"
playwright-cli tab-list
playwright-cli tab-close
```

## Visual Inspection (`view_image`)

When a DOM snapshot is not enough (canvas/player UI, layout checks, captchas, or buttons without clear labels), capture a screenshot of the shared browser and inspect it with Codex's built-in `view_image` tool:

```sh
playwright-cli screenshot --filename /tmp/engram-page.png
```

- Pass `--full-page` for scrollable pages or a `<ref>` target to capture a single element.
- If coordinate interaction is needed after inspecting the image, use `playwright-cli mousemove <x> <y>`, `mousedown`, `mouseup`, and `mousewheel <dx> <dy>`.
- Do **not** screenshot login/password forms after `fill_failed` or while sensitive unmasked input may be visible (follow [browser-workflow](../browser-workflow/SKILL.md)).
- Remove or overwrite `/tmp/engram-page.png` when finished.
