// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BackgroundTasksPanel } from "@/components/BackgroundTasksPanel";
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
});
