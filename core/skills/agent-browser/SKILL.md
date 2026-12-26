---
name: agent-browser
description: Automate the shared visible ENGRAM browser using agent-browser over CDP. Supports both playback modes: in 'link' mode (default), FIRST use engram-media-mcp via Music Assistant and use agent-browser only as fallback; in 'browser' mode, open and play music directly in the shared browser (defaulting to YouTube Music unless configured otherwise) and pair with media_play_browser_audio(action="start").
---

# Agent Browser CLI (ENGRAM Browser Audio Bridge)

Use `agent-browser` in shell commands to inspect or automate web pages in the shared visible `browser-audio-bridge` browser (`DISPLAY=:99`, visible over noVNC and Google Cast).

## Connection & Configuration

- `engram-core` configures CDP automatically via `$AGENT_BROWSER_CDP`, `$AGENT_BROWSER_CONFIG`, `$AGENT_BROWSER_SOCKET_DIR`, and `$HOME/.agent-browser/config.json` (with `idleTimeout: "10m"`, `maxSessions: 8`, `noAutoDialog: true`).
- Do **not** launch a local Chromium binary and do **not** pass `--headed` or `--executable-path`; `agent-browser` attaches directly to the shared visible browser over CDP.

## Session Isolation & Cleanup (Mandatory)

- Always isolate each task/worker with its own session name and pinned tab:
  `agent-browser --session <id> --pin-tab <command>` (use letters, digits, `-`, or `_` only, e.g. `--session task-music --pin-tab`).
- `--pin-tab` binds the session to its own tab so parallel workers do not interfere with each other. If a pinned tab was closed (`tab_gone`), recover with `tab list` or `tab new <url>`.
- **Always detach the daemon when finished:** run `agent-browser --session <id> close` at the end of every browser task so you never leave orphaned session daemons against `maxSessions: 8`.
  - Note: over CDP, `close` detaches the `agent-browser` daemon without killing the shared Chromium browser. To close a one-off tab itself, run `tab close` **before** `close`.

## Music & Audio Routing Rules

ENGRAM supports two persistent music playback modes (`link` and `browser`, configured in the dashboard or via `/api/media/playback-mode`):

1. **In `link` mode (default):**
   - **FIRST use `engram-media-mcp`** (`media_search_and_play`, `media_control`, `media_now_playing`) via Music Assistant (`RadioBrowser` and connected providers) — it plays directly on Yandex Station 2 in 1–2 seconds.
   - **Use `agent-browser` for music ONLY as a fallback** when the requested site or source is absent from Music Assistant or `media_search_and_play` finds no suitable match.
2. **In `browser` mode:**
   - **Open and play music directly in the shared visible browser** via `agent-browser` — do **not** bypass the browser with `yt-dlp` or Music Assistant providers.
   - Start from the user's configured default music service (default: **YouTube Music** `https://music.youtube.com`; also supports `yandex_music`, `vk_music`, `youtube`, or `auto` by request context) unless the user explicitly asks for a different service.
3. **Mandatory bridge activation (both modes when playing from browser):**
   - Whenever an audio page is opened or started via `agent-browser` in `browser-audio-bridge`, you **MUST** call `mcp__engram_media_mcp__media_play_browser_audio(action="start")` to route the browser audio stream (`stream.flac` / `stream.mp3`) to Yandex Station 2 — otherwise sound stays trapped inside `browser-audio-bridge`.

## Core Commands

```sh
# Open a page in an isolated pinned session and inspect interactive elements (@e1, @e2, ...)
agent-browser --session work-1 --pin-tab open https://music.youtube.com
agent-browser --session work-1 snapshot -i

# Compare changes since the previous snapshot on this tab (compact delta)
agent-browser --session work-1 diff snapshot

# Interact using @eN refs from snapshot
agent-browser --session work-1 click @e1
agent-browser --session work-1 focus @e2          # Preferred before browser_credentials_fill
agent-browser --session work-1 fill @e2 "text"
agent-browser --session work-1 press Enter

# Scroll page or inner scrollable container (SPAs, chat lists, playlists)
agent-browser --session work-1 scroll down 500
agent-browser --session work-1 scroll down 500 --selector "div.scroll-container"
agent-browser --session work-1 scrollintoview @e12

# Batch multiple sequential steps into a single shell turn (stops on first error with --bail)
agent-browser --session work-1 --pin-tab batch --bail \
  "open https://example.com" \
  "snapshot -i"

# Manage tabs (ids look like t1, t2, ... or custom labels)
agent-browser --session work-1 tab list
agent-browser --session work-1 tab new https://example.com
agent-browser --session work-1 tab close          # Closes current tab
agent-browser --session work-1 tab close t2       # Closes specific tab id or label

# Always detach session daemon when done
agent-browser --session work-1 close
```

- Prefer `batch --bail` whenever you already know 2+ consecutive actions (e.g. `fill` + `press Enter` + `wait 1500` + `snapshot -i`, or `open` + `snapshot -i`) to cut round-trips and token usage.
- Prefer `snapshot -i` for interactive controls (or `snapshot -c` when reading visible page text) and `diff snapshot` after clicks/scrolls instead of full snapshots.
- When filling saved credentials via `browser_credentials_fill`, use `focus @eN` (or `click @eN`) first and follow [browser-workflow](../browser-workflow/SKILL.md).

## Visual Inspection (`screenshot --annotate`)

When a DOM snapshot is not enough (canvas/player UI, layout checks, unlabeled icon buttons), capture an annotated screenshot where numbered `[N]` boxes match `@eN` refs:

```sh
agent-browser --session work-1 screenshot --annotate /tmp/engram-page.png
```

- **Direct images / opened tab verification:** After opening a URL or direct image (`.jpg`, `.png`, `cataas.com/cat`, etc.), `snapshot -c` returning `(empty page)` is expected for raw media without DOM text. Do **not** run `agent-browser screenshot` just to verify a page or image loaded (it can hang ~30 s on Xtigervnc/DRI3); verify with `agent-browser --session <id> tab list` (shows title & dimensions such as `cat (960×1280)` in ~0.5 s) and finish immediately.
- Pass `--full` for scrollable pages or a selector before the path to capture a single element.
- If coordinate interaction is needed after inspecting the image, use `agent-browser --session work-1 mouse move <x> <y>`, `mouse down`, `mouse up`, and `mouse wheel <dy> [dx]`.
- Do **not** screenshot login/password forms after `fill_failed` or while sensitive unmasked input may be visible (follow [browser-workflow](../browser-workflow/SKILL.md)).
- Remove or overwrite `/tmp/engram-page.png` when finished.

## Web Lookups, Tab Hygiene & Safety

- OpenCode's built-in `websearch` tool is disabled: use `agent-browser` in the shared browser for live web lookups (prefer fast text `snapshot -i` / `snapshot -c` over unnecessary screenshots). For simple structured lookups (weather, exchange rates, time), lightweight keyless HTTP APIs (e.g. `curl` to Open-Meteo or `wttr.in`) are also fine when faster.
- **Tab hygiene:** when a tab opened by the agent for a one-off task or search is no longer needed (not active music/Cast playback, not a tab opened by the user, and not waiting for the user to log in or complete a CAPTCHA in noVNC), close that tab (`agent-browser --session <id> tab close [t<N>]`) and then detach the session (`agent-browser --session <id> close`).
- **Waiting for manual user action in noVNC:** if a login, 2FA, QR code, or CAPTCHA requires the user to act in noVNC, **do NOT switch tabs and do NOT close that tab** (leave it visible in front, detach only your daemon with `close` if finishing the turn, and wait for the user).
- **CAPTCHA safety:** if a CAPTCHA or anti-bot challenge appears, stop immediately and ask the user to complete it manually in noVNC — never attempt to solve, click through, or bypass CAPTCHAs.
