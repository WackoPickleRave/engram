// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ConsoleView } from "@/components/ConsoleView";
import type { StatusSnapshot, TranscriptEntry } from "@/types/engram";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

class MockAudioElement {
  static instances: MockAudioElement[] = [];
  preload = "";
  src = "";
  currentTime = 0;
  playsInline = false;
  onended: (() => void) | null = null;
  onerror: (() => void) | null = null;
  setAttribute = vi.fn();
  play = vi.fn(() => Promise.resolve());
  pause = vi.fn();

  constructor() {
    MockAudioElement.instances.push(this);
  }
}

class MockAudioContext {
  state: "suspended" | "running" | "closed" = "running";
  destination = {};
  resume = vi.fn(async () => {});
  close = vi.fn(async () => {
    this.state = "closed";
  });
  createBuffer = vi.fn(() => ({ duration: 0.1 }));
  createBufferSource = vi.fn(() => ({
    buffer: null,
    connect: vi.fn(),
    start: vi.fn(),
    stop: vi.fn(),
    disconnect: vi.fn(),
    onended: null,
  }));
}

async function flushMicrotasks(rounds = 8) {
  for (let i = 0; i < rounds; i++) {
    await act(async () => {
      await Promise.resolve();
    });
  }
}

function renderConsole(overrides?: {
  statusSnap?: StatusSnapshot | null;
  transcript?: TranscriptEntry[];
  onVoiceCompleted?: () => void;
}) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const transcript: TranscriptEntry[] = overrides?.transcript ?? [
    {
      id: "msg-1",
      role: "assistant",
      text: "Привет! Чем помочь?",
      timestamp: "2026-12-24T12:00:00Z",
    },
  ];
  const statusSnap: StatusSnapshot | null = overrides?.statusSnap ?? {
    dialogue: {
      latencies: {
        stt_ms: 180.2,
        llm_first_token_ms: 620.4,
        tts_first_audio_ms: 310.0,
        tts_chunk_ms: 245.4,
        total_ms: 1420.0,
      },
    },
    voice: {
      pipeline_mode: "local",
      vad_backend: "silero",
      stt_engine: "gigaam",
      tts_engine: "supertonic",
    },
  };

  act(() => {
    root.render(
      <ConsoleView
        statusSnap={statusSnap}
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
        onVoiceCompleted={overrides?.onVoiceCompleted}
      />
    );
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

describe("ConsoleView TTS button lifecycle & chunk latency", () => {
  beforeEach(() => {
    MockAudioElement.instances = [];
    vi.stubGlobal("Audio", MockAudioElement);
    vi.stubGlobal("AudioContext", MockAudioContext);
    vi.stubGlobal("URL", {
      createObjectURL: vi.fn(() => "blob:mock-wav"),
      revokeObjectURL: vi.fn(),
    });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders TTS (кусок) latency metric from tts_chunk_ms", () => {
    const { container, cleanup } = renderConsole();
    try {
      expect(container.textContent).toContain("TTS (кусок)");
      expect(container.textContent).toContain("245 мс");
    } finally {
      cleanup();
    }
  });

  it("transitions Озвучить -> Подготовка… (spinner) -> Стоп -> Озвучить", async () => {
    let resolveTts!: (res: Response) => void;
    let resolveWav!: (res: Response) => void;
    const onVoiceCompleted = vi.fn();

    const fetchMock = vi.fn((url: string) => {
      if (String(url).includes("/api/dialogue/tts")) {
        return new Promise<Response>((resolve) => {
          resolveTts = resolve;
        });
      }
      return new Promise<Response>((resolve) => {
        resolveWav = resolve;
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, cleanup } = renderConsole({ onVoiceCompleted });
    try {
      const getMsgTtsBtn = () =>
        Array.from(container.querySelectorAll('[role="log"] button')).find((b) =>
          /Озвучить|Подготовка…|Стоп/.test(b.textContent || "")
        ) as HTMLButtonElement;

      const btn = getMsgTtsBtn();
      expect(btn).toBeTruthy();
      expect(btn.textContent?.trim()).toBe("Озвучить");
      expect(btn.querySelector(".animate-spin")).toBeNull();

      // Click "Озвучить" -> immediately enters loading state with spinner
      act(() => {
        btn.click();
      });
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Подготовка…");
      expect(getMsgTtsBtn().querySelector(".animate-spin")).not.toBeNull();
      expect(getMsgTtsBtn().getAttribute("aria-busy")).toBe("true");

      // Resolve /api/dialogue/tts -> still loading while WAV audio downloads
      resolveTts(
        new Response(
          JSON.stringify({ ok: true, audio_url: "/api/dialogue/voice-clip/c1.wav", tts_synth_ms: 210.5 }),
          {
            status: 200,
            headers: { "Content-Type": "application/json", "X-Tts-Synth-Ms": "210.5" },
          }
        )
      );
      await flushMicrotasks();
      expect(onVoiceCompleted).toHaveBeenCalledTimes(1);
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Подготовка…");

      // Resolve WAV fetch -> playback starts -> switches to "Стоп" without spinner
      resolveWav(
        new Response(new Uint8Array([82, 73, 70, 70]), {
          status: 200,
          headers: { "Content-Type": "audio/wav" },
        })
      );
      await flushMicrotasks();
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Стоп");
      expect(getMsgTtsBtn().querySelector(".animate-spin")).toBeNull();
      expect(getMsgTtsBtn().getAttribute("aria-busy")).toBeNull();

      // Click "Стоп" -> stops playback and returns to "Озвучить"
      act(() => {
        getMsgTtsBtn().click();
      });
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Озвучить");
      expect(MockAudioElement.instances[0].pause).toHaveBeenCalled();
    } finally {
      cleanup();
    }
  });

  it("aborts in-flight TTS request cleanly when clicking Подготовка…", async () => {
    let capturedSignal: AbortSignal | undefined;
    const fetchMock = vi.fn((_url: string, init?: RequestInit) => {
      capturedSignal = init?.signal ?? undefined;
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          reject(new DOMException("Aborted", "AbortError"));
        });
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, cleanup } = renderConsole();
    try {
      const getMsgTtsBtn = () =>
        Array.from(container.querySelectorAll('[role="log"] button')).find((b) =>
          /Озвучить|Подготовка…|Стоп/.test(b.textContent || "")
        ) as HTMLButtonElement;

      act(() => {
        getMsgTtsBtn().click();
      });
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Подготовка…");
      expect(capturedSignal?.aborted).toBe(false);

      // Click again while loading -> aborts fetch and returns to idle with no error banner
      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks();

      expect(capturedSignal?.aborted).toBe(true);
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Озвучить");
      expect(container.textContent).not.toContain("Ошибка воспроизведения");
    } finally {
      cleanup();
    }
  });
});
