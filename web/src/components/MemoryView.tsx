import React, { useCallback, useEffect, useRef, useState } from "react";
import "@/lib/memory-graph.js";
import { Badge, Button, Card, IconButton, Input, Screen, Switch, Tag } from "@/andeus";
import { apiFetch } from "@/lib/api";
import type { MemoryGraphData } from "@/types/engram";

interface MemoryNode {
  id: string;
  label?: string;
  title?: string;
  group?: string;
  path?: string;
  tags?: string[];
  isTagNode?: boolean;
  unresolved?: boolean;
}

interface EngramMemoryGraphInstance {
  setData: (data: MemoryGraphData, autoTags?: boolean) => void;
  resume: () => void;
  pause: () => void;
  setSearchQuery: (q: string) => void;
  setShowTagsAsNodes: (v: boolean) => void;
  setVisibleGroup: (group: string, visible: boolean) => void;
  zoomBy: (factor: number) => void;
  resetView: () => void;
  selectNodeById: (id: string) => void;
}

declare global {
  interface Window {
    EngramMemoryGraph?: new (
      canvas: HTMLCanvasElement,
      options?: {
        onHoverNode?: (node: MemoryNode | null) => void;
        onSelectNode?: (node: MemoryNode | null) => void;
      }
    ) => EngramMemoryGraphInstance;
    renderEngramMarkdown?: (md: string) => string;
    ENGRAM_MEMORY_GROUPS?: Record<string, { label: string; color: string }>;
  }
}

const FILTER_GROUPS = [
  { id: "topic", label: "Темы", color: "#5ea2f2" },
  { id: "episode", label: "Беседы", color: "#4fcf88" },
  { id: "memory", label: "Факты", color: "#f4c744" },
  { id: "profile", label: "Профиль", color: "#ff6a2b" },
];

export function MemoryView({
  demoMode,
  onUnauthorized,
}: {
  demoMode: boolean;
  onUnauthorized: () => void;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const graphRef = useRef<EngramMemoryGraphInstance | null>(null);
  const graphDataRef = useRef<MemoryGraphData | null>(null);
  const noteReqSeqRef = useRef(0);

  const [search, setSearch] = useState("");
  const [showTags, setShowTags] = useState(false);
  const [visibleGroups, setVisibleGroups] = useState<Record<string, boolean>>({
    topic: true,
    episode: true,
    memory: true,
    profile: true,
  });
  const [statsText, setStatsText] = useState("Загрузка графа…");
  const [hoverLabel, setHoverLabel] = useState("");
  const [emptyHint, setEmptyHint] = useState("");
  const [selectedNode, setSelectedNode] = useState<MemoryNode | null>(null);
  const [mobileSheetOpen, setMobileSheetOpen] = useState(false);
  const [noteState, setNoteState] = useState<{
    loading: boolean;
    html: string;
    updatedAt?: string;
    tags: string[];
    error?: string;
  }>({ loading: false, html: "", tags: [] });

  const loadNote = useCallback(
    async (node: MemoryNode | null) => {
      setSelectedNode(node);
      if (!node) {
        setMobileSheetOpen(false);
        setNoteState({ loading: false, html: "", tags: [] });
        return;
      }
      setMobileSheetOpen(true);

      if (node.isTagNode) {
        setNoteState({
          loading: false,
          html: `<p>Тег <code>#${node.label || node.id}</code> объединяет связанные заметки в графе памяти.</p>`,
          tags: [node.label || node.id],
        });
        return;
      }
      if (node.unresolved || !node.path) {
        setNoteState({
          loading: false,
          html: `<p>Для узла «${node.title || node.label || node.id}» пока нет сохранённого файла заметки.</p>`,
          tags: node.tags || [],
        });
        return;
      }

      const seq = ++noteReqSeqRef.current;
      setNoteState({ loading: true, html: "", tags: node.tags || [] });
      const res = await apiFetch<{
        ok?: boolean;
        content?: string;
        updated_at?: string;
        tags?: string[];
        error?: string;
      }>(`/api/memory/note?path=${encodeURIComponent(node.path)}`, {
        demoMode,
        onUnauthorized,
      });
      if (seq !== noteReqSeqRef.current) return;

      if (res.ok && res.data && res.data.ok !== false) {
        const md = res.data.content || "";
        const html = window.renderEngramMarkdown
          ? window.renderEngramMarkdown(md)
          : md;
        setNoteState({
          loading: false,
          html,
          updatedAt: res.data.updated_at,
          tags: res.data.tags || node.tags || [],
        });
      } else {
        setNoteState({
          loading: false,
          html: "",
          tags: node.tags || [],
          error: res.error || "Не удалось загрузить заметку",
        });
      }
    },
    [demoMode, onUnauthorized]
  );

  const loadGraph = useCallback(async () => {
    setStatsText("Загрузка графа…");
    setEmptyHint("");
    const res = await apiFetch<MemoryGraphData>("/api/memory/graph", {
      demoMode,
      onUnauthorized,
    });
    if (!res.ok || !res.data || res.data.ok === false) {
      setStatsText("Ошибка загрузки графа");
      setEmptyHint(res.error || "Не удалось получить граф памяти.");
      return;
    }
    const data = res.data;
    graphDataRef.current = data;
    const s = data.stats || {};
    const nodeCount = Array.isArray(data.nodes) ? data.nodes.length : 0;
    setStatsText(
      `Темы: ${s.topics ?? 0} · Беседы: ${s.episodes ?? 0} · Факты: ${s.facts ?? 0} · Связи: ${s.links ?? 0}`
    );
    if (nodeCount === 0) {
      setEmptyHint("Граф памяти пока пуст.");
    }
    graphRef.current?.setData(data, false);
    graphRef.current?.resume();
  }, [demoMode, onUnauthorized]);

  useEffect(() => {
    const canvas = canvasRef.current;
    const GraphCtor = window.EngramMemoryGraph;
    if (!canvas || !GraphCtor) return;

    const instance = new GraphCtor(canvas, {
      onHoverNode: (node) => {
        setHoverLabel(node ? node.title || node.label || node.id : "");
      },
      onSelectNode: (node) => {
        void loadNote(node);
      },
    });
    graphRef.current = instance;
    void loadGraph();

    return () => {
      instance.pause();
      graphRef.current = null;
    };
  }, [loadGraph, loadNote]);

  const toggleGroup = (groupId: string) => {
    setVisibleGroups((prev) => {
      const next = !prev[groupId];
      graphRef.current?.setVisibleGroup(groupId, next);
      return { ...prev, [groupId]: next };
    });
  };

  const handleWikilinkClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = (e.target as HTMLElement).closest("[data-wikilink]") as HTMLElement | null;
    if (!target) return;
    const raw = (target.getAttribute("data-wikilink") || "").trim().toLowerCase();
    if (!raw || !graphDataRef.current?.nodes) return;
    const match = graphDataRef.current.nodes.find((n) => {
      const id = String(n.id || "").toLowerCase();
      const label = String(n.label || "").toLowerCase();
      const title = String(n.title || "").toLowerCase();
      const path = String(n.path || "").toLowerCase();
      return id === raw || label === raw || title === raw || path.endsWith(`${raw}.md`);
    });
    if (match?.id) {
      graphRef.current?.selectNodeById(String(match.id));
    }
  };

  const groupMeta = selectedNode?.group
    ? window.ENGRAM_MEMORY_GROUPS?.[selectedNode.group]
    : null;

  const noteBody = !selectedNode ? (
    <div className="flex h-full min-h-[200px] items-center justify-center text-center text-sm text-[var(--text-3)]">
      Нажмите на узел графа, чтобы прочитать заметку, её теги и связи.
    </div>
  ) : (
    <div className="space-y-3">
      <div className="flex items-center justify-between gap-2">
        <Badge tone="accent">{groupMeta?.label || selectedNode.group || "Узел"}</Badge>
        {noteState.updatedAt && (
          <span className="tabular text-[11px] text-[var(--text-3)]">
            {noteState.updatedAt}
          </span>
        )}
      </div>

      <h4 className="text-base font-semibold text-[var(--text-1)]">
        {selectedNode.title || selectedNode.label || selectedNode.id}
      </h4>

      {selectedNode.path && (
        <div className="font-mono text-[11px] text-[var(--text-3)]">
          {selectedNode.path}
        </div>
      )}

      {noteState.tags.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {noteState.tags.map((tag) => (
            <Tag key={tag}>#{tag.replace(/^#/, "")}</Tag>
          ))}
        </div>
      )}

      {noteState.loading && (
        <div className="text-xs text-[var(--text-3)]">Загрузка заметки…</div>
      )}

      {noteState.error && (
        <div className="rounded-[4px] border border-[var(--negative)] bg-[var(--negative-tint)] p-3 text-xs text-[var(--negative)]">
          {noteState.error}
        </div>
      )}

      {noteState.html && (
        <div
          onClick={handleWikilinkClick}
          className="engram-md engram-md-paper rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-paper)] p-3.5 text-xs leading-relaxed text-[var(--text-1)]"
          dangerouslySetInnerHTML={{ __html: noteState.html }}
        />
      )}
    </div>
  );

  return (
    <div className="flex flex-col gap-[var(--page-gap)]">
      {/* Toolbar */}
      <Card>
        <div className="flex flex-wrap items-center gap-2">
          <div className="min-w-0 flex-1">
            <Input
              icon="search"
              type="search"
              value={search}
              onChange={(val) => {
                setSearch(val);
                graphRef.current?.setSearchQuery(val);
              }}
              placeholder="Поиск по темам, беседам, фактам и #тегам…"
            />
          </div>

          <div className="flex items-center gap-1.5">
            <IconButton
              icon="plus"
              label="Приблизить"
              round
              size="m"
              onClick={() => graphRef.current?.zoomBy(1.2)}
            />
            <IconButton
              icon="minus"
              label="Отдалить"
              round
              size="m"
              onClick={() => graphRef.current?.zoomBy(0.83)}
            />
            <IconButton
              icon="repeat"
              label="Сброс вида"
              round
              size="m"
              onClick={() => graphRef.current?.resetView()}
            />
            <IconButton
              icon="reload"
              label="Обновить граф"
              round
              size="m"
              onClick={() => void loadGraph()}
            />
          </div>
        </div>

        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label="Фильтры групп памяти">
            {FILTER_GROUPS.map((g) => {
              const active = visibleGroups[g.id];
              return (
                <button
                  key={g.id}
                  type="button"
                  aria-pressed={active}
                  onClick={() => toggleGroup(g.id)}
                  className="inline-flex min-h-[26px] cursor-pointer items-center gap-1 rounded-[5px] border px-2 text-[11px] font-medium transition sm:min-h-[30px] sm:gap-1.5 sm:px-2.5 sm:text-xs"
                  style={{
                    background: active ? "var(--surface-paper)" : "transparent",
                    borderColor: active ? "var(--border-ink)" : "var(--border-hair)",
                    color: active ? "var(--text-1)" : "var(--text-3)",
                    boxShadow: active ? "var(--shadow-control)" : "none",
                    opacity: active ? 1 : 0.6,
                  }}
                >
                  <span
                    className="h-2 w-2 rounded-full"
                    style={{ backgroundColor: g.color }}
                  />
                  {g.label}
                </button>
              );
            })}
          </div>

          <Switch
            label="Теги как узлы"
            checked={showTags}
            onChange={(v) => {
              setShowTags(v);
              graphRef.current?.setShowTagsAsNodes(v);
            }}
          />
        </div>

        <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-[var(--text-3)]">
          <span className="tabular">{statsText}</span>
          {hoverLabel && <Badge tone="ink">{hoverLabel}</Badge>}
        </div>
      </Card>

      {/* Graph Screen + Desktop Inspector */}
      <div className="grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-12">
        <div className="lg:col-span-8">
          <Screen width="100%" padding={0}>
            <div className="relative h-[360px] w-full overflow-hidden sm:h-[480px] lg:h-[580px]">
              <canvas
                ref={canvasRef}
                aria-label="Интерактивный граф памяти Qdrant"
                className="block h-full w-full"
              />
              {emptyHint && (
                <div className="pointer-events-none absolute inset-0 flex items-center justify-center p-6 text-center text-sm text-[var(--screen-dim)]">
                  {emptyHint}
                </div>
              )}
            </div>
          </Screen>
        </div>

        {/* Desktop Note Card */}
        <div className="hidden lg:col-span-4 lg:block">
          <Card label="ИНСПЕКТОР ПАМЯТИ" title="Заметка" style={{ height: 590 }}>
            <div className="flex-1 overflow-y-auto pr-1">{noteBody}</div>
          </Card>
        </div>
      </div>

      {/* Mobile Bottom Sheet for selected node */}
      {mobileSheetOpen && selectedNode && (
        <div className="fixed inset-0 z-50 flex items-end bg-black/45 lg:hidden">
          <div
            className="pb-safe max-h-[78vh] w-full overflow-y-auto rounded-t-[12px] border-t border-[var(--border-ink)] p-3"
            style={{
              background: "var(--surface-raised)",
              boxShadow: "0 -8px 32px rgba(27,26,24,0.28)",
            }}
          >
            <div className="mb-3 flex items-center justify-between">
              <span className="text-[11px] font-semibold tracking-wider text-[var(--text-3)] uppercase">
                ЗАМЕТКА ПАМЯТИ
              </span>
              <IconButton
                icon="close"
                label="Закрыть заметку"
                round
                size="m"
                onClick={() => setMobileSheetOpen(false)}
              />
            </div>
            {noteBody}
          </div>
        </div>
      )}
    </div>
  );
}
