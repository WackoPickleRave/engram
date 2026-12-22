// @vitest-environment jsdom
import React from "react";
import { act } from "react";
import { createRoot } from "react-dom/client";
import { describe, expect, it } from "vitest";
import {
  SimpleMarkdown,
  extractMarkdownHeadings,
  isTableSeparator,
} from "@/components/ui/markdown";
import { filterMarkdownTables } from "@/components/DocsView";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

function renderMarkdown(
  text: string,
  props?: { variant?: "screen" | "paper"; onDocLink?: (href: string) => boolean }
) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);

  act(() => {
    root.render(<SimpleMarkdown text={text} {...props} />);
  });

  const cleanup = () => {
    act(() => {
      root.unmount();
    });
    container.remove();
  };

  return { container, cleanup };
}

describe("SimpleMarkdown streaming partial headings", () => {
  it("renders partial headings and trailing lines safely without hanging", () => {
    const cases = [
      "# ",
      "## ",
      "### ",
      "# \ntrailing line",
      "## \nsecond line\n### Real Heading",
      "### \n- item one\n- item two",
    ];

    for (const input of cases) {
      const { container, cleanup } = renderMarkdown(input);
      try {
        expect(container.querySelector(".engram-md")).toBeTruthy();
        expect(container.textContent?.length).toBeGreaterThan(0);
      } finally {
        cleanup();
      }
    }

    const { container, cleanup } = renderMarkdown("## \n### Real Heading");
    try {
      const h3 = container.querySelector("h3");
      expect(h3?.textContent).toBe("Real Heading");
      expect(h3?.id).toBe("real-heading");
    } finally {
      cleanup();
    }
  });
});

describe("SimpleMarkdown inline bold and italic with inline code", () => {
  it("renders bold containing * inside backticks (docs/architecture-and-tz.md:90)", () => {
    const line =
      "2. **Фоновые агентные треды (`worker_*`):** для долгих задач";
    const { container, cleanup } = renderMarkdown(line);
    try {
      const strong = container.querySelector("strong");
      expect(strong).toBeTruthy();
      expect(strong?.textContent).toBe("Фоновые агентные треды (worker_*):");
      const code = strong?.querySelector("code");
      expect(code?.textContent).toBe("worker_*");
    } finally {
      cleanup();
    }
  });

  it("renders bold containing multiple backtick tokens with * (docs/station-room-correction-spike.md:27)", () => {
    const line =
      "- `maind` uses the **`YandexVqeC_SmartEqualizer_*` + `YandexVqeC_EqualizerConfig_*`** API.";
    const { container, cleanup } = renderMarkdown(line);
    try {
      const strong = container.querySelector("strong");
      expect(strong).toBeTruthy();
      const codes = Array.from(strong?.querySelectorAll("code") ?? []).map(
        (el) => el.textContent
      );
      expect(codes).toEqual([
        "YandexVqeC_SmartEqualizer_*",
        "YandexVqeC_EqualizerConfig_*",
      ]);
      expect(strong?.textContent).toBe(
        "YandexVqeC_SmartEqualizer_* + YandexVqeC_EqualizerConfig_*"
      );
    } finally {
      cleanup();
    }
  });

  it("renders italics containing inline code (docs/phase0-validation.md:100)", () => {
    const line =
      "*(Защита от OTA `yandex-noupdate.sh`, SSH и root при этом сохраняются.)*";
    const { container, cleanup } = renderMarkdown(line);
    try {
      const em = container.querySelector("em");
      expect(em).toBeTruthy();
      const code = em?.querySelector("code");
      expect(code?.textContent).toBe("yandex-noupdate.sh");
      expect(em?.textContent).toBe(
        "(Защита от OTA yandex-noupdate.sh, SSH и root при этом сохраняются.)"
      );
    } finally {
      cleanup();
    }
  });
});

describe("SimpleMarkdown URL safety", () => {
  it("blocks unsafe protocols and protocol-relative URLs while allowing safe links", () => {
    const md = [
      "[xss](javascript:alert(1))",
      "[proto-rel](//evil.example/path)",
      "[data-uri](data:text/html,foo)",
      "[ext-https](https://example.com)",
      "[ext-http](http://example.com/page)",
      "[local](/local)",
      "[anchor](#anchor)",
      "[mail](mailto:test@example.com)",
    ].join("\n\n");

    const { container, cleanup } = renderMarkdown(md);
    try {
      const links = Array.from(container.querySelectorAll("a"));
      const byText = new Map(links.map((a) => [a.textContent, a]));

      expect(byText.has("xss")).toBe(false);
      expect(byText.has("proto-rel")).toBe(false);
      expect(byText.has("data-uri")).toBe(false);
      expect(container.textContent).toContain("[xss](javascript:alert(1))");
      expect(container.textContent).toContain("[proto-rel](//evil.example/path)");
      expect(container.textContent).toContain("[data-uri](data:text/html,foo)");

      const extHttps = byText.get("ext-https");
      expect(extHttps?.getAttribute("href")).toBe("https://example.com");
      expect(extHttps?.getAttribute("target")).toBe("_blank");
      expect(extHttps?.getAttribute("rel")).toBe("noreferrer");

      const extHttp = byText.get("ext-http");
      expect(extHttp?.getAttribute("href")).toBe("http://example.com/page");
      expect(extHttp?.getAttribute("target")).toBe("_blank");
      expect(extHttp?.getAttribute("rel")).toBe("noreferrer");

      const local = byText.get("local");
      expect(local?.getAttribute("href")).toBe("/local");
      expect(local?.getAttribute("target")).toBeNull();
      expect(local?.getAttribute("rel")).toBeNull();

      const anchor = byText.get("anchor");
      expect(anchor?.getAttribute("href")).toBe("#anchor");
      expect(anchor?.getAttribute("target")).toBeNull();
      expect(anchor?.getAttribute("rel")).toBeNull();

      const mail = byText.get("mail");
      expect(mail?.getAttribute("href")).toBe("mailto:test@example.com");
      expect(mail?.getAttribute("target")).toBeNull();
      expect(mail?.getAttribute("rel")).toBeNull();
    } finally {
      cleanup();
    }
  });
});

describe("Heading ID parity", () => {
  it("matches extractMarkdownHeadings IDs with rendered h1..h4 elements including duplicates", () => {
    const md = [
      "# Overview",
      "## Setup",
      "```md",
      "## Ignored Inside Fence",
      "```",
      "### Setup",
      "#### `Config` & **Options**",
      "## Setup",
      "### Кириллица и цифры 42",
    ].join("\n");

    const extracted = extractMarkdownHeadings(md);
    expect(extracted.map((h) => ({ level: h.level, id: h.id }))).toEqual([
      { level: 1, id: "overview" },
      { level: 2, id: "setup" },
      { level: 3, id: "setup-1" },
      { level: 4, id: "config-options" },
      { level: 2, id: "setup-2" },
      { level: 3, id: "кириллица-и-цифры-42" },
    ]);

    const { container, cleanup } = renderMarkdown(md);
    try {
      const rendered = Array.from(
        container.querySelectorAll("h1, h2, h3, h4")
      ).map((el) => ({
        level: Number(el.tagName.slice(1)),
        id: el.id,
      }));
      expect(rendered).toEqual(
        extracted.map((h) => ({ level: h.level, id: h.id }))
      );
    } finally {
      cleanup();
    }
  });
});

describe("GFM tables and separator detection", () => {
  it("keeps escaped pipes inside a single cell and applies alignment styles", () => {
    const md = [
      "| Key | Mode | Count | Default |",
      "| :--- | :---: | ---: | --- |",
      "| `a \\| b` | center | 42 | plain |",
    ].join("\n");

    const { container, cleanup } = renderMarkdown(md);
    try {
      const ths = Array.from(
        container.querySelectorAll<HTMLTableCellElement>("thead th")
      );
      expect(ths).toHaveLength(4);
      expect(ths.map((th) => th.style.textAlign)).toEqual([
        "left",
        "center",
        "right",
        "",
      ]);

      const tds = Array.from(
        container.querySelectorAll<HTMLTableCellElement>("tbody td")
      );
      expect(tds).toHaveLength(4);
      expect(tds[0].textContent).toBe("a | b");
      expect(tds[0].querySelector("code")?.textContent).toBe("a | b");
      expect(tds.map((td) => td.style.textAlign)).toEqual([
        "left",
        "center",
        "right",
        "",
      ]);
    } finally {
      cleanup();
    }
  });

  it("validates table separator lines and rejects non-separator pipe lines", () => {
    expect(isTableSeparator("| --- | :---: | ---: | :--- |")).toBe(true);
    expect(isTableSeparator("--- | --")).toBe(true);
    expect(isTableSeparator("--flag | grep")).toBe(false);
    expect(isTableSeparator("echo a | grep a")).toBe(false);
    expect(isTableSeparator("| - | - |")).toBe(false);
    expect(isTableSeparator("plain text")).toBe(false);
  });
});

describe("filterMarkdownTables", () => {
  const sampleDoc = [
    "# ENGRAM Configuration Guide",
    "",
    "Intro paragraph mentioning watchdog telemetry.",
    "",
    "## Audio Pipeline",
    "",
    "| Parameter | Default | Notes |",
    "| --- | --- | --- |",
    "| `output_gain` | `0.8` | Output volume scaling |",
    "| `sample_rate` | `16000` | Input mic rate |",
    "",
    "> Tip: tune `output_gain` carefully to avoid clipping.",
    "",
    "## Shell Diagnostics",
    "",
    "```sh",
    "echo a | grep a",
    "--flag | grep b",
    "```",
    "",
    "## Network Isolation",
    "",
    "Blocks WAN access for the station.",
    "",
    "| Rule | Target |",
    "| --- | --- |",
    "| `wan_block` | `REJECT` |",
  ].join("\n");

  it("returns empty filtered text and 0 matches for a zero-match query", () => {
    expect(filterMarkdownTables(sampleDoc, "nonexistent_token_xyz")).toEqual({
      filtered: "",
      matchCount: 0,
    });
  });

  it("increments matchCount > 0 and keeps H1 when matching only H1 or intro text", () => {
    const h1Only = filterMarkdownTables(sampleDoc, "Configuration Guide");
    expect(h1Only.matchCount).toBeGreaterThan(0);
    expect(h1Only.filtered).toContain("# ENGRAM Configuration Guide");

    const introOnly = filterMarkdownTables(sampleDoc, "watchdog telemetry");
    expect(introOnly.matchCount).toBeGreaterThan(0);
    expect(introOnly.filtered).toContain("# ENGRAM Configuration Guide");
    expect(introOnly.filtered).toContain("watchdog telemetry");
  });

  it("keeps table header, matching row, and matching callout in the same section", () => {
    const res = filterMarkdownTables(sampleDoc, "output_gain");
    expect(res.matchCount).toBe(2);
    expect(res.filtered).toContain("## Audio Pipeline");
    expect(res.filtered).toContain("| Parameter | Default | Notes |");
    expect(res.filtered).toContain("| `output_gain` | `0.8` | Output volume scaling |");
    expect(res.filtered).not.toContain("sample_rate");
    expect(res.filtered).toContain(
      "> Tip: tune `output_gain` carefully to avoid clipping."
    );
  });

  it("does not misparse piped lines inside a fenced code block as a GFM table", () => {
    const res = filterMarkdownTables(sampleDoc, "grep");
    expect(res.matchCount).toBeGreaterThan(0);
    expect(res.filtered).toContain("```sh\necho a | grep a\n--flag | grep b\n```");

    const { container, cleanup } = renderMarkdown(res.filtered);
    try {
      expect(container.querySelectorAll("table")).toHaveLength(0);
      const code = container.querySelector("pre code");
      expect(code?.textContent).toBe("echo a | grep a\n--flag | grep b");
    } finally {
      cleanup();
    }
  });

  it("keeps the full section when the query matches a section heading", () => {
    const res = filterMarkdownTables(sampleDoc, "Network Isolation");
    expect(res.matchCount).toBeGreaterThan(0);
    expect(res.filtered).toContain("## Network Isolation");
    expect(res.filtered).toContain("Blocks WAN access for the station.");
    expect(res.filtered).toContain("| `wan_block` | `REJECT` |");
  });
});
