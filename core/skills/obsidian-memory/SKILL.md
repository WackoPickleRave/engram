---
name: obsidian-memory
description: Compatibility alias for ENGRAM's Qdrant semantic memory graph (`engram-memory-mcp`) and `ENGRAM/Profile.md`. Use `engram-memory-mcp` (`memory_search`, `memory_get_node`, `memory_upsert`, `memory_link`) to query and update Topics, Episodes, and Facts.
---

# ENGRAM Memory & Profile (`engram-memory-mcp`)

Long-term memory and semantic connections of Topics, Conversations (`episode`), and Facts (`memory`) live in Qdrant via **`engram-memory-mcp`** (see [engram-memory](../engram-memory/SKILL.md)).
Use `memory_search` and `memory_get_node` proactively before guessing, and `memory_upsert` / `memory_link` with explicit `concepts` and `edges` weights when recording durable facts. Keep `/var/lib/engram/vault/ENGRAM/Profile.md` concise and free of secrets.
