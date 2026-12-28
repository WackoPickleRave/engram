// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Input } from "@/andeus";
import { SystemView } from "@/components/SystemView";
import type { StatusSnapshot, VoiceLocalSettings } from "@/types/engram";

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

function setSelectValue(select: HTMLSelectElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")?.set;
  act(() => {
    setter?.call(select, value);
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function clickSliderAtRatio(container: HTMLElement, labelText: string, ratio: number) {
  const labelSpan = Array.from(container.querySelectorAll("span")).find(
    (el) => el.textContent?.trim() === labelText
  );
  expect(labelSpan, `Slider label "${labelText}" not found`).toBeTruthy();
  const sliderRoot = labelSpan!.parentElement!.parentElement!;
  const track = sliderRoot.firstElementChild as HTMLElement;
  expect(track).toBeTruthy();
  track.getBoundingClientRect = () =>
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
  act(() => {
    track.dispatchEvent(
      new MouseEvent("pointerdown", { bubbles: true, clientX: Math.round(200 * ratio) })
    );
    window.dispatchEvent(new MouseEvent("pointerup", { bubbles: true }));
  });
}

function makeStatus(pipeline_mode: "local" | "realtime"): StatusSnapshot {
  return {
    station: { connected: true },
    voice: {
      pipeline_mode,
      realtime_configured: true,
      realtime_status: pipeline_mode === "realtime" ? "connected" : "inactive",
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

const INITIAL_SETTINGS: VoiceLocalSettings = {
  vad: {
    threshold: 0.5,
    min_speech_ms: 150,
    silence_end_ms: 700,
    no_speech_timeout_sec: 6.0,
    max_utterance_sec: 45.0,
  },
  stt: {
    engine: "gigaam_onnx",
    model: "v4_e2e_ctc",
    quantization: "int8",
  },
  tts: {
    engine: "supertonic",
    voice: "F1",
    speaker: "baya",
    speed: 1.05,
    steps: 5,
    sample_rate: 24000,
    normalization: "tts",
    chunker: {
      min_first_chars: 28,
      min_first_words: 4,
      min_next_chars: 12,
      clause_split_chars: 80,
      short_message_max_chars: 60,
    },
    silence_trim: {
      threshold: 0.008,
      lead_pad_ms: 30,
      trail_pad_ms: 50,
      fade_ms: 5,
    },
  },
};

describe("SystemView local voice settings (VAD, STT, TTS)", () => {
  let fetchMock: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    mockDesktopMatchMedia();
    window.scrollTo = vi.fn();
    fetchMock = vi.fn().mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/voice/local-settings" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, settings: INITIAL_SETTINGS }),
        };
      }
      if (url === "/api/voice/local-settings" && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body));
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            settings: parsed,
            restart_required: false,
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

  it("hides local VAD/STT/TTS card when pipeline_mode is realtime", async () => {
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
        onRefreshStatus={vi.fn()}
      />
    );
    try {
      await act(async () => {
        await Promise.resolve();
      });
      expect(container.textContent).not.toContain("Локальная речь (VAD, STT и TTS)");
      expect(container.textContent).not.toContain("Порог уверенности VAD");
    } finally {
      cleanup();
    }
  });

  it("renders local VAD/STT/TTS controls in local mode and POSTs updated JSON on Save", async () => {
    const onRefreshStatus = vi.fn();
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
        onRefreshStatus={onRefreshStatus}
      />
    );
    try {
      await act(async () => {
        await Promise.resolve();
      });

      expect(container.textContent).toContain("Локальная речь (VAD, STT и TTS)");
      expect(container.textContent).toContain("Порог уверенности VAD");

      // Change VAD threshold from 0.50 -> 0.70 (ratio = (0.70 - 0.05) / (0.95 - 0.05) = 0.65 / 0.90)
      clickSliderAtRatio(container, "Порог уверенности VAD", 0.65 / 0.9);

      // Change TTS voice from F1 -> M3
      const voiceSelect = Array.from(container.querySelectorAll<HTMLLabelElement>("label"))
        .find((l) => l.textContent?.includes("Голос"))
        ?.querySelector<HTMLSelectElement>("select");
      expect(voiceSelect).toBeTruthy();
      setSelectValue(voiceSelect!, "M3");

      // Change TTS normalization from tts -> chat_and_tts
      const normSelect = Array.from(container.querySelectorAll<HTMLLabelElement>("label"))
        .find((l) => l.textContent?.includes("Нормализация текста"))
        ?.querySelector<HTMLSelectElement>("select");
      expect(normSelect).toBeTruthy();
      const normLabels = Array.from(normSelect!.options).map((o) => o.textContent);
      expect(normLabels).toEqual([
        "Не делать нормализацию",
        "Делать для TTS",
        "Делать и в чате и для TTS",
      ]);
      setSelectValue(normSelect!, "chat_and_tts");

      // Change TTS speed from 1.05 -> 1.35 (ratio = (1.35 - 0.70) / (2.00 - 0.70) = 0.5)
      clickSliderAtRatio(container, "Скорость", 0.5);

      // Change TTS steps from 5 -> 10 (ratio = (10 - 1) / (20 - 1) = 9/19)
      clickSliderAtRatio(container, "Шаги качества", 9 / 19);

      // Verify & edit TTS chunker and silence trim controls in the same row
      expect(container.textContent).toContain("Буфер, нарезка и обрезка тишины TTS");
      const findNumberInput = (labelText: string) =>
        Array.from(container.querySelectorAll<HTMLLabelElement>("label"))
          .find((l) => l.textContent?.includes(labelText))
          ?.querySelector<HTMLInputElement>("input");
      const firstCharsInput = findNumberInput("1-й кусок (симв.)");
      const firstWordsInput = findNumberInput("1-й кусок (слов)");
      const nextCharsInput = findNumberInput("След. куски (симв.)");
      const clauseSplitInput = findNumberInput("Разрыв фразы (симв.)");
      const shortMsgInput = findNumberInput("Без нарезки до (симв.)");
      const leadPadInput = findNumberInput("Тишина нач. (мс)");
      const trailPadInput = findNumberInput("Тишина кон. (мс)");
      const fadeInput = findNumberInput("Fade (мс)");
      const thresholdInput = findNumberInput("Порог тишины");
      expect(firstCharsInput?.value).toBe("28");
      expect(firstWordsInput?.value).toBe("4");
      expect(nextCharsInput?.value).toBe("12");
      expect(clauseSplitInput?.value).toBe("80");
      expect(shortMsgInput?.value).toBe("60");
      expect(leadPadInput?.value).toBe("30");
      expect(trailPadInput?.value).toBe("50");
      expect(fadeInput?.value).toBe("5");
      expect(thresholdInput?.value).toBe("0.008");
      // Same row container
      expect(leadPadInput?.closest("label")?.parentElement).toBe(
        firstCharsInput?.closest("label")?.parentElement
      );
      setInputValue(firstCharsInput!, "20");
      setInputValue(firstWordsInput!, "3");
      setInputValue(nextCharsInput!, "16");
      setInputValue(clauseSplitInput!, "100");
      setInputValue(shortMsgInput!, "45");
      setInputValue(leadPadInput!, "15");
      setInputValue(trailPadInput!, "30");
      setInputValue(fadeInput!, "8");
      setInputValue(thresholdInput!, "0.012");

      const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent?.trim() === "Сохранить"
      );
      expect(saveBtn).toBeTruthy();

      await act(async () => {
        saveBtn!.click();
      });

      const postCall = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/voice/local-settings" && init?.method === "POST"
      );
      expect(postCall).toBeTruthy();
      expect(JSON.parse(String(postCall![1].body))).toEqual({
        vad: {
          threshold: 0.7,
          min_speech_ms: 150,
          silence_end_ms: 700,
          no_speech_timeout_sec: 6,
          max_utterance_sec: 45,
        },
        stt: {
          engine: "gigaam_onnx",
          model: "v4_e2e_ctc",
          quantization: "int8",
        },
        tts: {
          engine: "supertonic",
          voice: "M3",
          speaker: "baya",
          speed: 1.35,
          steps: 10,
          sample_rate: 24000,
          normalization: "chat_and_tts",
          chunker: {
            min_first_chars: 20,
            min_first_words: 3,
            min_next_chars: 16,
            clause_split_chars: 100,
            short_message_max_chars: 45,
          },
          silence_trim: {
            threshold: 0.012,
            lead_pad_ms: 15,
            trail_pad_ms: 30,
            fade_ms: 8,
          },
        },
      });

      expect(container.textContent).toContain("Сохранено в engram.yaml и применено сразу.");
      expect(container.textContent).not.toContain("перезапустите engram-ml-worker");
      expect(onRefreshStatus).toHaveBeenCalled();
    } finally {
      cleanup();
    }
  });

  it("shows restart hint and reload_error when ml-worker reload fails", async () => {
    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/voice/local-settings" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, settings: INITIAL_SETTINGS }),
        };
      }
      if (url === "/api/voice/local-settings" && init?.method === "POST") {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            settings: INITIAL_SETTINGS,
            restart_required: true,
            applied_live: true,
            reload_error: "ml-worker unreachable",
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
      const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent?.trim() === "Сохранить"
      );
      expect(saveBtn).toBeTruthy();
      await act(async () => {
        saveBtn!.click();
      });
      expect(container.textContent).toContain("перезапустите engram-ml-worker");
      expect(container.textContent).toContain("ml-worker unreachable");
    } finally {
      cleanup();
    }
  });

  it("allows clearing local voice numeric inputs, shows required-field error, blocks Save, and submits once valid", async () => {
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

      const findNumberInput = (labelText: string) =>
        Array.from(container.querySelectorAll<HTMLLabelElement>("label"))
          .find((l) => l.textContent?.includes(labelText))
          ?.querySelector<HTMLInputElement>("input");

      const firstCharsInput = findNumberInput("1-й кусок (симв.)")!;
      const thresholdInput = findNumberInput("Порог тишины")!;
      const minSpeechInput = findNumberInput("Мин. длительность речи (мс)")!;
      const fadeInput = findNumberInput("Fade (мс)")!;
      const saveBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find(
        (b) => b.textContent?.trim() === "Сохранить"
      )!;
      const form = firstCharsInput.closest("form")!;

      expect(firstCharsInput.value).toBe("28");
      expect(thresholdInput.value).toBe("0.008");
      expect(minSpeechInput.value).toBe("150");
      expect(saveBtn.disabled).toBe(false);

      // Clear three numeric fields across chunker, silence trim, and VAD
      setInputValue(firstCharsInput, "");
      setInputValue(thresholdInput, "");
      setInputValue(minSpeechInput, "");

      for (const input of [firstCharsInput, thresholdInput, minSpeechInput]) {
        expect(input.value).toBe("");
        expect(input.getAttribute("aria-invalid")).toBe("true");
        const errId = input.getAttribute("aria-describedby");
        expect(errId).toBeTruthy();
        const errEl = document.getElementById(errId!);
        expect(errEl?.getAttribute("role")).toBe("alert");
        expect(errEl?.textContent).toBe("Обязательное поле");
      }

      expect(saveBtn.disabled).toBe(true);

      // Clicking Save or submitting the form directly must NOT fire a POST
      await act(async () => {
        saveBtn.click();
        form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      });
      expect(
        fetchMock.mock.calls.some(
          ([url, init]) => url === "/api/voice/local-settings" && init?.method === "POST"
        )
      ).toBe(false);

      // Refilling only one field clears its error, but Save stays disabled while others are empty
      setInputValue(firstCharsInput, "24");
      expect(firstCharsInput.getAttribute("aria-invalid")).toBeNull();
      expect(firstCharsInput.getAttribute("aria-describedby")).toBeNull();
      expect(saveBtn.disabled).toBe(true);

      // Refill remaining fields (including decimal and 0)
      setInputValue(thresholdInput, "0.012");
      setInputValue(minSpeechInput, "180");
      setInputValue(fadeInput, "0");

      expect(thresholdInput.getAttribute("aria-invalid")).toBeNull();
      expect(minSpeechInput.getAttribute("aria-invalid")).toBeNull();
      expect(fadeInput.getAttribute("aria-invalid")).toBeNull();
      expect(saveBtn.disabled).toBe(false);

      await act(async () => {
        saveBtn.click();
      });

      const postCall = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/voice/local-settings" && init?.method === "POST"
      );
      expect(postCall).toBeTruthy();
      const body = JSON.parse(String(postCall![1].body));
      expect(body.vad.min_speech_ms).toBe(180);
      expect(body.tts.chunker.min_first_chars).toBe(24);
      expect(body.tts.silence_trim.threshold).toBe(0.012);
      expect(body.tts.silence_trim.fade_ms).toBe(0);
    } finally {
      cleanup();
    }
  });

  it("allows clearing dialogue base window input, blocks auto-save while empty, and saves when valid", async () => {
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

      const label = Array.from(container.querySelectorAll<HTMLLabelElement>("label")).find((l) =>
        l.textContent?.includes("Базовое окно (сек)")
      )!;
      const baseSecInput = document.getElementById(label.htmlFor) as HTMLInputElement;
      expect(baseSecInput).toBeTruthy();
      expect(baseSecInput.value).toBe("4");

      setInputValue(baseSecInput, "");
      expect(baseSecInput.value).toBe("");
      expect(baseSecInput.getAttribute("aria-invalid")).toBe("true");
      const errId = baseSecInput.getAttribute("aria-describedby");
      expect(errId).toBeTruthy();
      const errEl = document.getElementById(errId!);
      expect(errEl?.getAttribute("role")).toBe("alert");
      expect(errEl?.textContent).toBe("Обязательное поле");

      expect(
        fetchMock.mock.calls.some(
          ([url, init]) => url === "/api/dialogue/settings" && init?.method === "POST"
        )
      ).toBe(false);

      setInputValue(baseSecInput, "5.5");
      expect(baseSecInput.getAttribute("aria-invalid")).toBeNull();
      expect(baseSecInput.getAttribute("aria-describedby")).toBeNull();

      const postCall = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/dialogue/settings" && init?.method === "POST"
      );
      expect(postCall).toBeTruthy();
      expect(JSON.parse(String(postCall![1].body)).follow_up_base_sec).toBe(5.5);
    } finally {
      cleanup();
    }
  });

  it("exposes accessible error state on Andeus Input even without label or hint", () => {
    const { container, cleanup } = renderNode(
      <Input value="" onChange={vi.fn()} error="Обязательное поле" />
    );
    try {
      const input = container.querySelector<HTMLInputElement>("input")!;
      expect(input.getAttribute("aria-invalid")).toBe("true");
      const errId = input.getAttribute("aria-describedby");
      expect(errId).toBeTruthy();
      const errEl = document.getElementById(errId!);
      expect(errEl?.getAttribute("role")).toBe("alert");
      expect(errEl?.textContent).toBe("Обязательное поле");
    } finally {
      cleanup();
    }
  });

  it("validates and saves dialogue timing and media audio numeric settings", async () => {
    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/dialogue/settings" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            settings: {
              mode: "continuous",
              follow_up_min_sec: 3,
              follow_up_base_sec: 4,
              follow_up_ask_bonus_sec: 3,
              follow_up_max_sec: 8,
              follow_up_vad_threshold: 0.55,
              follow_up_vad_min_speech_ms: 220,
              closing_ack_mode: "brief",
              approval_timeout_sec: 18,
              notify_idle_silence_sec: 2.0,
              notify_coalesce_window_sec: 10,
            },
          }),
        };
      }
      if (url === "/api/media/playback-mode" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({
            ok: true,
            mode: "link",
            browser_music_service: "youtube_music",
            duck_volume: 25,
            radio_fixed_gain_db: -8.5,
          }),
        };
      }
      if (init?.method === "POST") {
        const parsed = JSON.parse(String(init.body));
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () =>
            url === "/api/dialogue/settings"
              ? { ok: true, settings: parsed }
              : { ok: true, ...parsed },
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

      const findInput = (labelText: string) =>
        Array.from(container.querySelectorAll<HTMLLabelElement>("label"))
          .find((l) => l.textContent?.includes(labelText))
          ?.querySelector<HTMLInputElement>("input")!;

      const approvalInput = findInput("Таймаут подтверждения (с)");
      const notifyIdleInput = findInput("Пауза тишины уведомл. (с)");
      const notifyCoalesceInput = findInput("Окно объединения (с)");
      const duckInput = findInput("Приглушение при голосе (%)");
      const radioGainInput = findInput("Усиление радио MA (дБ)");

      // Fallback DEFAULT_VOICE_LOCAL sync (when /api/voice/local-settings returns no settings)
      expect(findInput("Пауза конца фразы (мс)").value).toBe("900");
      expect(container.textContent).toContain("0.45");

      expect(approvalInput.value).toBe("18");
      expect(notifyIdleInput.value).toBe("2");
      expect(notifyCoalesceInput.value).toBe("10");
      expect(duckInput.value).toBe("25");
      expect(radioGainInput.value).toBe("-8.5");

      // Out-of-range dialogue value disables form submit
      const dlgSubmit = approvalInput.closest("form")!.querySelector<HTMLButtonElement>('button[type="submit"]')!;
      setInputValue(approvalInput, "3");
      expect(approvalInput.getAttribute("aria-invalid")).toBe("true");
      expect(dlgSubmit.disabled).toBe(true);

      setInputValue(approvalInput, "30");
      setInputValue(notifyIdleInput, "2.5");
      setInputValue(notifyCoalesceInput, "0");
      expect(dlgSubmit.disabled).toBe(false);

      await act(async () => {
        dlgSubmit.click();
      });
      const dlgPost = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/dialogue/settings" && init?.method === "POST"
      );
      expect(dlgPost).toBeTruthy();
      expect(JSON.parse(String(dlgPost![1].body))).toEqual({
        approval_timeout_sec: 30,
        notify_idle_silence_sec: 2.5,
        notify_coalesce_window_sec: 0,
      });

      // Invalid integer/range on media audio disables submit
      const mediaSubmit = duckInput.closest("form")!.querySelector<HTMLButtonElement>('button[type="submit"]')!;
      setInputValue(duckInput, "20.5");
      expect(duckInput.getAttribute("aria-invalid")).toBe("true");
      expect(mediaSubmit.disabled).toBe(true);

      setInputValue(duckInput, "40");
      setInputValue(radioGainInput, "-12.5");
      expect(mediaSubmit.disabled).toBe(false);

      await act(async () => {
        mediaSubmit.click();
      });
      const mediaPost = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/media/playback-mode" && init?.method === "POST"
      );
      expect(mediaPost).toBeTruthy();
      expect(JSON.parse(String(mediaPost![1].body))).toEqual({
        duck_volume: 40,
        radio_fixed_gain_db: -12.5,
      });
    } finally {
      cleanup();
    }
  });

  it("loads, validates, and saves opencode.tool_progress_feedback_sec in OpenCode card", async () => {
    fetchMock.mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/api/opencode/settings" && (!init?.method || init.method === "GET")) {
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, settings: { tool_progress_feedback_sec: 4.5 } }),
        };
      }
      if (url === "/api/opencode/settings" && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body));
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "content-type": "application/json" }),
          json: async () => ({ ok: true, settings: parsed }),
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
        initialSubTab="services_account"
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

      const progressInput = Array.from(container.querySelectorAll<HTMLLabelElement>("label"))
        .find((l) => l.textContent?.includes("Задержка статуса инструмента (с)"))
        ?.querySelector<HTMLInputElement>("input")!;
      expect(progressInput).toBeTruthy();
      expect(progressInput.value).toBe("4.5");

      const submitBtn = progressInput.closest("form")!.querySelector<HTMLButtonElement>('button[type="submit"]')!;
      setInputValue(progressInput, "20");
      expect(progressInput.getAttribute("aria-invalid")).toBe("true");
      expect(submitBtn.disabled).toBe(true);

      setInputValue(progressInput, "6.5");
      expect(submitBtn.disabled).toBe(false);

      await act(async () => {
        submitBtn.click();
      });
      const ocPost = fetchMock.mock.calls.find(
        ([url, init]) => url === "/api/opencode/settings" && init?.method === "POST"
      );
      expect(ocPost).toBeTruthy();
      expect(JSON.parse(String(ocPost![1].body))).toEqual({
        tool_progress_feedback_sec: 6.5,
      });
    } finally {
      cleanup();
    }
  });
});
