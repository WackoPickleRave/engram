// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { TASKS_PAGE_SIZE, TasksView } from "@/components/TasksView";
import type { BackgroundTask } from "@/types/engram";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

const roots: Array<{ root: ReturnType<typeof createRoot>; el: HTMLElement }> = [];
const originalFetch = globalThis.fetch;

function mount(node: React.ReactElement): HTMLElement {
  const el = document.createElement("div");
  document.body.appendChild(el);
  const root = createRoot(el);
  act(() => {
    root.render(node);
  });
  roots.push({ root, el });
  return el;
}

function makeTask(idx: number, overrides: Partial<BackgroundTask> = {}): BackgroundTask {
  return {
    task_id: `task_${idx}`,
    title: `Задача ${idx}`,
    status: "completed",
    created_at: new Date(Date.now() - idx * 60_000).toISOString(),
    updated_at: new Date(Date.now() - idx * 30_000).toISOString(),
    summary: `Сводка задачи ${idx}`,
    ...overrides,
  };
}

afterEach(() => {
  for (const item of roots.splice(0)) {
    act(() => {
      item.root.unmount();
    });
    item.el.remove();
  }
  globalThis.fetch = originalFetch;
  vi.restoreAllMocks();
});

describe("TasksView collapsed rows, shell commands, and pagination", () => {
  it("renders tasks collapsed by default, toggles on header click, and keeps cancel independent", () => {
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(false);
    const task = makeTask(1, {
      status: "running",
      summary: "Секретная сводка внутри",
      output_tail: "TAIL_OUTPUT_LINE",
      error: "ERR_DETAIL_TEXT",
      steps: [
        {
          id: "sh-1",
          kind: "command",
          label: "shell",
          command: "echo line1\necho line2 --verbose",
          result_preview: "line1\nline2",
          exit_code: 0,
          status: "completed",
          duration_ms: 42,
        },
        {
          id: "sh-2",
          kind: "command",
          label: "shell",
          command: "curl -sf http://127.0.0.1:18098/healthz",
          error: "Connection refused",
          exit_code: 7,
          status: "failed",
          duration_ms: 15,
        },
      ],
    });

    const el = mount(
      <TasksView
        tasks={[task]}
        t3Watches={[]}
        isDemoActive={true}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    const taskToggle = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Задача 1")
    );
    expect(taskToggle).toBeTruthy();
    expect(taskToggle!.getAttribute("aria-expanded")).toBe("false");
    expect(el.textContent).not.toContain("Секретная сводка внутри");
    expect(el.textContent).not.toContain("TAIL_OUTPUT_LINE");
    expect(el.textContent).not.toContain("ERR_DETAIL_TEXT");

    // Clicking active cancel button must NOT toggle task expansion
    const cancelBtn = el.querySelector('button[aria-label="Отменить задачу"]') as HTMLButtonElement | null;
    expect(cancelBtn).toBeTruthy();
    act(() => {
      cancelBtn!.click();
    });
    expect(taskToggle!.getAttribute("aria-expanded")).toBe("false");
    expect(confirmSpy).not.toHaveBeenCalled(); // disabled in demo mode

    // Expand task -> details appear, shell calls are still collapsed by default
    act(() => {
      taskToggle!.click();
    });
    expect(taskToggle!.getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).toContain("Секретная сводка внутри");
    expect(el.textContent).toContain("TAIL_OUTPUT_LINE");
    expect(el.textContent).toContain("ERR_DETAIL_TEXT");

    const shellBtn1 = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("$ echo line1")
    );
    expect(shellBtn1).toBeTruthy();
    expect(shellBtn1!.getAttribute("aria-expanded")).toBe("false");
    expect(el.textContent).not.toContain("echo line2 --verbose");
    expect(el.textContent).not.toContain("line1\nline2");

    // Expand first shell command -> full command and output visible
    act(() => {
      shellBtn1!.click();
    });
    expect(shellBtn1!.getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).toContain("echo line2 --verbose");
    expect(el.textContent).toContain("line1\nline2");

    // Second failed shell command remains collapsed until clicked
    const shellBtn2 = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("$ curl -sf http://127.0.0.1:18098/healthz")
    );
    expect(shellBtn2).toBeTruthy();
    expect(shellBtn2!.getAttribute("aria-expanded")).toBe("false");
    expect(shellBtn2!.textContent).toContain("exit 7");
    expect(el.textContent).not.toContain("Connection refused");

    act(() => {
      shellBtn2!.click();
    });
    expect(shellBtn2!.getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).toContain("Connection refused");
  });

  it("paginates tasks via /api/tasks limit/offset in live mode", async () => {
    const allTasks = Array.from({ length: TASKS_PAGE_SIZE + 3 }, (_, i) =>
      makeTask(i + 1)
    );
    const fetchedUrls: string[] = [];

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchedUrls.push(url);
      const parsed = new URL(url, "http://localhost");
      const limit = Number(parsed.searchParams.get("limit") || TASKS_PAGE_SIZE);
      const offset = Number(parsed.searchParams.get("offset") || 0);
      const slice = allTasks.slice(offset, offset + limit);
      return new Response(
        JSON.stringify({
          ok: true,
          tasks: slice,
          total: allTasks.length,
          limit,
          offset,
          has_more: offset + slice.length < allTasks.length,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={allTasks.slice(0, 5)}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(fetchedUrls[0]).toContain(`/api/tasks?include_completed=1&limit=${TASKS_PAGE_SIZE}&offset=0`);
    expect(el.textContent).toContain(`Задачи (${TASKS_PAGE_SIZE + 3})`);
    expect(el.textContent).toContain("Задача 1");
    expect(el.textContent).not.toContain(`Задача ${TASKS_PAGE_SIZE + 1}`);
    expect(el.textContent).toContain("Стр. 1 из 2");

    const nextBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Вперёд")
    ) as HTMLButtonElement | undefined;
    expect(nextBtn).toBeTruthy();
    expect(nextBtn!.disabled).toBe(false);

    await act(async () => {
      nextBtn!.click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(fetchedUrls[fetchedUrls.length - 1]).toContain(
      `/api/tasks?include_completed=1&limit=${TASKS_PAGE_SIZE}&offset=${TASKS_PAGE_SIZE}`
    );
    expect(el.textContent).toContain(`Задача ${TASKS_PAGE_SIZE + 1}`);
    expect(el.textContent).toContain("Стр. 2 из 2");
    expect(nextBtn!.disabled).toBe(true);
  });

  it("paginates tasks client-side in demo mode", () => {
    const demoTasks = Array.from({ length: TASKS_PAGE_SIZE + 2 }, (_, i) =>
      makeTask(i + 1)
    );
    const el = mount(
      <TasksView
        tasks={demoTasks}
        t3Watches={[]}
        isDemoActive={true}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    expect(el.textContent).toContain(`Задачи (${TASKS_PAGE_SIZE + 2})`);
    expect(el.textContent).toContain("Задача 1");
    expect(el.textContent).not.toContain(`Задача ${TASKS_PAGE_SIZE + 1}`);

    const nextBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Вперёд")
    ) as HTMLButtonElement | undefined;
    expect(nextBtn).toBeTruthy();
    act(() => {
      nextBtn!.click();
    });

    expect(el.textContent).toContain(`Задача ${TASKS_PAGE_SIZE + 1}`);
    expect(el.textContent).toContain(`Задача ${TASKS_PAGE_SIZE + 2}`);
    expect(el.textContent).not.toContain("ID: task_1 ·");
  });

  it("ignores stale out-of-order page responses during rapid page switching", async () => {
    const allTasks = Array.from({ length: TASKS_PAGE_SIZE * 3 }, (_, i) =>
      makeTask(i + 1)
    );
    const pending: Array<{
      offset: number;
      resolve: (resp: Response) => void;
    }> = [];

    const makePageResponse = (offset: number) =>
      new Response(
        JSON.stringify({
          ok: true,
          tasks: allTasks.slice(offset, offset + TASKS_PAGE_SIZE),
          total: allTasks.length,
          limit: TASKS_PAGE_SIZE,
          offset,
          has_more: offset + TASKS_PAGE_SIZE < allTasks.length,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );

    globalThis.fetch = vi.fn((input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      const parsed = new URL(url, "http://localhost");
      const offset = Number(parsed.searchParams.get("offset") || 0);
      return new Promise<Response>((resolve) => {
        pending.push({ offset, resolve });
      });
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    // Resolve initial page 1 fetch
    expect(pending).toHaveLength(1);
    expect(pending[0].offset).toBe(0);
    await act(async () => {
      pending.shift()!.resolve(makePageResponse(0));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(el.textContent).toContain("Стр. 1 из 3");
    expect(el.textContent).toContain("Задача 1");

    // Advance to page 2 (in-flight), wait for it so buttons re-enable, then go to page 3 and simulate slow response
    const nextBtn = () =>
      Array.from(el.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Вперёд")
      ) as HTMLButtonElement;
    const prevBtn = () =>
      Array.from(el.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Назад")
      ) as HTMLButtonElement;

    act(() => {
      nextBtn().click();
    });
    expect(pending).toHaveLength(1);
    expect(pending[0].offset).toBe(TASKS_PAGE_SIZE);
    const slowPage2 = pending.shift()!;

    // Trigger a live task status change while page 2 is still in flight -> starts a newer page 2 fetch
    // or switch to demo and back? Better: resolve page 2, go to page 3, then test out-of-order with liveListKey refresh.
    await act(async () => {
      slowPage2.resolve(makePageResponse(TASKS_PAGE_SIZE));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(el.textContent).toContain("Стр. 2 из 3");

    // Now trigger page 1 fetch (req A), and while it is in-flight, update live tasks prop to trigger a newer page 1 fetch (req B)
    act(() => {
      prevBtn().click();
    });
    expect(pending).toHaveLength(1);
    const staleReq = pending.shift()!;
    expect(staleReq.offset).toBe(0);

    // Re-render with a new live task status -> launches req B (offset=0, newer total/tasks)
    const rootEntry = roots[roots.length - 1];
    act(() => {
      rootEntry.root.render(
        <TasksView
          tasks={[makeTask(999, { status: "running", title: "Свежая задача" })]}
          t3Watches={[]}
          isDemoActive={false}
          onUnauthorized={vi.fn()}
          onRefresh={vi.fn()}
        />
      );
    });
    expect(pending).toHaveLength(1);
    const freshReq = pending.shift()!;

    // Resolve freshReq FIRST with updated data, then staleReq with old data
    await act(async () => {
      freshReq.resolve(
        new Response(
          JSON.stringify({
            ok: true,
            tasks: [makeTask(999, { status: "running", title: "Свежая задача" })],
            total: 1,
            limit: TASKS_PAGE_SIZE,
            offset: 0,
            has_more: false,
          }),
          { status: 200, headers: { "Content-Type": "application/json" } }
        )
      );
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(el.textContent).toContain("Свежая задача");

    await act(async () => {
      staleReq.resolve(makePageResponse(TASKS_PAGE_SIZE));
      await Promise.resolve();
      await Promise.resolve();
    });
    // Stale response must NOT overwrite the fresher page
    expect(el.textContent).toContain("Свежая задача");
    expect(el.textContent).not.toContain(`Задача ${TASKS_PAGE_SIZE + 1}`);
  });

  it("clamps back to page 1 when total shrinks and resets to page 1 after spawning from page 2", async () => {
    let totalTasks = TASKS_PAGE_SIZE + 3;
    const fetchedUrls: string[] = [];
    const onRefresh = vi.fn();

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      fetchedUrls.push(`${init?.method || "GET"} ${url}`);
      if (url.includes("/api/tasks/spawn")) {
        totalTasks = TASKS_PAGE_SIZE + 4;
        return new Response(
          JSON.stringify({ ok: true, task_id: "task_spawned" }),
          { status: 200, headers: { "Content-Type": "application/json" } }
        );
      }
      const parsed = new URL(url, "http://localhost");
      const limit = Number(parsed.searchParams.get("limit") || TASKS_PAGE_SIZE);
      const offset = Number(parsed.searchParams.get("offset") || 0);
      const all = Array.from({ length: totalTasks }, (_, i) => makeTask(i + 1));
      const slice = all.slice(offset, offset + limit);
      return new Response(
        JSON.stringify({
          ok: true,
          tasks: slice,
          total: totalTasks,
          limit,
          offset,
          has_more: offset + slice.length < totalTasks,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={onRefresh}
      />
    );
    const rootEntry = roots[roots.length - 1];

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(el.textContent).toContain("Стр. 1 из 2");

    // Navigate to page 2
    const nextBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Вперёд")
    ) as HTMLButtonElement;
    await act(async () => {
      nextBtn.click();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(el.textContent).toContain("Стр. 2 из 2");

    // Spawn a new task while on page 2 -> must reset to page 1 and fetch offset=0
    const titleInput = el.querySelector('input[required]') as HTMLInputElement;
    const promptArea = el.querySelector('textarea[required]') as HTMLTextAreaElement;
    const form = el.querySelector("form") as HTMLFormElement;
    expect(titleInput).toBeTruthy();
    expect(promptArea).toBeTruthy();

    const setNativeValue = (
      element: HTMLInputElement | HTMLTextAreaElement,
      value: string
    ) => {
      const proto = Object.getPrototypeOf(element);
      const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
      setter?.call(element, value);
      element.dispatchEvent(new Event("input", { bubbles: true }));
    };

    await act(async () => {
      setNativeValue(titleInput, "Новая задача");
      setNativeValue(promptArea, "Проверь статус");
    });
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(onRefresh).toHaveBeenCalled();
    expect(el.textContent).toContain("Стр. 1 из 2");
    expect(fetchedUrls[fetchedUrls.length - 1]).toContain("offset=0");

    // Go back to page 2, then shrink totalTasks to 4 and trigger liveListKey change -> must clamp to page 1
    const nextBtn2 = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Вперёд")
    ) as HTMLButtonElement;
    await act(async () => {
      nextBtn2.click();
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(el.textContent).toContain("Стр. 2 из 2");

    totalTasks = 4;
    await act(async () => {
      rootEntry.root.render(
        <TasksView
          tasks={[makeTask(1, { status: "completed" })]}
          t3Watches={[]}
          isDemoActive={false}
          onUnauthorized={vi.fn()}
          onRefresh={onRefresh}
        />
      );
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(el.textContent).toContain("Задачи (4)");
    expect(el.textContent).toContain("Задача 1");
    expect(el.querySelector('nav[aria-label="Пагинация задач"]')).toBeNull();
  });

  it("extracts commands from legacy shell steps (args_json/detail) and keeps non-shell MCP steps plain", () => {
    const task = makeTask(1, {
      steps: [
        {
          id: "legacy-obj",
          kind: "tool",
          label: "bash",
          args_json: JSON.stringify({ cmd: ["git", "log", "-1"] }),
          status: "completed",
        },
        {
          id: "legacy-detail",
          kind: "tool",
          label: "agent-browser: open example.com",
          detail: "agent-browser open https://example.com",
          status: "completed",
        },
        {
          id: "mcp-1",
          kind: "tool",
          label: "engram-memory_search",
          detail: "query=weather",
          status: "completed",
          duration_ms: 18,
        },
      ],
    });

    const el = mount(
      <TasksView
        tasks={[task]}
        t3Watches={[]}
        isDemoActive={true}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    const taskToggle = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Задача 1")
    )!;
    act(() => {
      taskToggle.click();
    });

    const legacyCmdBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("$ git log -1")
    );
    expect(legacyCmdBtn).toBeTruthy();
    expect(legacyCmdBtn!.getAttribute("aria-expanded")).toBe("false");

    const browserBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("$ agent-browser open https://example.com")
    );
    expect(browserBtn).toBeTruthy();
    expect(browserBtn!.getAttribute("aria-expanded")).toBe("false");

    // Non-shell MCP tool step renders as plain list item, not a collapsible command button
    expect(el.textContent).toContain("engram-memory_search");
    expect(el.textContent).toContain("query=weather");
    const mcpBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("engram-memory_search")
    );
    expect(mcpBtn).toBeUndefined();
  });

  it("clears loading state and displays error banner when /api/tasks rejects on network failure", async () => {
    globalThis.fetch = vi.fn(async () => {
      throw new TypeError("Failed to fetch");
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(el.textContent).not.toContain("Загрузка задач…");
    expect(el.textContent).toContain("Не удалось загрузить задачи: Failed to fetch");
  });

  it("shows error banner on page-2 HTTP 500 without mislabeling page-1 rows as page 2", async () => {
    const allTasks = Array.from({ length: TASKS_PAGE_SIZE + 3 }, (_, i) =>
      makeTask(i + 1)
    );
    let failPage2 = true;

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      const parsed = new URL(url, "http://localhost");
      const offset = Number(parsed.searchParams.get("offset") || 0);
      if (offset > 0 && failPage2) {
        return new Response("Internal Server Error", { status: 500 });
      }
      const slice = allTasks.slice(offset, offset + TASKS_PAGE_SIZE);
      return new Response(
        JSON.stringify({
          ok: true,
          tasks: slice,
          total: allTasks.length,
          limit: TASKS_PAGE_SIZE,
          offset,
          has_more: offset + slice.length < allTasks.length,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(el.textContent).toContain("Стр. 1 из 2");
    expect(el.textContent).toContain("Задача 1");

    const nextBtn = () =>
      Array.from(el.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Вперёд")
      ) as HTMLButtonElement;

    await act(async () => {
      nextBtn().click();
      await Promise.resolve();
      await Promise.resolve();
    });

    // Error banner must be visible even with non-empty page-1 rows, and footer must still say page 1.
    expect(el.textContent).toContain("Не удалось загрузить задачи: HTTP 500");
    expect(el.textContent).toContain("Задача 1");
    expect(el.textContent).toContain("Стр. 1 из 2");
    expect(el.textContent).not.toContain("Стр. 2 из 2");
    expect(nextBtn().disabled).toBe(false);

    // Retrying "Вперёд" after recovery loads page 2 cleanly and clears the banner.
    failPage2 = false;
    await act(async () => {
      nextBtn().click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(el.textContent).not.toContain("Не удалось загрузить задачи");
    expect(el.textContent).toContain("Стр. 2 из 2");
    expect(el.textContent).toContain(`Задача ${TASKS_PAGE_SIZE + 1}`);
  });

  it("surfaces cancel failure visibly on a collapsed active task", async () => {
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const activeTask = makeTask(1, { status: "running", title: "Активная задача" });

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.includes("/cancel")) {
        return new Response(
          JSON.stringify({ ok: false, error: "worker busy" }),
          { status: 500, headers: { "Content-Type": "application/json" } }
        );
      }
      return new Response(
        JSON.stringify({
          ok: true,
          tasks: [activeTask],
          total: 1,
          limit: TASKS_PAGE_SIZE,
          offset: 0,
          has_more: false,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[activeTask]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    // Task row is collapsed by default
    const taskToggle = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Активная задача")
    )!;
    expect(taskToggle.getAttribute("aria-expanded")).toBe("false");

    const cancelBtn = el.querySelector(
      'button[aria-label="Отменить задачу"]'
    ) as HTMLButtonElement;
    await act(async () => {
      cancelBtn.click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(taskToggle.getAttribute("aria-expanded")).toBe("false");
    expect(el.textContent).toContain("worker busy");
  });

  it("does not regress a fresher fetched task with a stale active live prop", async () => {
    const staleLive = makeTask(1, {
      status: "running",
      title: "Старая версия",
      updated_at: "2026-04-01T10:00:00.000Z",
    });
    const fresherFetched = makeTask(1, {
      status: "completed",
      title: "Завершённая задача",
      updated_at: "2026-04-01T10:05:00.000Z",
    });

    globalThis.fetch = vi.fn(async () => {
      return new Response(
        JSON.stringify({
          ok: true,
          tasks: [fresherFetched],
          total: 1,
          limit: TASKS_PAGE_SIZE,
          offset: 0,
          has_more: false,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[staleLive]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(el.textContent).toContain("Завершённая задача");
    expect(el.textContent).toContain("completed");
    expect(el.textContent).not.toContain("Старая версия");
  });

  it("does not overwrite a valid fetched task with a malformed live.updated_at", async () => {
    const malformedLive = makeTask(1, {
      status: "running",
      title: "Битая метка времени",
      updated_at: "not-a-timestamp",
    });
    const validFetched = makeTask(1, {
      status: "completed",
      title: "Валидная задача",
      updated_at: "2026-04-01T10:05:00.000Z",
    });

    globalThis.fetch = vi.fn(async () => {
      return new Response(
        JSON.stringify({
          ok: true,
          tasks: [validFetched],
          total: 1,
          limit: TASKS_PAGE_SIZE,
          offset: 0,
          has_more: false,
        }),
        { status: 200, headers: { "Content-Type": "application/json" } }
      );
    }) as typeof fetch;

    const el = mount(
      <TasksView
        tasks={[malformedLive]}
        t3Watches={[]}
        isDemoActive={false}
        onUnauthorized={vi.fn()}
        onRefresh={vi.fn()}
      />
    );

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(el.textContent).toContain("Валидная задача");
    expect(el.textContent).toContain("completed");
    expect(el.textContent).not.toContain("Битая метка времени");
  });
});
