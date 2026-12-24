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

function setInputValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  act(() => {
    setter?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function makeStatus(overrides?: Partial<StatusSnapshot>): StatusSnapshot {
  return {
    station: { connected: true },
    voice: {
      pipeline_mode: "local",
      realtime_configured: false,
      realtime_status: "inactive",
    },
    opencode: {
      connected: true,
      authenticated: false,
      opencode_api_key_set: false,
      alibaba_api_key_set: false,
      workspace_id: "",
      status: "missing_api_key",
      provider: "qwen",
      working_model: "qwen3.8-omni-flash",
      realtime_model: "qwen3.8-omni-flash-realtime",
      reasoning_effort: "low",
      tool_choice: "auto",
    },
    services: [{ name: "engram-core", status: "ok" }],
    ...overrides,
  };
}

describe("SystemView API credentials & Alibaba realtime voice guard", () => {
  let fetchMock: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    mockDesktopMatchMedia();
    window.scrollTo = vi.fn();
    fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (url === "/api/opencode/credentials") {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            opencode_api_key_set: true,
            alibaba_api_key_set: true,
            workspace_id: "ws-42",
            status: "ready",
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

  it("renders OpenCode & optional Alibaba token inputs and submits POST /api/opencode/credentials", async () => {
    const onRefreshStatus = vi.fn();
    const { container, cleanup } = renderNode(
      <SystemView
        initialSubTab="services_account"
        statusSnap={makeStatus()}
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
      expect(container.textContent).toContain("Токен OpenCode");
      expect(container.textContent).toContain("Токен Alibaba Cloud (Qwen Realtime)");
      expect(container.textContent).toContain(
        "Опционально — нужен только для голосового режима (Realtime)"
      );
      expect(container.textContent).toContain("Токен оператора (ENGRAM_ADMIN_TOKEN)");

      const ocInput = container.querySelector<HTMLInputElement>(
        'input[placeholder*="OpenCode"]'
      );
      const aliInput = container.querySelector<HTMLInputElement>(
        'input[placeholder*="Alibaba"]'
      );
      const wsInput = container.querySelector<HTMLInputElement>(
        'input[placeholder*="ws-"]'
      );
      expect(ocInput).toBeTruthy();
      expect(aliInput).toBeTruthy();
      expect(wsInput).toBeTruthy();
      expect(ocInput!.type).toBe("password");
      expect(aliInput!.type).toBe("password");

      setInputValue(ocInput!, "sk-open-123");
      setInputValue(aliInput!, "sk-ali-456");
      setInputValue(wsInput!, "ws-42");

      const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent?.includes("Сохранить ключи в engram.yaml")
      );
      expect(saveBtn).toBeTruthy();
      expect(saveBtn!.disabled).toBe(false);

      await act(async () => {
        saveBtn!.click();
      });

      const credCall = fetchMock.mock.calls.find(([url]) => url === "/api/opencode/credentials");
      expect(credCall).toBeTruthy();
      expect(credCall![1].method).toBe("POST");
      expect(JSON.parse(credCall![1].body)).toEqual({
        opencode_api_key: "sk-open-123",
        alibaba_api_key: "sk-ali-456",
        workspace_id: "ws-42",
      });
      expect(ocInput!.value).toBe("");
      expect(aliInput!.value).toBe("");
      expect(onRefreshStatus).toHaveBeenCalled();
    } finally {
      cleanup();
    }
  });

  it("disables Qwen Omni Realtime when Alibaba token is missing and shows hover tooltip with link to Services & Account", () => {
    const onSubTabChange = vi.fn();
    const { container, cleanup } = renderNode(
      <SystemView
        initialSubTab="voice_audio"
        onSubTabChange={onSubTabChange}
        statusSnap={makeStatus()}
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
      const rtBtn = Array.from(
        container.querySelectorAll<HTMLButtonElement>('button[role="tab"]')
      ).find((b) => b.textContent?.includes("Qwen Omni Realtime (WebSocket)"));
      expect(rtBtn).toBeTruthy();
      expect(rtBtn!.disabled).toBe(true);

      // Clicking disabled button must not call /api/voice/mode
      act(() => {
        rtBtn!.click();
      });
      expect(fetchMock.mock.calls.some(([url]) => url === "/api/voice/mode")).toBe(false);

      // Hover wrapper reveals tooltip with clickable Services & Account link
      const wrapper = rtBtn!.parentElement!;
      act(() => {
        wrapper.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
      });
      const tooltip = container.querySelector('[role="tooltip"]');
      expect(tooltip).toBeTruthy();
      expect(tooltip!.textContent).toContain("токен Alibaba");

      const tooltipLink = Array.from(tooltip!.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent?.includes("Сервисы и Аккаунт")
      );
      expect(tooltipLink).toBeTruthy();

      act(() => {
        tooltipLink!.click();
      });
      expect(onSubTabChange).toHaveBeenCalledWith("services_account");
      expect(container.textContent).toContain("API-ключи провайдеров");
    } finally {
      cleanup();
    }
  });

  it("enables Qwen Omni Realtime when alibaba_api_key_set is true", async () => {
    const { container, cleanup } = renderNode(
      <SystemView
        initialSubTab="voice_audio"
        statusSnap={makeStatus({
          voice: {
            pipeline_mode: "local",
            realtime_configured: true,
            realtime_status: "inactive",
          },
          opencode: {
            connected: true,
            authenticated: true,
            opencode_api_key_set: true,
            alibaba_api_key_set: true,
            workspace_id: "ws-42",
            status: "ready",
          },
        })}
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
      const rtBtn = Array.from(
        container.querySelectorAll<HTMLButtonElement>('button[role="tab"]')
      ).find((b) => b.textContent?.includes("Qwen Omni Realtime (WebSocket)"));
      expect(rtBtn).toBeTruthy();
      expect(rtBtn!.disabled).toBe(false);

      await act(async () => {
        rtBtn!.click();
      });
      const voiceCall = fetchMock.mock.calls.find(([url]) => url === "/api/voice/mode");
      expect(voiceCall).toBeTruthy();
      expect(JSON.parse(voiceCall![1].body)).toEqual({ mode: "realtime" });
    } finally {
      cleanup();
    }
  });
});
