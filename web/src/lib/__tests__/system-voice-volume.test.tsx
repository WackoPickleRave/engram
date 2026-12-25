// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SystemView } from "@/components/SystemView";
import type { StatusSnapshot } from "@/types/engram";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

function mockDesktopMatchMedia() {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    configurable: true,
    value: vi.fn().mockImplementation((query: string) => ({
      matches: query.includes("min-width"),
      media: query,
      onchange: null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      addListener: vi.fn(),
      removeListener: vi.fn(),
      dispatchEvent: vi.fn(),
    })),
  });
}

function renderNode(node: React.ReactElement) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(node);
  });
  return {
    container,
    cleanup() {
      act(() => {
        root.unmount();
      });
      container.remove();
    },
  };
}

function makeStatus(pipeline_mode: "local" | "realtime"): StatusSnapshot {
  return {
    station: { connected: true },
    voice: {
      pipeline_mode,
      realtime_configured: true,
      realtime_status: pipeline_mode === "realtime" ? "connected" : "inactive",
      realtime_output_gain: 4.2,
    },
    opencode: {
      connected: true,
      authenticated: true,
      opencode_api_key_set: true,
      alibaba_api_key_set: true,
      workspace_id: "ws-1",
      status: "ready",
    },
    services: [{ name: "engram-core", status: "ok" }],
  };
}

describe("SystemView voice volume (voice.realtime.output_gain)", () => {
  let fetchMock: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    mockDesktopMatchMedia();
    window.scrollTo = vi.fn();
    fetchMock = vi.fn().mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/voice/output-gain" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, output_gain: 4.2, min: 0.5, max: 10.0 }),
        };
      }
      if (url === "/api/voice/output-gain" && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body));
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            output_gain: parsed.output_gain,
            applied_live: true,
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({ ok: true }),
      };
    });
    vi.stubGlobal("fetch", fetchMock);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("renders Громкость голоса in Режим и диалог below Пайплайн and above Непрерывный диалог, and persists changes via POST /api/voice/output-gain", async () => {
    const onRefreshStatus = vi.fn();
    const { container, cleanup } = renderNode(
      <SystemView
        initialSubTab="voice_audio"
        statusSnap={makeStatus("realtime")}
        demoMode={false}
        isDemoActive={false}
        token=""
        authFeedback=""
        onSaveToken={vi.fn()}
        onToggleDemo={vi.fn()}
        onUnauthorized={vi.fn()}
        onRefreshStatus={onRefreshStatus}
      />
    );
    try {
      await act(async () => {
        await Promise.resolve();
      });

      const modeCardTitle = Array.from(container.querySelectorAll("*")).find(
        (el) => el.childElementCount === 0 && el.textContent?.trim() === "Режим и диалог"
      );
      expect(modeCardTitle).toBeTruthy();

      const pipelineLabel = Array.from(container.querySelectorAll("*")).find(
        (el) => el.childElementCount === 0 && el.textContent?.trim() === "Пайплайн"
      );
      const volumeSlider = container.querySelector<HTMLElement>(
        '[role="slider"][aria-label="Громкость голоса"]'
      );
      const continuousTitle = Array.from(container.querySelectorAll("*")).find(
        (el) => el.childElementCount === 0 && el.textContent?.trim() === "Непрерывный диалог"
      );

      expect(pipelineLabel).toBeTruthy();
      expect(volumeSlider).toBeTruthy();
      expect(continuousTitle).toBeTruthy();

      // Placement check: Пайплайн -> Громкость голоса -> Непрерывный диалог
      expect(
        pipelineLabel!.compareDocumentPosition(volumeSlider!) & Node.DOCUMENT_POSITION_FOLLOWING
      ).toBeTruthy();
      expect(
        volumeSlider!.compareDocumentPosition(continuousTitle!) & Node.DOCUMENT_POSITION_FOLLOWING
      ).toBeTruthy();

      // Loaded initial value from GET /api/voice/output-gain
      expect(volumeSlider!.getAttribute("aria-valuenow")).toBe("4.2");
      expect(container.textContent).toContain("4.2×");

      // Pointer commit to ~5.3 (ratio = (5.3 - 0.5) / (10.0 - 0.5) = 4.8 / 9.5)
      volumeSlider!.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 200,
          height: 24,
          right: 200,
          bottom: 24,
          x: 0,
          y: 0,
          toJSON: () => {},
        }) as DOMRect;
      await act(async () => {
        volumeSlider!.dispatchEvent(
          new MouseEvent("pointerdown", {
            bubbles: true,
            clientX: Math.round((200 * 4.8) / 9.5),
          })
        );
        window.dispatchEvent(new MouseEvent("pointerup", { bubbles: true }));
        await Promise.resolve();
      });

      const postCall = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/voice/output-gain" && init?.method === "POST"
      );
      expect(postCall).toBeTruthy();
      expect(JSON.parse(String(postCall![1].body))).toEqual({ output_gain: 5.3 });
      expect(container.textContent).toContain("Сохранено в engram.yaml");
      expect(onRefreshStatus).toHaveBeenCalledTimes(1);

      // Keyboard ArrowRight increments by 0.1 and commits
      await act(async () => {
        volumeSlider!.dispatchEvent(
          new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true })
        );
        await Promise.resolve();
      });
      const postCalls = fetchMock.mock.calls.filter(
        ([url, init]) => url === "/api/voice/output-gain" && init?.method === "POST"
      );
      expect(postCalls).toHaveLength(2);
      expect(JSON.parse(String(postCalls[1][1].body))).toEqual({ output_gain: 5.4 });
    } finally {
      cleanup();
    }
  });

  it("reverts slider value and shows error when POST /api/voice/output-gain fails", async () => {
    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/voice/output-gain" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, output_gain: 3.5 }),
        };
      }
      if (url === "/api/voice/output-gain" && init?.method === "POST") {
        return {
          ok: false,
          status: 500,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: false, error: "yaml_write_failed" }),
        };
      }
      return {
        ok: true,
        status: 200,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({ ok: true }),
      };
    });

    const { container, cleanup } = renderNode(
      <SystemView
        initialSubTab="voice_audio"
        statusSnap={makeStatus("local")}
        demoMode={false}
        isDemoActive={false}
        token=""
        authFeedback=""
        onSaveToken={vi.fn()}
        onToggleDemo={vi.fn()}
        onUnauthorized={vi.fn()}
        onRefreshStatus={vi.fn()}
      />
    );
    try {
      await act(async () => {
        await Promise.resolve();
      });

      const volumeSlider = container.querySelector<HTMLElement>(
        '[role="slider"][aria-label="Громкость голоса"]'
      )!;
      expect(volumeSlider.getAttribute("aria-valuenow")).toBe("3.5");

      await act(async () => {
        volumeSlider.dispatchEvent(
          new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true })
        );
        await Promise.resolve();
      });

      expect(volumeSlider.getAttribute("aria-valuenow")).toBe("3.5");
      expect(container.textContent).toContain("yaml_write_failed");
    } finally {
      cleanup();
    }
  });

  it("commits dragged pointermove value, shows local TTS multiplier, and coalesces rapid commits while a save is in flight", async () => {
    const resolvers: Array<() => void> = [];
    const postedValues: number[] = [];

    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/voice/output-gain" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, output_gain: 3.5, min: 0.5, max: 10.0 }),
        };
      }
      if (url === "/api/voice/output-gain" && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body));
        postedValues.push(parsed.output_gain);
        await new Promise<void>((resolve) => {
          resolvers.push(resolve);
        });
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            output_gain: parsed.output_gain,
            applied_live: true,
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({ ok: true }),
      };
    });

    const { container, cleanup } = renderNode(
      <SystemView
        initialSubTab="voice_audio"
        statusSnap={makeStatus("local")}
        demoMode={false}
        isDemoActive={false}
        token=""
        authFeedback=""
        onSaveToken={vi.fn()}
        onToggleDemo={vi.fn()}
        onUnauthorized={vi.fn()}
        onRefreshStatus={vi.fn()}
      />
    );
    try {
      await act(async () => {
        await Promise.resolve();
      });

      const volumeSlider = container.querySelector<HTMLElement>(
        '[role="slider"][aria-label="Громкость голоса"]'
      )!;
      expect(container.textContent).toContain("локальный TTS ×1.00");

      volumeSlider.getBoundingClientRect = () =>
        ({
          left: 0,
          top: 0,
          width: 200,
          height: 24,
          right: 200,
          bottom: 24,
          x: 0,
          y: 0,
          toJSON: () => {},
        }) as DOMRect;

      // Drag from 3.5 -> 7.0 via pointerdown + pointermove + pointerup
      await act(async () => {
        volumeSlider.dispatchEvent(
          new MouseEvent("pointerdown", { bubbles: true, clientX: 60 })
        );
        window.dispatchEvent(
          new MouseEvent("pointermove", {
            bubbles: true,
            clientX: Math.round((200 * (7.0 - 0.5)) / 9.5),
          })
        );
        window.dispatchEvent(new MouseEvent("pointerup", { bubbles: true }));
        await Promise.resolve();
      });

      expect(postedValues).toEqual([7.0]);
      expect(volumeSlider.getAttribute("aria-valuenow")).toBe("7");
      expect(container.textContent).toContain("локальный TTS ×2.00");

      // While first POST (7.0) is still in flight, rapidly step to 7.1 then 7.2 via keyboard
      await act(async () => {
        volumeSlider.dispatchEvent(
          new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true })
        );
      });
      await act(async () => {
        volumeSlider.dispatchEvent(
          new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true })
        );
      });
      expect(volumeSlider.getAttribute("aria-valuenow")).toBe("7.2");
      expect(postedValues).toEqual([7.0]);

      // Resolve first POST -> coalesced final value (7.2) must be sent automatically
      await act(async () => {
        resolvers.shift()?.();
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(postedValues).toEqual([7.0, 7.2]);

      await act(async () => {
        resolvers.shift()?.();
        await Promise.resolve();
      });
      expect(volumeSlider.getAttribute("aria-valuenow")).toBe("7.2");
      expect(container.textContent).toContain("Сохранено в engram.yaml");
    } finally {
      cleanup();
    }
  });
});
