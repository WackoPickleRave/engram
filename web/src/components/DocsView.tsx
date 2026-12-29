import React, { useMemo, useState } from "react";
import { Badge, Card, Input } from "@/andeus";
import {
  SimpleMarkdown,
  extractMarkdownHeadings,
  isTableSeparator,
} from "@/components/ui/markdown";

const RAW_DOCS = import.meta.glob("../../../docs/*.md", {
  query: "?raw",
  import: "default",
  eager: true,
}) as Record<string, string>;

interface DocEntry {
  id: string;
  filename: string;
  title: string;
  content: string;
}

const PINNED_ORDER = [
  "configuration.md",
  "concept.md",
  "architecture-and-tz.md",
  "continuous-dialogue-architecture.md",
  "tz-phase1.md",
  "phase0-validation.md",
  "station-room-correction-spike.md",
  "e2e-test-plan.md",
];

const TITLE_OVERRIDES: Record<string, string> = {
  "configuration.md": "Конфигурация (engram.yaml)",
};

function extractTitle(content: string, fallback: string): string {
  const m = /^#\s+(.+?)\s*$/m.exec(content);
  return m ? m[1].replace(/`([^`]+)`/g, "$1").trim() : fallback;
}

function buildDocEntries(): DocEntry[] {
  const entries: DocEntry[] = Object.entries(RAW_DOCS).map(([path, content]) => {
    const filename = path.split("/").pop() || path;
    const title = TITLE_OVERRIDES[filename] || extractTitle(content, filename);
    return {
      id: filename,
      filename,
      title,
      content,
    };
  });

  entries.sort((a, b) => {
    const ai = PINNED_ORDER.indexOf(a.filename);
    const bi = PINNED_ORDER.indexOf(b.filename);
    if (ai !== -1 && bi !== -1) return ai - bi;
    if (ai !== -1) return -1;
    if (bi !== -1) return 1;
    return a.title.localeCompare(b.title, "ru");
  });

  return entries;
}

export function filterMarkdownTables(content: string, query: string): {
  filtered: string;
  matchCount: number;
} {
  const needle = query.trim().toLowerCase();
  if (!needle) return { filtered: content, matchCount: 0 };

  const lines = content.replace(/\r\n/g, "\n").split("\n");
  const sections: Array<{ heading: string; body: string[] }> = [];
  let current: { heading: string; body: string[] } = { heading: "", body: [] };
  let inCode = false;

  for (const line of lines) {
    if (line.trim().startsWith("```")) {
      inCode = !inCode;
      current.body.push(line);
      continue;
    }
    if (!inCode && /^#{1,3}\s+/.test(line)) {
      if (current.heading || current.body.length > 0) {
        sections.push(current);
      }
      current = { heading: line, body: [] };
    } else {
      current.body.push(line);
    }
  }
  if (current.heading || current.body.length > 0) {
    sections.push(current);
  }

  let matchCount = 0;
  let h1Heading: string | null = null;
  let h1Body: string[] | null = null;
  const out: string[] = [];

  for (const sec of sections) {
    const isH1 = /^#\s+/.test(sec.heading);
    if (isH1) {
      h1Heading = sec.heading;
      if (sec.heading.toLowerCase().includes(needle)) {
        matchCount++;
      }
      const bodyText = sec.body.join("\n").toLowerCase();
      if (bodyText.includes(needle)) {
        matchCount++;
        h1Body = sec.body;
      }
      continue;
    }

    const headingMatches = sec.heading.toLowerCase().includes(needle);
    if (headingMatches) {
      matchCount++;
      out.push(sec.heading, ...sec.body);
      continue;
    }

    // Filter table rows while preserving headers and matching non-table blocks (callouts, lists, code)
    const keptBody: string[] = [];
    let i = 0;
    let sectionMatched = false;
    while (i < sec.body.length) {
      const line = sec.body[i];

      if (!line.trim()) {
        i++;
        continue;
      }

      // Fenced code block
      if (line.trim().startsWith("```")) {
        const codeBlock: string[] = [line];
        i++;
        while (i < sec.body.length) {
          codeBlock.push(sec.body[i]);
          const isClosing = sec.body[i].trim().startsWith("```");
          i++;
          if (isClosing) break;
        }
        if (codeBlock.join("\n").toLowerCase().includes(needle)) {
          matchCount++;
          sectionMatched = true;
          keptBody.push(...codeBlock, "");
        }
        continue;
      }

      // GFM Table
      if (
        line.includes("|") &&
        i + 1 < sec.body.length &&
        sec.body[i + 1].includes("|") &&
        isTableSeparator(sec.body[i + 1])
      ) {
        const header = line;
        const sep = sec.body[i + 1];
        i += 2;
        const matchingRows: string[] = [];
        while (i < sec.body.length && sec.body[i].trim() && sec.body[i].includes("|")) {
          if (sec.body[i].toLowerCase().includes(needle)) {
            matchingRows.push(sec.body[i]);
            matchCount++;
          }
          i++;
        }
        if (matchingRows.length > 0) {
          sectionMatched = true;
          keptBody.push(header, sep, ...matchingRows, "");
        }
        continue;
      }

      // Non-table block (paragraph, blockquote/callout, list, etc.)
      const blockLines: string[] = [];
      while (
        i < sec.body.length &&
        sec.body[i].trim() &&
        !sec.body[i].trim().startsWith("```") &&
        !(
          sec.body[i].includes("|") &&
          i + 1 < sec.body.length &&
          sec.body[i + 1].includes("|") &&
          isTableSeparator(sec.body[i + 1])
        )
      ) {
        blockLines.push(sec.body[i]);
        i++;
      }
      if (blockLines.join("\n").toLowerCase().includes(needle)) {
        matchCount++;
        sectionMatched = true;
        keptBody.push(...blockLines, "");
      }
    }

    if (sectionMatched) {
      if (sec.heading) out.push(sec.heading);
      out.push(...keptBody);
    } else if (sec.body.join("\n").toLowerCase().includes(needle)) {
      matchCount++;
      if (sec.heading) out.push(sec.heading);
      out.push(...sec.body);
    }
  }

  if (matchCount === 0) {
    return { filtered: "", matchCount: 0 };
  }

  if (h1Heading) {
    out.unshift(h1Heading, ...(h1Body ?? []));
  }

  return { filtered: out.join("\n").trim(), matchCount };
}

export function DocsView() {
  const docs = useMemo(() => buildDocEntries(), []);
  const [selectedId, setSelectedId] = useState<string>(
    () => docs[0]?.id ?? "configuration.md"
  );
  const [query, setQuery] = useState("");

  const activeDoc = useMemo(
    () => docs.find((d) => d.id === selectedId) ?? docs[0],
    [docs, selectedId]
  );

  const { filtered, matchCount } = useMemo(
    () =>
      activeDoc
        ? filterMarkdownTables(activeDoc.content, query)
        : { filtered: "", matchCount: 0 },
    [activeDoc, query]
  );

  const headings = useMemo(
    () =>
      extractMarkdownHeadings(filtered).filter(
        (h) => h.level === 2 || h.level === 3
      ),
    [filtered]
  );

  const handleDocLink = (href: string): boolean => {
    const trimmed = href.trim();
    if (trimmed.startsWith("#")) {
      scrollToHeading(trimmed.slice(1));
      return true;
    }
    if (/^(https?:|mailto:)/i.test(trimmed)) {
      return false;
    }
    const clean = trimmed.split("#")[0].replace(/^\.\//, "");
    const target = clean.split("/").pop();
    if (target && docs.some((d) => d.filename === target)) {
      setSelectedId(target);
      setQuery("");
      return true;
    }
    // Suppress navigation to 404 for relative links not bundled in docs/
    return true;
  };

  const scrollToHeading = (id: string) => {
    const el = document.getElementById(id);
    if (el) {
      el.scrollIntoView({ behavior: "smooth", block: "start" });
    }
  };

  if (!activeDoc) {
    return (
      <Card label="ДОКУМЕНТАЦИЯ" title="Файлы не найдены">
        <div className="text-xs text-[var(--text-3)]">
          В каталоге <code>docs/</code> нет Markdown-файлов.
        </div>
      </Card>
    );
  }

  return (
    <div className="grid grid-cols-1 gap-[var(--page-gap)] lg:grid-cols-[260px_minmax(0,1fr)]">
      {/* Sidebar: docs list & table of contents */}
      <div className="flex flex-col gap-[var(--page-gap)] lg:sticky lg:top-16 lg:self-start">
        <Card
          label="РАЗДЕЛЫ DOCS/"
          title="Документы"
          action={<Badge tone="ink">{docs.length}</Badge>}
        >
          <div className="flex flex-col gap-1">
            {docs.map((doc) => {
              const active = doc.id === activeDoc.id;
              return (
                <button
                  key={doc.id}
                  type="button"
                  onClick={() => {
                    setSelectedId(doc.id);
                    setQuery("");
                  }}
                  className="flex cursor-pointer flex-col items-start rounded-[5px] border px-2.5 py-1.5 text-left transition-colors"
                  style={{
                    background: active ? "var(--surface-paper)" : "transparent",
                    borderColor: active ? "var(--signal-orange)" : "transparent",
                    color: active ? "var(--text-1)" : "var(--text-2)",
                  }}
                >
                  <span className="text-xs leading-snug font-semibold">
                    {doc.title}
                  </span>
                  <span className="font-mono text-[10px] text-[var(--text-3)]">
                    docs/{doc.filename}
                  </span>
                </button>
              );
            })}
          </div>
        </Card>

        {headings.length > 0 && (
          <div className="hidden lg:block">
            <Card label="НАВИГАЦИЯ" title="Содержание">
              <div className="-mx-2 -my-1.5 flex max-h-[50vh] flex-col gap-0.5 overflow-y-auto py-1.5 pl-2 pr-3">
                {headings.map((h) => (
                  <button
                    key={h.id}
                    type="button"
                    onClick={() => scrollToHeading(h.id)}
                    className={`cursor-pointer truncate rounded-[4px] px-2 py-1 text-left text-[11px] transition-colors hover:bg-[var(--platinum-100)] hover:text-[var(--text-1)] ${
                      h.level === 3
                        ? "pl-4 text-[var(--text-3)]"
                        : "font-medium text-[var(--text-2)]"
                    }`}
                  >
                    {h.text}
                  </button>
                ))}
              </div>
            </Card>
          </div>
        )}
      </div>

      {/* Main document viewer */}
      <Card
        label={`docs/${activeDoc.filename}`}
        title={activeDoc.title}
        action={
          query.trim() ? (
            <Badge tone={matchCount > 0 ? "positive" : "accent"}>
              {matchCount > 0 ? `Совпадений: ${matchCount}` : "Ничего не найдено"}
            </Badge>
          ) : undefined
        }
      >
        <div className="flex flex-wrap items-center gap-2">
          <div className="min-w-0 flex-1">
            <Input
              value={query}
              onChange={(val) => setQuery(val)}
              placeholder="Фильтр по документу (например, output_gain, bark, VAD)…"
              aria-label="Поиск по документу"
            />
          </div>
          {query && (
            <button
              type="button"
              onClick={() => setQuery("")}
              className="cursor-pointer rounded-[5px] border border-[var(--border-hair)] px-2.5 py-1.5 text-xs font-medium text-[var(--text-2)] hover:text-[var(--text-1)]"
            >
              Сбросить
            </button>
          )}
        </div>

        <div className="rounded-[6px] border border-[var(--border-hair)] bg-[var(--surface-paper)] p-4 text-[13px] leading-relaxed text-[var(--text-1)] sm:p-5">
          {filtered ? (
            <SimpleMarkdown
              text={filtered}
              variant="paper"
              onDocLink={handleDocLink}
            />
          ) : (
            <div className="text-xs text-[var(--text-3)]">
              По запросу «{query}» ничего не найдено в <code>docs/{activeDoc.filename}</code>.
            </div>
          )}
        </div>
      </Card>
    </div>
  );
}
