---
name: engram-memory
description: Search and maintain ENGRAM's persistent Qdrant semantic memory graph (Topics, Episodes, Facts, and Owner Profile) using engram-memory-mcp with LLM-assigned concept weights and weighted edges. Use proactively before saying "I don't know" or guessing about preferences, projects, names, or past conversations.
---

# ENGRAM Semantic Memory Graph (`engram-memory-mcp` + Qdrant)

ENGRAM stores durable long-term memory in **Qdrant** as a weighted semantic graph of **Topics (`topic:*`)**, **Episodes/Conversations (`episode:*`)**, **Facts (`memory:*`)**, and **Owner Profile (`profile:owner` / `ENGRAM/Profile.md`)**.
Completed conversations are also consolidated automatically in the background by Qwen 3.8 Omni (`qwen3.8-omni-flash`, tool-free `-notools` variant via OpenCode).

## 1. Proactive Memory Search (Mandatory First Step)

Whenever you:
- are unsure about context, owner preferences, family/people names, home devices, routines, or ongoing projects,
- see the owner refer to something from a past conversation or topic,
- are about to say «не знаю» / «не помню» or guess —

**FIRST search Qdrant** via `engram-memory-mcp`:
1. Call `memory_search(query="...", include_neighbors=true)` using key Russian/English concepts.
2. Call `memory_get_node(id="...")` if you need the full episode dialogue or detailed notes of a specific hit.

## 2. Explicit Fact & Weight Management

When the owner explicitly asks you to remember, update, or correct an important preference, decision, or project detail:
1. Search first (`memory_search`) to check whether a broad `topic:*` or `memory:*` node already exists.
2. **Topic granularity rule:** `topic:*` nodes MUST be broad, durable domains, projects, specific games, or services (e.g., `topic:music`, `topic:browser`, `topic:engram`, `topic:personal`, `topic:smart-home`, `topic:projects`). Never create a `topic:*` for a single quest, song, or one-off glitch. If no matching broad `topic:*` exists yet, create it with `memory_upsert(group="topic", ...)`.
3. Call `memory_upsert` with:
   - `group`: `"memory"` (for concrete durable facts/preferences/fixes) or `"topic"` (for broad themes),
   - `importance`: `0.1..1.0` reflecting how durable and central the fact is,
   - `tags`: non-empty category + concrete entity tags (e.g. `["умный-дом", "освещение"]`, `["музыка", "браузер", "youtube-music"]`),
   - `concepts`: 5–10 lowercase Russian/English semantic concepts & synonyms (always including the concrete game/service/project name) with weights `0.1..1.0` so Qdrant sparse search finds it effortlessly,
   - `edges`: **at least one** weighted link (`weight: 0.1..1.0`, `relation: "относится к теме" / "решает проблему" / ...`) to a broad `topic:*` node (never leave orphan `memory:*` nodes without a topic),
   - `supersedes`: list of old `memory:*` IDs if this new fact replaces an outdated preference or setting.
4. For durable core owner bio/household facts that should be present in every session, you may also update `/var/lib/engram/vault/ENGRAM/Profile.md` (never store secrets, tokens, or API keys).
