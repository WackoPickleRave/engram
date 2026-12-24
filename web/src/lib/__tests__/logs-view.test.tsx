// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LogsView } from "@/components/LogsView";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

function sseResponse(snapshotPayload: Record<string, unknown>, signal?: AbortSignal): Response {
  const encoder = new TextEncoder();
  const chunk = encoder.encode(`event: snapshot\ndata: ${JSON.stringify(snapshotPayload)}\n\n`);
  let sent = false;
  const body = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (!sent) {
        sent = true;
        controller.enqueue(chunk);
        return;
      }
      return new Promise<void>((resolve) => {
        if (signal?.aborted) {
          controller.close();
          resolve();
          return;
        }
        signal?.addEventListener(
          "abort",
          () => {
            try {
              controller.close();
            } catch {
              // stream already closed
            }
            resolve();
          },
          { once: true }
        );
      });
    },
  });
  return new Response(body, {
    status: 200,
    headers: { "Content-Type": "text/event-stream" },
  });
}

describe("LogsView source switcher", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    document.body.innerHTML = "";
  });

  it("switches SSE stream between core and opencode and clears buffered rows", async () => {
    const requestedUrls: string[] = [];
    const signals: Array<AbortSignal | undefined> = [];

    vi.spyOn(globalThis, "fetch").mockImplementation((input, init) => {
      const url = typeof input === "string" ? input : input.toString();
      requestedUrls.push(url);
      signals.push(init?.signal ?? undefined);

      const isOpencode = url.includes("source=opencode");
      return Promise.resolve(
        sseResponse(
          {
            source: isOpencode ? "opencode" : "core",
            log_level: "INFO",
            capacity: 500,
            entries: [
              {
                seq: isOpencode ? 2 : 1,
                timestamp: "2026-04-01T10:00:00.000Z",
                level: "INFO",
                target: isOpencode ? "opencode::realtime" : "engram_core::fsm",
                source: isOpencode ? "opencode" : "core",
                message: isOpencode ? "qwen realtime connected" : "core fsm ready",
              },
            ],
          },
          init?.signal ?? undefined
        )
      );
    });

    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);

    await act(async () => {
      root.render(
        <LogsView
          demoMode={false}
          isDemoActive={false}
          token=""
          onUnauthorized={vi.fn()}
        />
      );
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(requestedUrls).toEqual(["/api/logs/stream?source=core&limit=500"]);
    expect(container.textContent).toContain("core fsm ready");
    expect(container.textContent).not.toContain("qwen realtime connected");

    const opencodeTab = Array.from(container.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "OpenCode"
    );
    expect(opencodeTab).toBeTruthy();

    await act(async () => {
      opencodeTab!.click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(signals[0]?.aborted).toBe(true);
    expect(requestedUrls).toEqual([
      "/api/logs/stream?source=core&limit=500",
      "/api/logs/stream?source=opencode&limit=500",
    ]);
    expect(container.textContent).toContain("qwen realtime connected");
    expect(container.textContent).not.toContain("core fsm ready");

    const coreTab = Array.from(container.querySelectorAll("button")).find(
      (btn) => btn.textContent?.trim() === "Core"
    );
    expect(coreTab).toBeTruthy();

    await act(async () => {
      coreTab!.click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(signals[1]?.aborted).toBe(true);
    expect(requestedUrls).toEqual([
      "/api/logs/stream?source=core&limit=500",
      "/api/logs/stream?source=opencode&limit=500",
      "/api/logs/stream?source=core&limit=500",
    ]);
    expect(container.textContent).toContain("core fsm ready");
    expect(container.textContent).not.toContain("qwen realtime connected");

    await act(async () => {
      root.unmount();
    });
  });
});
