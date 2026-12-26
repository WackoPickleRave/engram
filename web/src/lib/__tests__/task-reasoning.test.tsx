// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  BackgroundTasksPanel,
  isBackgroundPanelTask,
} from "@/components/BackgroundTasksPanel";
import { ConsoleView } from "@/components/ConsoleView";
import type { BackgroundTask, TranscriptEntry } from "@/types/engram";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

const roots: Array<{ root: ReturnType<typeof createRoot>; el: HTMLElement }> = [];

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

afterEach(() => {
  for (const item of roots.splice(0)) {
    act(() => {
      item.root.unmount();
    });
    item.el.remove();
  }
});

describe("Worker reasoning collapsible UI", () => {
  it("renders Обдумывание closed by default in BackgroundTasksPanel and expands on click", () => {
    const tasks: BackgroundTask[] = [
      {
        task_id: "worker_abc12345",
        title: "Аудит конфига",
        status: "running",
        created_at: new Date().toISOString(),
        reasoning_preview: "Шаг 1: проверяю engram.yaml\n\nШаг 2: сверяю порты",
      },
    ];

    const el = mount(
      <BackgroundTasksPanel
        tasks={tasks}
        t3Watches={[]}
        approvals={[]}
        isDemoActive={false}
        highlightedTaskId="worker_abc12345"
        onResolveApproval={vi.fn()}
        onCancelTask={vi.fn()}
        onOpenHistory={vi.fn()}
      />
    );

    const detailsBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Детали")
    );
    expect(detailsBtn).toBeTruthy();
    act(() => {
      detailsBtn!.click();
    });

    const reasoningBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Обдумывание")
    );
    expect(reasoningBtn).toBeTruthy();
    expect(reasoningBtn!.getAttribute("aria-expanded")).toBe("false");
    expect(el.textContent).not.toContain("Шаг 1: проверяю engram.yaml");

    act(() => {
      reasoningBtn!.click();
    });
    expect(reasoningBtn!.getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).toContain("Шаг 1: проверяю engram.yaml");
    expect(el.textContent).toContain("Шаг 2: сверяю порты");
  });

  it("renders Обдумывание closed by default on task_event in ConsoleView and expands on click", () => {
    const transcript: TranscriptEntry[] = [
      {
        id: "msg-task-1",
        seq: 42,
        role: "system",
        kind: "task_event",
        text: "Фоновая задача завершена: Аудит — Найдено 2 проблемы.",
        timestamp: new Date().toISOString(),
        reasoning_summary: "Проанализировал логи и нашёл утечку сокетов.",
        task_ref: {
          task_id: "worker_abc12345",
          status: "completed",
          title: "Аудит",
        },
      },
    ];

    const el = mount(
      <ConsoleView
        statusSnap={null}
        ledPanel={null}
        ledCmdStatus=""
        transcript={transcript}
        activeTurn={null}
        approvals={[]}
        approvalsInFlight={{}}
        approvalFeedback={{}}
        userInputs={[]}
        userInputsInFlight={{}}
        chatSending={false}
        chatError=""
        tasks={[]}
        t3Watches={[]}
        media={null}
        isDemoActive={true}
        rendererRef={{ current: null }}
        onSendLedPatch={vi.fn()}
        onOpenTasks={vi.fn()}
        onOpenAccount={vi.fn()}
        onSendMedia={vi.fn()}
        onResolveApproval={vi.fn()}
        onSendChatMessage={vi.fn(async () => true)}
        onRespondUserInput={vi.fn(async () => true)}
        onCancelTask={vi.fn()}
      />
    );

    const reasoningBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Обдумывание")
    );
    expect(reasoningBtn).toBeTruthy();
    expect(reasoningBtn!.getAttribute("aria-expanded")).toBe("false");
    expect(el.textContent).not.toContain("Проанализировал логи и нашёл утечку сокетов.");

    act(() => {
      reasoningBtn!.click();
    });
    expect(reasoningBtn!.getAttribute("aria-expanded")).toBe("true");
    expect(el.textContent).toContain("Проанализировал логи и нашёл утечку сокетов.");
  });

  it("renders inline worker progress pill while running and removes it once narrated assistant reply lands", () => {
    const runningTasks: BackgroundTask[] = [
      {
        task_id: "worker_nyt_1",
        title: "Сводка новостей NYT",
        status: "running",
        current_step: "MCP: browser/open",
        elapsed_sec: 12,
        created_at: new Date(Date.now() - 12_000).toISOString(),
      },
    ];

    const baseProps = {
      statusSnap: null,
      ledPanel: null,
      ledCmdStatus: "",
      activeTurn: null,
      approvals: [],
      approvalsInFlight: {},
      approvalFeedback: {},
      userInputs: [],
      userInputsInFlight: {},
      chatSending: false,
      chatError: "",
      t3Watches: [],
      media: null,
      isDemoActive: false,
      rendererRef: { current: null },
      onSendLedPatch: vi.fn(),
      onOpenTasks: vi.fn(),
      onOpenAccount: vi.fn(),
      onSendMedia: vi.fn(),
      onResolveApproval: vi.fn(),
      onSendChatMessage: vi.fn(async () => true),
      onRespondUserInput: vi.fn(async () => true),
      onCancelTask: vi.fn(),
    };

    const el = mount(
      <ConsoleView {...baseProps} transcript={[]} tasks={runningTasks} />
    );

    const pill = el.querySelector('[data-testid="inline-worker-pill"]');
    expect(pill).toBeTruthy();
    expect(pill!.textContent).toContain("Сводка новостей NYT");
    expect(pill!.textContent).toContain("MCP: browser/open");

    // Re-render once worker completes and narrated assistant bubble arrives with worker steps + reasoning
    const completedTasks: BackgroundTask[] = [
      { ...runningTasks[0], status: "completed", current_step: undefined },
    ];
    const narratedTranscript: TranscriptEntry[] = [
      {
        id: "msg-narr-1",
        seq: 50,
        role: "assistant",
        text: "В New York Times сегодня три главные новости.",
        timestamp: new Date().toISOString(),
        latency_ms: 14200,
        reasoning_summary: "Проверил главную страницу NYT и выделил 3 заголовка.",
        thinking: [
          {
            id: "step-1",
            kind: "tool",
            label: "agent-browser open nytimes.com",
            status: "completed",
            duration_ms: 2100,
          },
        ],
      },
    ];

    const latestRoot = roots[roots.length - 1]!.root;
    act(() => {
      latestRoot.render(
        <ConsoleView
          {...baseProps}
          transcript={narratedTranscript}
          tasks={completedTasks}
        />
      );
    });

    expect(el.querySelector('[data-testid="inline-worker-pill"]')).toBeNull();
    expect(el.textContent).toContain("В New York Times сегодня три главные новости.");
    const thinkBtn = Array.from(el.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("Думал · 1 шаг")
    );
    expect(thinkBtn).toBeTruthy();
    act(() => {
      thinkBtn!.click();
    });
    expect(el.textContent).toContain("agent-browser open nytimes.com");
    expect(el.textContent).toContain("Проверил главную страницу NYT и выделил 3 заголовка.");
  });

  it("includes running assistant_work in BackgroundTasksPanel with Активная работа label and expands live steps in ConsoleView", () => {
    const tasks: BackgroundTask[] = [
      {
        task_id: "worker_cat_1",
        title: "Открыть картинку кота",
        status: "running",
        kind: "assistant_work",
        current_step: "agent-browser open cataas.com/cat",
        created_at: new Date(Date.now() - 4_000).toISOString(),
        steps: [
          {
            id: "s-1",
            kind: "tool",
            label: "agent-browser open https://cataas.com/cat",
            status: "completed",
            duration_ms: 480,
          },
          {
            id: "s-2",
            kind: "tool",
            label: "agent-browser tab list",
            status: "running",
          },
        ],
        reasoning_preview: "Открыл вкладку, проверяю размеры через tab list.",
        output_tail: "t1: cat (960x1280) https://cataas.com/cat",
      },
      {
        task_id: "worker_appr_1",
        title: "Опасная команда",
        status: "waiting_approval",
        kind: "assistant_work",
        current_step: "Ждёт подтверждения",
        created_at: new Date().toISOString(),
      },
      {
        task_id: "worker_bg_1",
        title: "Фоновый аудит репозитория",
        status: "running",
        kind: "background",
        created_at: new Date().toISOString(),
      },
    ];

    expect(isBackgroundPanelTask(tasks[0]!)).toBe(true);
    expect(isBackgroundPanelTask(tasks[1]!)).toBe(true);
    expect(isBackgroundPanelTask(tasks[2]!)).toBe(true);

    // Mixed assistant_work + background shows "Фоновые задачи" with count = 3
    const panelEl = mount(
      <BackgroundTasksPanel
        tasks={tasks}
        t3Watches={[]}
        approvals={[]}
        isDemoActive={false}
        highlightedTaskId={null}
        onResolveApproval={vi.fn()}
        onCancelTask={vi.fn()}
        onOpenHistory={vi.fn()}
      />
    );
    expect(panelEl.textContent).toContain("Фоновые задачи");
    expect(panelEl.textContent).toContain("3");
    expect(panelEl.textContent).toContain("Открыть картинку кота");
    expect(panelEl.textContent).toContain("Опасная команда");

    // Running assistant_work alone renders "Активная работа" and drops cleanly on completion (no 8s grace)
    const activeWorkEl = mount(
      <BackgroundTasksPanel
        tasks={[tasks[0]!]}
        t3Watches={[]}
        approvals={[]}
        isDemoActive={false}
        highlightedTaskId={null}
        onResolveApproval={vi.fn()}
        onCancelTask={vi.fn()}
        onOpenHistory={vi.fn()}
      />
    );
    expect(activeWorkEl.textContent).toContain("Активная работа");
    expect(activeWorkEl.textContent).toContain("Открыть картинку кота");

    const activeWorkRoot = roots[roots.length - 1]!.root;
    act(() => {
      activeWorkRoot.render(
        <BackgroundTasksPanel
          tasks={[{ ...tasks[0]!, status: "completed" }]}
          t3Watches={[]}
          approvals={[]}
          isDemoActive={false}
          highlightedTaskId={null}
          onResolveApproval={vi.fn()}
          onCancelTask={vi.fn()}
          onOpenHistory={vi.fn()}
        />
      );
    });
    expect(activeWorkEl.textContent).toBe("");

    // ConsoleView renders assistant_work in first-person live pill, collapsed by default and expandable
    const consoleEl = mount(
      <ConsoleView
        statusSnap={null}
        ledPanel={null}
        ledCmdStatus=""
        transcript={[]}
        activeTurn={null}
        approvals={[]}
        approvalsInFlight={{}}
        approvalFeedback={{}}
        userInputs={[]}
        userInputsInFlight={{}}
        chatSending={false}
        chatError=""
        tasks={[tasks[0]!]}
        t3Watches={[]}
        media={null}
        isDemoActive={false}
        rendererRef={{ current: null }}
        onSendLedPatch={vi.fn()}
        onOpenTasks={vi.fn()}
        onOpenAccount={vi.fn()}
        onSendMedia={vi.fn()}
        onResolveApproval={vi.fn()}
        onSendChatMessage={vi.fn(async () => true)}
        onRespondUserInput={vi.fn(async () => true)}
        onCancelTask={vi.fn()}
      />
    );

    const pill = consoleEl.querySelector('[data-testid="inline-worker-pill"]');
    expect(pill).toBeTruthy();
    expect(pill!.textContent).toContain("Выполняю:");
    expect(pill!.textContent).toContain("Открыть картинку кота");
    expect(pill!.textContent).not.toContain("воркер");
    expect(pill!.textContent).not.toContain("фоновая задача");
    expect(consoleEl.querySelector('[data-testid="inline-worker-pill-details"]')).toBeNull();

    const toggleBtn = pill!.querySelector("button");
    expect(toggleBtn).toBeTruthy();
    expect(toggleBtn!.getAttribute("aria-expanded")).toBe("false");
    act(() => {
      toggleBtn!.click();
    });

    expect(toggleBtn!.getAttribute("aria-expanded")).toBe("true");
    const details = consoleEl.querySelector('[data-testid="inline-worker-pill-details"]');
    expect(details).toBeTruthy();
    expect(details!.textContent).toContain("agent-browser open https://cataas.com/cat");
    expect(details!.textContent).toContain("Открыл вкладку, проверяю размеры через tab list.");
    expect(details!.textContent).toContain("t1: cat (960x1280) https://cataas.com/cat");
  });

  it("shows Работает мозг · N badge, mobile chat dot, and 5s Готовлю ответ… bridge on completion", () => {
    vi.useFakeTimers();
    try {
      const runningTasks: BackgroundTask[] = [
        {
          task_id: "worker_wx_1",
          title: "Погода в Москве",
          status: "running",
          kind: "assistant_work",
          created_at: new Date().toISOString(),
        },
        {
          task_id: "worker_wx_2",
          title: "Курс доллара",
          status: "running",
          kind: "assistant_work",
          created_at: new Date().toISOString(),
        },
      ];
      const idleSnap = {
        station: { connected: true, led_state: "idle", mic_muted: false },
        dialogue: { fsm_state: "idle", fsm_duration_sec: 12 },
      } as unknown as React.ComponentProps<typeof ConsoleView>["statusSnap"];

      const baseProps = {
        statusSnap: idleSnap,
        ledPanel: null,
        ledCmdStatus: "",
        activeTurn: null,
        approvals: [],
        approvalsInFlight: {},
        approvalFeedback: {},
        userInputs: [],
        userInputsInFlight: {},
        chatSending: false,
        chatError: "",
        t3Watches: [],
        media: null,
        isDemoActive: false,
        rendererRef: { current: null },
        mobileTab: "media" as const,
        onMobileTabChange: vi.fn(),
        onSendLedPatch: vi.fn(),
        onOpenTasks: vi.fn(),
        onOpenAccount: vi.fn(),
        onSendMedia: vi.fn(),
        onResolveApproval: vi.fn(),
        onSendChatMessage: vi.fn(async () => true),
        onRespondUserInput: vi.fn(async () => true),
        onCancelTask: vi.fn(),
      };

      const el = mount(
        <ConsoleView {...baseProps} transcript={[]} tasks={runningTasks} />
      );
      const root = roots[roots.length - 1]!.root;

      // Station badge shows "Работает мозг · 2" when idle with active workers
      expect(el.textContent).toContain("Работает мозг · 2");
      // Mobile "Чат" tab shows orange pulsing dot while viewing "Медиа"
      const chatTab = Array.from(el.querySelectorAll('[role="tab"]')).find((b) =>
        b.textContent?.includes("Чат")
      );
      expect(chatTab).toBeTruthy();
      expect(chatTab!.querySelector(".animate-pulse")).toBeTruthy();

      // Complete both workers without narration message yet -> 5s "Готовлю ответ…" bridge activates
      const completedTasks: BackgroundTask[] = runningTasks.map((t) => ({
        ...t,
        status: "completed",
      }));
      act(() => {
        root.render(
          <ConsoleView {...baseProps} transcript={[]} tasks={completedTasks} />
        );
      });
      expect(el.textContent).not.toContain("Работает мозг");
      const bridgePill = el.querySelector('[data-testid="inline-worker-pill"]');
      expect(bridgePill).toBeTruthy();
      expect(bridgePill!.textContent).toContain("Готовлю ответ…");
      // Mobile chat dot remains lit while preparingReply is true
      expect(chatTab!.querySelector(".animate-pulse")).toBeTruthy();

      // Advances past 5s window -> bridge auto-clears and mobile chat dot disappears
      act(() => {
        vi.advanceTimersByTime(5100);
      });
      expect(el.querySelector('[data-testid="inline-worker-pill"]')).toBeNull();
      expect(chatTab!.querySelector(".animate-pulse")).toBeNull();

      // Second cycle: bridge clears immediately once narrated assistant message arrives
      act(() => {
        root.render(
          <ConsoleView {...baseProps} transcript={[]} tasks={[runningTasks[0]!]} />
        );
      });
      act(() => {
        root.render(
          <ConsoleView
            {...baseProps}
            transcript={[]}
            tasks={[{ ...runningTasks[0]!, status: "completed" }]}
          />
        );
      });
      expect(el.querySelector('[data-testid="inline-worker-pill"]')?.textContent).toContain(
        "Готовлю ответ…"
      );

      act(() => {
        root.render(
          <ConsoleView
            {...baseProps}
            transcript={[
              {
                id: "msg-wx-final",
                seq: 10,
                role: "assistant",
                text: "В Москве сейчас +14, облачно.",
                timestamp: new Date().toISOString(),
              },
            ]}
            tasks={[{ ...runningTasks[0]!, status: "completed" }]}
          />
        );
      });
      expect(el.querySelector('[data-testid="inline-worker-pill"]')).toBeNull();
      expect(chatTab!.querySelector(".animate-pulse")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });
});
