// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Tabs } from "@/andeus";
import { App, isViewportFillLayout } from "@/App";
import { SystemView, type SystemMobileView, type SystemSubTab } from "@/components/SystemView";
import { useIsMobile } from "@/hooks/useIsMobile";
import type { StatusSnapshot } from "@/types/engram";

vi.mock("@/components/LedBackground", () => ({
  LedBackground: () => null,
  LedPreviewCanvas: () => null,
}));

vi.mock("@/hooks/useEngramCore", () => ({
  useEngramCore: () => ({
    demoMode: true,
    isDemoActive: true,
    toggleDemoMode: vi.fn(),
    token: "",
    saveToken: vi.fn(),
    authRequiredBanner: false,
    authFeedback: "",
    handleUnauthorized: vi.fn(),
    statusSnap: SAMPLE_STATUS,
    ledPanel: null,
    transcript: [],
    activeTurn: null,
    approvals: [],
    userInputs: [],
    userInputsInFlight: {},
    chatSending: false,
    chatError: "",
    tasks: [],
    t3Watches: [],
    media: null,
    stale: false,
    activitySseConnected: true,
    activitySseDisconnectedBanner: false,
    approvalsInFlight: {},
    approvalFeedback: {},
    ledCmdStatus: "",
    fetchStatus: vi.fn(),
    sendMediaControl: vi.fn(),
    resolveApproval: vi.fn(),
    sendChatMessage: vi.fn(),
    respondUserInput: vi.fn(),
    sendLedPatch: vi.fn(),
    registerRenderer: vi.fn(),
    rendererRef: { current: null },
  }),
}));

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

function createMatchMediaController(initialIsMobile: boolean) {
  let isMobile = initialIsMobile;
  const listeners = new Set<(e: MediaQueryListEvent) => void>();
  const queries: string[] = [];

  const mock = vi.fn().mockImplementation((query: string) => {
    queries.push(query);
    return {
      get matches() {
        return query.includes("min-width") ? !isMobile : isMobile;
      },
      media: query,
      onchange: null,
      addEventListener: vi.fn((event: string, cb: (e: MediaQueryListEvent) => void) => {
        if (event === "change") listeners.add(cb);
      }),
      removeEventListener: vi.fn((event: string, cb: (e: MediaQueryListEvent) => void) => {
        if (event === "change") listeners.delete(cb);
      }),
      addListener: vi.fn((cb: (e: MediaQueryListEvent) => void) => {
        listeners.add(cb);
      }),
      removeListener: vi.fn((cb: (e: MediaQueryListEvent) => void) => {
        listeners.delete(cb);
      }),
      dispatchEvent: vi.fn(),
    };
  });

  Object.defineProperty(window, "matchMedia", {
    writable: true,
    configurable: true,
    value: mock,
  });

  return {
    mock,
    queries,
    setMobile(nextIsMobile: boolean) {
      isMobile = nextIsMobile;
      const event = {
        matches: !nextIsMobile,
        media: "(min-width: 768px)",
      } as MediaQueryListEvent;
      act(() => {
        for (const cb of Array.from(listeners)) {
          cb(event);
        }
      });
    },
  };
}

function mockMatchMedia(isMobile: boolean) {
  return createMatchMediaController(isMobile);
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
    rerender(next: React.ReactElement) {
      act(() => {
        root.render(next);
      });
    },
    cleanup() {
      act(() => {
        root.unmount();
      });
      container.remove();
    },
  };
}

const SAMPLE_STATUS: StatusSnapshot = {
  station: { connected: true },
  voice: { pipeline_mode: "realtime", realtime_status: "ready" },
  opencode: {
    connected: false,
    authenticated: false,
    status: "disconnected",
    provider: "dashscope",
    working_model: "qwen3-coder-plus",
    realtime_model: "qwen-omni-turbo-realtime",
    reasoning_effort: "low",
    tool_choice: "auto",
  },
  services: [
    { name: "engram-core", status: "ok" },
    { name: "ml-worker", status: "ok" },
  ],
};

function makeSystemProps(overrides?: {
  initialSubTab?: SystemSubTab;
  mobileView?: SystemMobileView;
  onMobileViewChange?: (v: SystemMobileView) => void;
  onSubTabChange?: (v: SystemSubTab) => void;
  statusSnap?: StatusSnapshot | null;
  authRequiredBanner?: boolean;
}) {
  return {
    initialSubTab: overrides?.initialSubTab,
    onSubTabChange: overrides?.onSubTabChange,
    mobileView: overrides?.mobileView,
    onMobileViewChange: overrides?.onMobileViewChange,
    authRequiredBanner: overrides?.authRequiredBanner ?? false,
    statusSnap: overrides?.statusSnap !== undefined ? overrides.statusSnap : SAMPLE_STATUS,
    demoMode: true,
    isDemoActive: true,
    token: "",
    authFeedback: "",
    onSaveToken: vi.fn(),
    onToggleDemo: vi.fn(),
    onUnauthorized: vi.fn(),
    onRefreshStatus: vi.fn(),
  };
}

describe("Tabs overflow and non-wrapping styles", () => {
  it("prevents tab wrapping and enables horizontal scrolling on tablist", () => {
    const { container, cleanup } = renderNode(
      <Tabs
        value="voice_audio"
        tabs={[
          { value: "voice_audio", label: "Голос и Аудио" },
          { value: "services_account", label: "Сервисы и Аккаунт" },
          { value: "docs", label: "Документация" },
        ]}
      />
    );
    try {
      const tablist = container.querySelector<HTMLElement>('[role="tablist"]');
      expect(tablist).toBeTruthy();
      expect(tablist?.style.overflowX).toBe("auto");
      expect(tablist?.style.overflowY).toBe("hidden");
      expect(tablist?.style.padding).toBe("4px 8px 0px");

      const tabs = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
      expect(tabs).toHaveLength(3);
      for (const tab of tabs) {
        expect(tab.style.whiteSpace).toBe("nowrap");
        expect(tab.style.flexShrink).toBe("0");
      }
    } finally {
      cleanup();
    }
  });
});

describe("SystemView desktop vs mobile drill-down navigation", () => {
  beforeEach(() => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue({
        ok: true,
        status: 200,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({ ok: true }),
      })
    );
    window.scrollTo = vi.fn();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("keeps horizontal folder tabs on desktop (>= 768px)", () => {
    mockMatchMedia(false);
    const { container, cleanup } = renderNode(<SystemView {...makeSystemProps()} />);
    try {
      const tablist = container.querySelector('.andeus-tabs[role="tablist"]');
      expect(tablist).toBeTruthy();
      const tabs = Array.from(tablist!.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
      expect(tabs).toHaveLength(6);
      expect(tabs[0].textContent).toContain("Браузер & Cast");
      expect(tabs[0].getAttribute("aria-selected")).toBe("true");
      expect(tabs[1].textContent).toContain("Голос и Аудио");
      expect(tabs[2].textContent).toContain("Скиллы");
      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeNull();
    } finally {
      cleanup();
    }
  });

  it("shows iOS menu on mobile (< 768px), drills into detail, and returns to menu", () => {
    mockMatchMedia(true);
    const { container, cleanup } = renderNode(
      <SystemView
        {...makeSystemProps({
          statusSnap: { ...SAMPLE_STATUS, opencode: { connected: false, authenticated: false } },
          authRequiredBanner: true,
        })}
      />
    );
    try {
      // On mobile menu: no folder tablist, no mounted subsection content
      expect(container.querySelector('.andeus-tabs[role="tablist"]')).toBeNull();
      const menu = container.querySelector('nav[aria-label="Разделы системы"]');
      expect(menu).toBeTruthy();
      const rows = Array.from(menu!.querySelectorAll("button"));
      expect(rows).toHaveLength(6);
      expect(rows[0].textContent).toContain("Браузер & Cast");
      expect(rows[1].textContent).toContain("Голос и Аудио");
      expect(rows[2].textContent).toContain("Скиллы");
      expect(container.textContent).not.toContain("Режим и диалог");
      expect(menu!.querySelector('[aria-label="Требуется внимание"]')).toBeTruthy();

      // Tap "Документация" to drill into detail
      const docsRow = rows.find((b) => b.textContent?.includes("Документация"));
      expect(docsRow).toBeTruthy();
      act(() => {
        docsRow!.click();
      });

      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeNull();
      const backBtn = container.querySelector<HTMLButtonElement>(
        'button[aria-label="Назад к разделу Система"]'
      );
      expect(backBtn).toBeTruthy();
      expect(container.querySelector("h1")?.textContent).toBe("Документация");
      // Mounted once (single docs search input)
      expect(
        container.querySelectorAll('input[aria-label="Поиск по документу"]')
      ).toHaveLength(1);

      // Tap back button to return to menu
      act(() => {
        backBtn!.click();
      });

      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeTruthy();
      expect(container.querySelector('input[aria-label="Поиск по документу"]')).toBeNull();
    } finally {
      cleanup();
    }
  });

  it("opens directly in detail view on mobile when deep-linked to services_account", () => {
    mockMatchMedia(true);
    const onMobileViewChange = vi.fn();
    const { container, cleanup } = renderNode(
      <SystemView
        {...makeSystemProps({
          initialSubTab: "services_account",
          mobileView: "detail",
          onMobileViewChange,
        })}
      />
    );
    try {
      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeNull();
      expect(container.querySelector("h1")?.textContent).toBe("Сервисы и Аккаунт");
      expect(container.textContent).toContain("OpenCode (Qwen Omni)");
      expect(container.textContent).toContain("qwen3-coder-plus");
      expect(container.textContent).toContain("qwen-omni-turbo-realtime");
      expect(container.textContent).toContain("reasoning: low");
      expect(container.textContent).toContain("tool_choice: auto");
      expect(container.textContent).toContain("Перезагрузить OpenCode");
      expect(container.textContent).not.toContain("Device Auth");

      const backBtn = container.querySelector<HTMLButtonElement>(
        'button[aria-label="Назад к разделу Система"]'
      );
      expect(backBtn).toBeTruthy();
      act(() => {
        backBtn!.click();
      });
      expect(onMobileViewChange).toHaveBeenCalledWith("menu");
    } finally {
      cleanup();
    }
  });

  it("guards leaving dirty skills sub-tab on desktop and mobile", () => {
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    const onSubTabChange = vi.fn();
    const onSkillsDirtyChange = vi.fn();
    mockMatchMedia(false);
    const { container, cleanup } = renderNode(
      <SystemView
        {...makeSystemProps({
          initialSubTab: "skills",
          onSubTabChange,
        })}
        skillsDirty={true}
        onSkillsDirtyChange={onSkillsDirtyChange}
      />
    );
    try {
      const tabs = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
      const logsTab = tabs.find((b) => b.textContent?.includes("Логи"))!;
      act(() => {
        logsTab.click();
      });
      expect(confirmSpy).toHaveBeenCalledTimes(1);
      expect(onSubTabChange).not.toHaveBeenCalled();

      act(() => {
        logsTab.click();
      });
      expect(confirmSpy).toHaveBeenCalledTimes(2);
      expect(onSkillsDirtyChange).toHaveBeenCalledWith(false);
      expect(onSubTabChange).toHaveBeenCalledWith("logs");
    } finally {
      confirmSpy.mockRestore();
      cleanup();
    }
  });
});

describe("isViewportFillLayout", () => {
  it("returns true for console on both mobile and desktop", () => {
    expect(isViewportFillLayout("console", "voice_audio", false, "menu")).toBe(true);
    expect(isViewportFillLayout("console", "voice_audio", true, "menu")).toBe(true);
    expect(isViewportFillLayout("console", "logs", true, "detail")).toBe(true);
  });

  it("returns true for system logs on desktop", () => {
    expect(isViewportFillLayout("system", "logs", false, "menu")).toBe(true);
    expect(isViewportFillLayout("system", "logs", false, "detail")).toBe(true);
  });

  it("returns false for system logs on mobile menu so the menu scrolls normally", () => {
    expect(isViewportFillLayout("system", "logs", true, "menu")).toBe(false);
  });

  it("returns true for system logs on mobile detail view", () => {
    expect(isViewportFillLayout("system", "logs", true, "detail")).toBe(true);
  });

  it("returns false for other system sub-tabs", () => {
    for (const subTab of ["docs", "voice_audio", "skills", "browser_cast", "services_account"] as const) {
      expect(isViewportFillLayout("system", subTab, false, "menu")).toBe(false);
      expect(isViewportFillLayout("system", subTab, true, "menu")).toBe(false);
      expect(isViewportFillLayout("system", subTab, true, "detail")).toBe(false);
    }
  });
});

describe("useIsMobile polarity", () => {
  function MobileProbe() {
    const isMobile = useIsMobile();
    return <span data-testid="probe">{String(isMobile)}</span>;
  }

  it("queries (min-width: 768px) and returns true when matches is false (e.g. 767.27px) and false when matches is true (768px+)", () => {
    const controller = createMatchMediaController(true);
    const { container, cleanup } = renderNode(<MobileProbe />);
    try {
      expect(controller.queries).toContain("(min-width: 768px)");
      expect(controller.mock).toHaveBeenCalledWith("(min-width: 768px)");
      expect(container.querySelector('[data-testid="probe"]')?.textContent).toBe("true");

      controller.setMobile(false);
      expect(container.querySelector('[data-testid="probe"]')?.textContent).toBe("false");

      controller.setMobile(true);
      expect(container.querySelector('[data-testid="probe"]')?.textContent).toBe("true");
    } finally {
      cleanup();
    }
  });
});

describe("App mobile System orchestration", () => {
  beforeEach(() => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue({
        ok: true,
        status: 200,
        headers: new Headers({ "content-type": "application/json" }),
        json: async () => ({ ok: true }),
      })
    );
    window.scrollTo = vi.fn();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  function getMobileNavButton(container: HTMLElement, label: string): HTMLButtonElement {
    const nav = container.querySelector('nav[aria-label="Мобильная навигация"]');
    expect(nav).toBeTruthy();
    const btn = Array.from(nav!.querySelectorAll("button")).find((b) =>
      b.textContent?.includes(label)
    );
    expect(btn).toBeTruthy();
    return btn!;
  }

  it("opens the System menu from mobile bottom nav, drills into a section, and resets to menu on re-tap", () => {
    createMatchMediaController(true);
    const { container, cleanup } = renderNode(<App />);
    try {
      // Switch to Система from mobile bottom nav
      act(() => {
        getMobileNavButton(container, "Система").click();
      });

      const menu = container.querySelector('nav[aria-label="Разделы системы"]');
      expect(menu).toBeTruthy();
      expect(menu!.textContent).toContain("Голос и Аудио");
      expect(menu!.textContent).toContain("Документация");

      // Drill into Документация
      const docsRow = Array.from(menu!.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Документация")
      );
      expect(docsRow).toBeTruthy();
      act(() => {
        docsRow!.click();
      });

      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeNull();
      expect(container.querySelector("h1")?.textContent).toBe("Документация");

      // Re-tap Система in mobile bottom nav -> resets back to mobile menu list
      act(() => {
        getMobileNavButton(container, "Система").click();
      });

      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeTruthy();
      expect(container.querySelector("h1")?.textContent).toBe("Система");
    } finally {
      cleanup();
    }
  });

  it("keeps the active System detail view when transitioning desktop -> mobile", () => {
    const controller = createMatchMediaController(false);
    const { container, cleanup } = renderNode(<App />);
    try {
      // Navigate to Система on desktop
      const desktopNav = container.querySelector('nav[aria-label="Разделы пульта"]');
      expect(desktopNav).toBeTruthy();
      const systemTab = Array.from(desktopNav!.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("Система")
      );
      expect(systemTab).toBeTruthy();
      act(() => {
        systemTab!.click();
      });

      // Switch to Документация sub-tab on desktop
      const tablist = container.querySelector('.andeus-tabs[role="tablist"]');
      expect(tablist).toBeTruthy();
      const docsTab = Array.from(tablist!.querySelectorAll<HTMLButtonElement>('[role="tab"]')).find(
        (b) => b.textContent?.includes("Документация")
      );
      expect(docsTab).toBeTruthy();
      act(() => {
        docsTab!.click();
      });

      // Transition from desktop (isMobile=false) to mobile (isMobile=true)
      controller.setMobile(true);

      // Should stay on Документация detail view instead of dropping back to menu
      expect(container.querySelector('nav[aria-label="Разделы системы"]')).toBeNull();
      expect(
        container.querySelector('button[aria-label="Назад к разделу Система"]')
      ).toBeTruthy();
      expect(container.querySelector("h1")?.textContent).toBe("Документация");
    } finally {
      cleanup();
    }
  });
});
