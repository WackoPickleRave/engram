// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ConsoleView } from "@/components/ConsoleView";
import { setCachedTtsChunkerSettings, splitTextForTts } from "@/lib/ttsChunker";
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

  const renderWithGain = (gain?: number) => {
    const snap: StatusSnapshot = {
      ...statusSnap,
      voice: {
        ...statusSnap.voice,
        ...(gain !== undefined ? { realtime_output_gain: gain } : {}),
      },
    };
    act(() => {
      root.render(
        <ConsoleView
          statusSnap={snap}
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
  };

  renderWithGain();

  return {
    container,
    rerenderWithOutputGain: renderWithGain,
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
    setCachedTtsChunkerSettings(null);
    MockAudioElement.instances = [];
    vi.stubGlobal("Audio", MockAudioElement);
    vi.stubGlobal("AudioContext", MockAudioContext);
    vi.stubGlobal("URL", {
      createObjectURL: vi.fn(() => "blob:mock-wav"),
      revokeObjectURL: vi.fn(),
    });
  });

  afterEach(() => {
    setCachedTtsChunkerSettings(null);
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
      if (String(url).includes("/api/voice/local-settings")) {
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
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
    const fetchMock = vi.fn((url: string, init?: RequestInit) => {
      if (String(url).includes("/api/voice/local-settings")) {
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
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

  it("splits long messages smartly while keeping short messages and decimals intact", () => {
    expect(splitTextForTts("Привет! Чем помочь?")).toEqual(["Привет! Чем помочь?"]);

    const withDecimals =
      "Да, хорошо, температура сегодня составляет 3,5 градуса и 2.5 м/с, поэтому лучше надеть тёплую куртку перед выходом.";
    expect(splitTextForTts(withDecimals)).toEqual([
      "Да, хорошо, температура сегодня составляет 3,5 градуса и 2.5 м/с,",
      "поэтому лучше надеть тёплую куртку перед выходом.",
    ]);

    const multiSentence =
      "Сегодня отличная погода в Москве, и можно пойти погулять в парке рядом с домом. " +
      "После прогулки мы зайдём в небольшое кафе за свежим кофе и обсудим планы на выходные. " +
      "А вечером спокойно посмотрим новый фильм и отдохнём.";
    const parts = splitTextForTts(multiSentence);
    expect(parts).toEqual([
      "Сегодня отличная погода в Москве,",
      "и можно пойти погулять в парке рядом с домом.",
      "После прогулки мы зайдём в небольшое кафе за свежим кофе и обсудим планы на выходные.",
      "А вечером спокойно посмотрим новый фильм и отдохнём.",
    ]);
  });

  it("respects custom chunker options in splitTextForTts", () => {
    const sample =
      "Да, хорошо, сейчас я проверю статус сервера, а потом расскажу все подробности работы системы.";

    // Aggressive first chunk: >= 10 chars & >= 2 words splits right after "Да, хорошо,"
    expect(
      splitTextForTts(sample, {
        min_first_chars: 10,
        min_first_words: 2,
        min_next_chars: 12,
        clause_split_chars: 80,
        short_message_max_chars: 30,
      })
    ).toEqual([
      "Да, хорошо,",
      "сейчас я проверю статус сервера, а потом расскажу все подробности работы системы.",
    ]);

    // Conservative short_message_max_chars keeps entire message as one chunk
    expect(
      splitTextForTts(sample, {
        short_message_max_chars: 120,
      })
    ).toEqual([sample]);
  });

  it("loads live chunker settings from GET /api/voice/local-settings for web Озвучить", async () => {
    const text =
      "Да, хорошо, сейчас я проверю статус сервера, а потом расскажу все подробности работы системы.";
    const ttsTexts: string[] = [];

    const fetchMock = vi.fn((url: string, init?: RequestInit) => {
      if (String(url).includes("/api/voice/local-settings")) {
        return Promise.resolve(
          new Response(
            JSON.stringify({
              ok: true,
              settings: {
                tts: {
                  chunker: {
                    min_first_chars: 10,
                    min_first_words: 2,
                    min_next_chars: 12,
                    clause_split_chars: 80,
                    short_message_max_chars: 30,
                  },
                },
              },
            }),
            { status: 200, headers: { "Content-Type": "application/json" } }
          )
        );
      }
      if (String(url).includes("/api/dialogue/tts")) {
        const body = JSON.parse(String(init?.body || "{}")) as { text: string };
        ttsTexts.push(body.text);
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true, audio_url: "/api/tts/live.wav" }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
      return Promise.resolve(
        new Response(new Uint8Array([82, 73, 70, 70]), {
          status: 200,
          headers: { "Content-Type": "audio/wav" },
        })
      );
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, cleanup } = renderConsole({
      transcript: [
        {
          id: "msg-custom-chunker",
          role: "assistant",
          text,
          timestamp: "2026-12-24T12:00:00Z",
        },
      ],
    });
    try {
      await flushMicrotasks();
      const btn = Array.from(container.querySelectorAll('[role="log"] button')).find((b) =>
        /Озвучить/.test(b.textContent || "")
      ) as HTMLButtonElement;
      act(() => {
        btn.click();
      });
      await flushMicrotasks(10);
      expect(ttsTexts[0]).toBe("Да, хорошо,");
    } finally {
      cleanup();
    }
  });

  it("continuously prefetches chunks sequentially while chunk 0 is still playing", async () => {
    const longText =
      "Сегодня отличная погода в Москве, и можно пойти погулять в парке рядом с домом. " +
      "После прогулки мы зайдём в небольшое кафе за свежим кофе и обсудим планы на выходные. " +
      "А вечером спокойно посмотрим новый фильм и отдохнём.";
    const expectedChunks = splitTextForTts(longText);
    expect(expectedChunks.length).toBeGreaterThanOrEqual(3);

    const ttsPosts: Array<{ text: string; resolve: (res: Response) => void }> = [];
    const wavGets: Array<{ url: string; resolve: (res: Response) => void }> = [];

    const fetchMock = vi.fn((url: string, init?: RequestInit) => {
      if (String(url).includes("/api/voice/local-settings")) {
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
      if (String(url).includes("/api/dialogue/tts")) {
        const body = JSON.parse(String(init?.body || "{}")) as { text: string };
        return new Promise<Response>((resolve) => {
          ttsPosts.push({ text: body.text, resolve });
        });
      }
      return new Promise<Response>((resolve) => {
        wavGets.push({ url: String(url), resolve });
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, cleanup } = renderConsole({
      transcript: [
        {
          id: "msg-long",
          role: "assistant",
          text: longText,
          timestamp: "2026-12-24T12:00:00Z",
        },
      ],
    });

    try {
      const getMsgTtsBtn = () =>
        Array.from(container.querySelectorAll('[role="log"] button')).find((b) =>
          /Озвучить|Подготовка…|Стоп/.test(b.textContent || "")
        ) as HTMLButtonElement;

      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks();

      // Only chunk 0 requested so far while loading
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Подготовка…");
      expect(ttsPosts).toHaveLength(1);
      expect(ttsPosts[0].text).toBe(expectedChunks[0]);

      // Resolve chunk 0 TTS + WAV -> switches to Стоп & immediately prefetches chunk 1
      ttsPosts[0].resolve(
        new Response(JSON.stringify({ ok: true, audio_url: "/api/tts/c0.wav" }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        })
      );
      await flushMicrotasks();
      expect(wavGets).toHaveLength(1);
      wavGets[0].resolve(
        new Response(new Uint8Array([82, 73, 70, 70]), {
          status: 200,
          headers: { "Content-Type": "audio/wav" },
        })
      );
      await flushMicrotasks();

      expect(getMsgTtsBtn().textContent?.trim()).toBe("Стоп");
      expect(ttsPosts).toHaveLength(2);
      expect(ttsPosts[1].text).toBe(expectedChunks[1]);

      // Resolve prefetched chunk 1 while chunk 0 is still playing -> chunk 2 immediately starts fetching
      ttsPosts[1].resolve(
        new Response(JSON.stringify({ ok: true, audio_url: "/api/tts/c1.wav" }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        })
      );
      await flushMicrotasks();
      expect(wavGets).toHaveLength(2);
      // Sequential producer: chunk 2 must not start until chunk 1 WAV finishes
      expect(ttsPosts).toHaveLength(2);
      wavGets[1].resolve(
        new Response(new Uint8Array([82, 73, 70, 71]), {
          status: 200,
          headers: { "Content-Type": "audio/wav" },
        })
      );
      await flushMicrotasks();

      // Chunk 2 starts fetching immediately even though chunk 0 has not ended yet
      expect(ttsPosts).toHaveLength(3);
      expect(ttsPosts[2].text).toBe(expectedChunks[2]);

      // Resolve remaining chunks sequentially while chunk 0 is still playing
      for (let idx = 2; idx < expectedChunks.length; idx++) {
        ttsPosts[idx].resolve(
          new Response(JSON.stringify({ ok: true, audio_url: `/api/tts/c${idx}.wav` }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
        await flushMicrotasks();
        wavGets[idx].resolve(
          new Response(new Uint8Array([82, 73, 70, 70 + idx]), {
            status: 200,
            headers: { "Content-Type": "audio/wav" },
          })
        );
        await flushMicrotasks();
      }
      expect(ttsPosts).toHaveLength(expectedChunks.length);

      // Advance playback through every chunk in order until idle
      const audioEl = MockAudioElement.instances[0];
      for (let idx = 0; idx < expectedChunks.length; idx++) {
        expect(getMsgTtsBtn().textContent?.trim()).toBe("Стоп");
        act(() => {
          audioEl.onended?.();
        });
        await flushMicrotasks();
      }
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Озвучить");
    } finally {
      cleanup();
    }
  });

  it("aborts in-flight chunk 2 prefetch cleanly when clicking Стоп during chunk 1", async () => {
    const longText =
      "Сегодня отличная погода в Москве, и можно пойти погулять в парке рядом с домом. " +
      "После прогулки мы зайдём в небольшое кафе за свежим кофе и обсудим планы на выходные.";

    let prefetchSignal: AbortSignal | undefined;
    let postCount = 0;

    const fetchMock = vi.fn((url: string, init?: RequestInit) => {
      if (String(url).includes("/api/voice/local-settings")) {
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
      if (String(url).includes("/api/dialogue/tts")) {
        postCount += 1;
        if (postCount === 1) {
          return Promise.resolve(
            new Response(JSON.stringify({ ok: true, audio_url: "/api/tts/c0.wav" }), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            })
          );
        }
        prefetchSignal = init?.signal ?? undefined;
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener("abort", () => {
            reject(new DOMException("Aborted", "AbortError"));
          });
        });
      }
      return Promise.resolve(
        new Response(new Uint8Array([82, 73, 70, 70]), {
          status: 200,
          headers: { "Content-Type": "audio/wav" },
        })
      );
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, cleanup } = renderConsole({
      transcript: [
        {
          id: "msg-stop",
          role: "assistant",
          text: longText,
          timestamp: "2026-12-24T12:00:00Z",
        },
      ],
    });

    try {
      const getMsgTtsBtn = () =>
        Array.from(container.querySelectorAll('[role="log"] button')).find((b) =>
          /Озвучить|Подготовка…|Стоп/.test(b.textContent || "")
        ) as HTMLButtonElement;

      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks(12);

      // Chunk 1 is playing and chunk 2 is prefetching
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Стоп");
      expect(postCount).toBe(2);
      expect(prefetchSignal?.aborted).toBe(false);

      // Click Стоп -> pauses audio, aborts chunk 2 prefetch, returns to idle without error
      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks(10);

      expect(MockAudioElement.instances[0].pause).toHaveBeenCalled();
      expect(prefetchSignal?.aborted).toBe(true);
      expect(postCount).toBe(2);
      expect(getMsgTtsBtn().textContent?.trim()).toBe("Озвучить");
      expect(container.textContent).not.toContain("Ошибка воспроизведения");
    } finally {
      cleanup();
    }
  });

  it("re-synthesizes TTS clip instead of replaying cached WAV after realtime_output_gain changes", async () => {
    let postCount = 0;
    const fetchMock = vi.fn((url: string) => {
      if (String(url).includes("/api/voice/local-settings")) {
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
      if (String(url).includes("/api/dialogue/tts")) {
        postCount += 1;
        return Promise.resolve(
          new Response(JSON.stringify({ ok: true, audio_url: `/api/tts/gain-${postCount}.wav` }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          })
        );
      }
      return Promise.resolve(
        new Response(new Uint8Array([82, 73, 70, 70]), {
          status: 200,
          headers: { "Content-Type": "audio/wav" },
        })
      );
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, rerenderWithOutputGain, cleanup } = renderConsole({
      transcript: [
        {
          id: "msg-gain",
          role: "assistant",
          text: "Проверка громкости.",
          timestamp: "2026-12-25T10:00:00Z",
        },
      ],
    });

    try {
      rerenderWithOutputGain(3.0);
      const getMsgTtsBtn = () =>
        Array.from(container.querySelectorAll('[role="log"] button')).find((b) =>
          /Озвучить|Подготовка…|Стоп/.test(b.textContent || "")
        ) as HTMLButtonElement;

      // 1st click at 3.0x -> synthesizes clip #1
      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks(12);
      expect(postCount).toBe(1);
      act(() => {
        MockAudioElement.instances[0].onended?.();
      });
      await flushMicrotasks(8);

      // 2nd click at same 3.0x -> reuses cached clip #1
      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks(12);
      expect(postCount).toBe(1);
      act(() => {
        MockAudioElement.instances[0].onended?.();
      });
      await flushMicrotasks(8);

      // Output gain changes to 7.0x -> must re-synthesize clip #2 at new volume
      rerenderWithOutputGain(7.0);
      act(() => {
        getMsgTtsBtn().click();
      });
      await flushMicrotasks(12);
      expect(postCount).toBe(2);
    } finally {
      cleanup();
    }
  });

  it("renders centered horizontal Новый тред separator without counting it as a turn or showing empty state", () => {
    const { container, cleanup } = renderConsole({
      statusSnap: {
        dialogue: {
          voice_thread_id: "thr_active_empty",
          thread_turns: 0,
          thread_effective_tokens: 0,
        },
        voice: {
          pipeline_mode: "local",
          vad_backend: "silero",
          stt_engine: "gigaam",
          tts_engine: "supertonic",
        },
      },
      transcript: [
        {
          id: "old-u1",
          role: "user",
          text: "Какая завтра погода?",
          timestamp: "2026-12-25T09:00:00Z",
        },
        {
          id: "old-a1",
          role: "assistant",
          text: "Завтра будет солнечно.",
          timestamp: "2026-12-25T09:00:02Z",
        },
        {
          id: "divider-thr_active_empty",
          role: "system",
          kind: "thread_divider",
          text: "Новый тред",
          timestamp: "2026-12-25T13:05:00Z",
        },
      ],
    });

    try {
      const separators = container.querySelectorAll('[role="log"] [role="separator"]');
      expect(separators).toHaveLength(1);
      expect(separators[0].getAttribute("aria-label")).toBe("Новый тред");
      expect(separators[0].textContent?.trim()).toBe("Новый тред");
      // Historical messages remain visible and empty-state placeholder is hidden
      expect(container.textContent).toContain("Какая завтра погода?");
      expect(container.textContent).toContain("Завтра будет солнечно.");
      expect(container.textContent).not.toContain("Диалог пока пуст");
      // Active thread turn badge stays 0 ход. (divider does not inflate turn count)
      expect(container.textContent).toContain("0 ход.");
      // Divider does not render a TTS button
      const ttsBtns = Array.from(container.querySelectorAll('[role="log"] button')).filter((b) =>
        /Озвучить/.test(b.textContent || "")
      );
      expect(ttsBtns).toHaveLength(1);
    } finally {
      cleanup();
    }
  });
});
