// @vitest-environment jsdom
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { VoiceCallPanel } from "@/components/VoiceCallPanel";
import { useWebVoiceChat } from "@/hooks/useWebVoiceChat";

(globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;

// ---------------------------------------------------------------------------
// Deterministic browser media / WebSocket / AudioContext mocks
// ---------------------------------------------------------------------------

class MockWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: MockWebSocket[] = [];

  readonly url: string;
  binaryType: BinaryType = "blob";
  readyState: number = MockWebSocket.CONNECTING;
  sent: Array<string | ArrayBuffer> = [];
  closeCalls = 0;

  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  onclose: ((ev: CloseEvent) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    MockWebSocket.instances.push(this);
  }

  send(data: string | ArrayBuffer) {
    if (this.readyState !== MockWebSocket.OPEN) {
      throw new Error("WebSocket is not open");
    }
    this.sent.push(data);
  }

  close(code = 1000) {
    this.closeCalls += 1;
    this.readyState = MockWebSocket.CLOSED;
    this.onclose?.({ code } as CloseEvent);
  }

  simulateOpen() {
    this.readyState = MockWebSocket.OPEN;
    this.onopen?.(new Event("open"));
  }

  simulateJson(payload: Record<string, unknown>) {
    this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent);
  }

  simulateBinary(buf: ArrayBuffer) {
    this.onmessage?.({ data: buf } as MessageEvent);
  }

  sentJson(): Array<Record<string, unknown>> {
    return this.sent
      .filter((x): x is string => typeof x === "string")
      .map((s) => JSON.parse(s) as Record<string, unknown>);
  }

  sentBinary(): ArrayBuffer[] {
    return this.sent.filter((x): x is ArrayBuffer => x instanceof ArrayBuffer);
  }
}

interface MockTrack {
  stop: ReturnType<typeof vi.fn>;
}

interface MockStream {
  tracks: MockTrack[];
  getTracks: () => MockTrack[];
}

function createMockStream(): MockStream {
  const tracks: MockTrack[] = [{ stop: vi.fn() }];
  return { tracks, getTracks: () => tracks };
}

interface MockBufferSourceNode {
  buffer: { duration: number } | null;
  onended: (() => void) | null;
  connect: ReturnType<typeof vi.fn>;
  disconnect: ReturnType<typeof vi.fn>;
  start: ReturnType<typeof vi.fn>;
  stop: ReturnType<typeof vi.fn>;
}

interface MockScriptNode {
  onaudioprocess: ((ev: { inputBuffer: { getChannelData: (ch: number) => Float32Array } }) => void) | null;
  connect: ReturnType<typeof vi.fn>;
  disconnect: ReturnType<typeof vi.fn>;
}

interface MockAudioWorkletNodeInstance {
  port: { onmessage: ((ev: { data: unknown }) => void) | null };
  connect: ReturnType<typeof vi.fn>;
  disconnect: ReturnType<typeof vi.fn>;
}

interface MockGainNode {
  gain: {
    value: number;
    cancelScheduledValues: ReturnType<typeof vi.fn>;
    setTargetAtTime: ReturnType<typeof vi.fn>;
  };
  connect: ReturnType<typeof vi.fn>;
  disconnect: ReturnType<typeof vi.fn>;
}

interface MockAudioEnv {
  contexts: MockAudioContext[];
  audioElements: MockAudioElement[];
  bufferSources: MockBufferSourceNode[];
  gainNodes: MockGainNode[];
  scriptNodes: MockScriptNode[];
  workletNodes: MockAudioWorkletNodeInstance[];
  enableWorklet: boolean;
  addModuleImpl: ((url: string) => Promise<void>) | null;
  addModuleCalls: number;
  throwOnCreateSource: Error | null;
}

let audioEnv: MockAudioEnv;

class MockAudioContext {
  state: "suspended" | "running" | "closed" = "suspended";
  sampleRate = 16000;
  currentTime = 1.0;
  destination = {};
  audioWorklet?: { addModule: (url: string) => Promise<void> };

  resume = vi.fn(async () => {
    this.state = "running";
  });

  close = vi.fn(async () => {
    this.state = "closed";
  });

  constructor() {
    if (audioEnv.enableWorklet) {
      this.audioWorklet = {
        addModule: vi.fn((url: string) => {
          audioEnv.addModuleCalls += 1;
          return audioEnv.addModuleImpl ? audioEnv.addModuleImpl(url) : Promise.resolve();
        }),
      };
    }
    audioEnv.contexts.push(this);
  }

  createMediaStreamSource = vi.fn(() => {
    if (audioEnv.throwOnCreateSource) {
      throw audioEnv.throwOnCreateSource;
    }
    return { connect: vi.fn(), disconnect: vi.fn() };
  });

  createGain = vi.fn(() => {
    const gainParam = {
      value: 1,
      cancelScheduledValues: vi.fn(),
      setTargetAtTime: vi.fn((target: number) => {
        gainParam.value = target;
      }),
    };
    const node: MockGainNode = {
      gain: gainParam,
      connect: vi.fn(),
      disconnect: vi.fn(),
    };
    audioEnv.gainNodes.push(node);
    return node;
  });

  createScriptProcessor = vi.fn(() => {
    const node: MockScriptNode = {
      onaudioprocess: null,
      connect: vi.fn(),
      disconnect: vi.fn(),
    };
    audioEnv.scriptNodes.push(node);
    return node;
  });

  createBuffer = vi.fn((_channels: number, length: number, sampleRate: number) => ({
    duration: length / sampleRate,
    copyToChannel: vi.fn(),
  }));

  createBufferSource = vi.fn(() => {
    const src: MockBufferSourceNode = {
      buffer: null,
      onended: null,
      connect: vi.fn(),
      disconnect: vi.fn(),
      start: vi.fn(),
      stop: vi.fn(),
    };
    audioEnv.bufferSources.push(src);
    return src;
  });
}

class MockAudioWorkletNode implements MockAudioWorkletNodeInstance {
  port: { onmessage: ((ev: { data: unknown }) => void) | null } = { onmessage: null };
  connect = vi.fn();
  disconnect = vi.fn();

  constructor(_ctx: unknown, _name: string) {
    audioEnv.workletNodes.push(this);
  }
}

class MockAudioElement {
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
    audioEnv.audioElements.push(this);
  }
}

// ---------------------------------------------------------------------------
// Test harness matching ConsoleView wiring
// ---------------------------------------------------------------------------

function VoicePttHarness({
  disabled = false,
  onCompleted,
  onRoleButtonKeyDown,
}: {
  disabled?: boolean;
  onCompleted?: () => void;
  onRoleButtonKeyDown?: (e: React.KeyboardEvent<HTMLDivElement>) => void;
}) {
  const voice = useWebVoiceChat({ disabled, onCompleted });
  return (
    <div>
      <button type="button" data-testid="open-voice" onClick={voice.openVoiceCall}>
        Открыть голосовой режим
      </button>
      <button
        type="button"
        data-testid="speak-entry"
        onClick={() => void voice.speakEntryText("entry-1", "Привет из чата")}
      >
        Озвучить
      </button>
      <div
        role="button"
        tabIndex={0}
        data-testid="custom-role-button"
        onKeyDown={onRoleButtonKeyDown}
      >
        Действие
      </div>
      <input data-testid="chat-input" type="text" />
      <textarea data-testid="chat-textarea" />
      <span data-testid="voice-status">{voice.status}</span>
      <span data-testid="voice-pressed">{String(voice.isPttPressed)}</span>
      <span data-testid="voice-transmitting">{String(voice.isTransmitting)}</span>
      <span data-testid="voice-open">{String(voice.isCallOpen)}</span>
      <span data-testid="voice-error">{voice.error}</span>
      <span data-testid="voice-playing-entry">{voice.playingEntryId ?? ""}</span>
      {voice.isCallOpen && (
        <VoiceCallPanel
          open={voice.isCallOpen}
          status={voice.status}
          isPttPressed={voice.isPttPressed}
          isTransmitting={voice.isTransmitting}
          error={voice.error}
          onClearError={voice.clearError}
          onClose={voice.closeVoiceCall}
          onPressPtt={voice.pressPtt}
          onReleasePtt={voice.releasePtt}
          onReleasePttMatching={voice.releasePttMatching}
          onCancelPttHold={voice.cancelPttHold}
          isPttSourceHeld={voice.isPttSourceHeld}
        />
      )}
    </div>
  );
}

function renderHarness(props?: {
  disabled?: boolean;
  onCompleted?: () => void;
  onRoleButtonKeyDown?: (e: React.KeyboardEvent<HTMLDivElement>) => void;
}) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(<VoicePttHarness {...props} />);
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

function createPointerLikeEvent(
  type: string,
  opts: { pointerId?: number; pointerType?: string; button?: number } = {}
): Event {
  const ev = new MouseEvent(type, {
    bubbles: true,
    cancelable: true,
    button: opts.button ?? 0,
  });
  Object.defineProperty(ev, "pointerId", { value: opts.pointerId ?? 1 });
  Object.defineProperty(ev, "pointerType", { value: opts.pointerType ?? "mouse" });
  return ev;
}

function createTouchLikeEvent(type: string, touchIds: number[] = [0]): Event {
  const ev = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(ev, "changedTouches", {
    value: touchIds.map((identifier) => ({ identifier })),
  });
  return ev;
}

async function flushMicrotasks(rounds = 6) {
  for (let i = 0; i < rounds; i++) {
    await act(async () => {
      await Promise.resolve();
    });
  }
}

function getPttButton(container: HTMLElement): HTMLButtonElement {
  const btn = Array.from(container.querySelectorAll("button")).find((b) =>
    b.textContent?.includes("Удерживайте, чтобы говорить")
  );
  expect(btn).toBeTruthy();
  return btn!;
}

function emitScriptFrame(node: MockScriptNode, amplitude = 0.5, length = 320) {
  const ch = new Float32Array(length);
  ch.fill(amplitude);
  node.onaudioprocess?.({
    inputBuffer: { getChannelData: () => ch },
  });
}

function makePcm16Buffer(samples = 320, value = 1200): ArrayBuffer {
  const arr = new Int16Array(samples);
  arr.fill(value);
  return arr.buffer;
}

function isSilentPcm16Frame(buf: ArrayBuffer): boolean {
  if (buf.byteLength !== 640) return false;
  const view = new Int16Array(buf);
  for (let i = 0; i < view.length; i++) {
    if (view[i] !== 0) return false;
  }
  return true;
}

function getPlaybackGainNode(): MockGainNode | undefined {
  // Capture muteGain is created with gain.value = 0; playback GainNode connects to ctx.destination with value > 0.
  return audioEnv.gainNodes.find((n) => n.gain.value > 0);
}

describe("VoiceCallPanel & useWebVoiceChat Push-to-Talk (frontend gate)", () => {
  let getUserMediaMock: ReturnType<typeof vi.fn>;
  let createdStreams: MockStream[];
  let origCreateObjectURL: typeof URL.createObjectURL | undefined;
  let origRevokeObjectURL: typeof URL.revokeObjectURL | undefined;
  let origAudioWorkletNode: unknown;

  beforeEach(() => {
    MockWebSocket.instances = [];
    createdStreams = [];
    audioEnv = {
      contexts: [],
      audioElements: [],
      bufferSources: [],
      gainNodes: [],
      scriptNodes: [],
      workletNodes: [],
      enableWorklet: false,
      addModuleImpl: null,
      addModuleCalls: 0,
      throwOnCreateSource: null,
    };

    getUserMediaMock = vi.fn(async () => {
      const s = createMockStream();
      createdStreams.push(s);
      return s;
    });

    Object.defineProperty(window, "isSecureContext", {
      value: true,
      configurable: true,
      writable: true,
    });
    Object.defineProperty(navigator, "mediaDevices", {
      value: { getUserMedia: getUserMediaMock },
      configurable: true,
      writable: true,
    });

    vi.stubGlobal("WebSocket", MockWebSocket);
    vi.stubGlobal("AudioContext", MockAudioContext);
    vi.stubGlobal("Audio", MockAudioElement);

    origAudioWorkletNode = (globalThis as Record<string, unknown>).AudioWorkletNode;
    delete (globalThis as Record<string, unknown>).AudioWorkletNode;

    origCreateObjectURL = URL.createObjectURL;
    origRevokeObjectURL = URL.revokeObjectURL;
    URL.createObjectURL = vi.fn(() => "blob:mock-worklet");
    URL.revokeObjectURL = vi.fn();

    Object.defineProperty(document, "hidden", { value: false, configurable: true });
    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    if (origAudioWorkletNode !== undefined) {
      (globalThis as Record<string, unknown>).AudioWorkletNode = origAudioWorkletNode;
    } else {
      delete (globalThis as Record<string, unknown>).AudioWorkletNode;
    }
    if (origCreateObjectURL) URL.createObjectURL = origCreateObjectURL;
    if (origRevokeObjectURL) URL.revokeObjectURL = origRevokeObjectURL;
  });

  async function openAndConnect(
    container: HTMLElement,
    initialState: "listening" | "idle" | "thinking" = "listening"
  ): Promise<MockWebSocket> {
    const openBtn = container.querySelector<HTMLButtonElement>('[data-testid="open-voice"]')!;
    act(() => {
      openBtn.click();
    });
    expect(MockWebSocket.instances).toHaveLength(1);
    const ws = MockWebSocket.instances[0];
    act(() => {
      ws.simulateOpen();
      ws.simulateJson({ type: "state", state: initialState });
    });
    await flushMicrotasks();
    return ws;
  }

  it("opens inline with plain /api/dialogue/voice/ws (no ?mode=ptt), zero getUserMedia, and zero binary frames while idle", async () => {
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      expect(ws.url).toContain("/api/dialogue/voice/ws");
      expect(ws.url).not.toContain("mode=ptt");

      // Inline region, never a modal dialog, and no separate "Перебить" button
      expect(container.querySelector('[role="region"][aria-label="Голосовой режим"]')).toBeTruthy();
      expect(container.querySelector('[role="dialog"]')).toBeNull();
      expect(container.querySelector('[aria-modal="true"]')).toBeNull();
      expect(container.textContent).not.toContain("Перебить");

      const pttBtn = getPttButton(container);
      expect(pttBtn.getAttribute("aria-pressed")).toBe("false");

      await new Promise((r) => setTimeout(r, 60));
      expect(getUserMediaMock).toHaveBeenCalledTimes(0);
      expect(ws.sent).toHaveLength(0);
    } finally {
      cleanup();
    }
  });

  it("streams real PCM16 while held, sends 640-byte silence frames on release until idle/thinking, stops tracks immediately, and plays assistant audio to playback_done", async () => {
    vi.useFakeTimers();
    const onCompleted = vi.fn();
    const { container, cleanup } = renderHarness({ onCompleted });
    try {
      const ws = await openAndConnect(container, "listening");
      const pttBtn = getPttButton(container);

      // Hold via pointer-down
      act(() => {
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerdown", { pointerId: 1, pointerType: "mouse" })
        );
      });
      await flushMicrotasks();

      expect(getUserMediaMock).toHaveBeenCalledTimes(1);
      expect(ws.sentJson()).toEqual([{ type: "ptt_hold", active: true }]);
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");

      // Emit real captured frames while held
      const scriptNode = audioEnv.scriptNodes[0];
      act(() => {
        emitScriptFrame(scriptNode, 0.5);
        emitScriptFrame(scriptNode, 0.4);
      });
      expect(ws.sentBinary()).toHaveLength(2);
      expect(isSilentPcm16Frame(ws.sentBinary()[0])).toBe(false);

      // Release -> stops tracks immediately, starts 20ms zero silence frames while listening
      act(() => {
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerup", { pointerId: 1, pointerType: "mouse" })
        );
      });
      await flushMicrotasks();

      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("true");
      expect(ws.closeCalls).toBe(0);

      // Stray audio callback after release is ignored
      act(() => {
        emitScriptFrame(scriptNode, 0.7);
      });
      expect(ws.sentBinary()).toHaveLength(2);

      // Advance 65ms -> 3 zero silence frames (640 bytes each) sent for backend VAD
      act(() => {
        vi.advanceTimersByTime(65);
      });
      expect(ws.sentBinary()).toHaveLength(5);
      for (const frame of ws.sentBinary().slice(2)) {
        expect(isSilentPcm16Frame(frame)).toBe(true);
      }

      // Server transitions to thinking -> silence timer stops
      act(() => {
        ws.simulateJson({ type: "state", state: "thinking" });
      });
      act(() => {
        vi.advanceTimersByTime(100);
      });
      expect(ws.sentBinary()).toHaveLength(5);
      expect(container.querySelector('[data-testid="voice-status"]')?.textContent).toBe("thinking");

      // Assistant audio_start -> binary PCM16 -> audio_end -> playback_done
      const beforePlaybackSources = audioEnv.bufferSources.length;
      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
        ws.simulateBinary(makePcm16Buffer(480, 1500));
        ws.simulateJson({ type: "audio_end" });
      });
      expect(container.querySelector('[data-testid="voice-status"]')?.textContent).toBe("speaking");

      const playbackSources = audioEnv.bufferSources.slice(beforePlaybackSources);
      expect(playbackSources).toHaveLength(1);
      expect(playbackSources[0].start).toHaveBeenCalledTimes(1);
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
      ]);

      act(() => {
        playbackSources[0].onended?.();
      });
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "playback_done" },
      ]);
      expect(onCompleted).toHaveBeenCalled();

      // Server returns to idle -> stays open, sends zero frames
      act(() => {
        ws.simulateJson({ type: "state", state: "idle" });
        vi.advanceTimersByTime(100);
      });
      expect(ws.sentBinary()).toHaveLength(5);
      expect(container.querySelector('[data-testid="voice-status"]')?.textContent).toBe("idle");
      expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("true");
    } finally {
      cleanup();
    }
  });

  it("stops sending silence frames when server sends idle directly, and supports repeated utterances", async () => {
    vi.useFakeTimers();
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      // Utterance 1 via Space
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      act(() => {
        emitScriptFrame(audioEnv.scriptNodes[0], 0.3);
      });
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      act(() => {
        vi.advanceTimersByTime(45);
      });
      const countAfterSilence = ws.sentBinary().length;
      expect(countAfterSilence).toBe(3); // 1 real + 2 silence

      // Server sends idle directly -> silence stops
      act(() => {
        ws.simulateJson({ type: "state", state: "idle" });
        vi.advanceTimersByTime(100);
      });
      expect(ws.sentBinary()).toHaveLength(countAfterSilence);

      // Utterance 2 via Space (wakes from idle)
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(getUserMediaMock).toHaveBeenCalledTimes(2);
      act(() => {
        ws.simulateJson({ type: "state", state: "listening" });
        emitScriptFrame(audioEnv.scriptNodes[1], 0.7);
      });
      expect(ws.sentBinary()).toHaveLength(countAfterSilence + 1);

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      expect(createdStreams[1].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
      ]);
    } finally {
      cleanup();
    }
  });

  it("ducks live playback to 0.2 while held without stopping playback, plays incoming chunks normally, and restores gain to 1.0 on release or error", async () => {
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      // Start assistant playback
      const beforePlay = audioEnv.bufferSources.length;
      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
        ws.simulateBinary(makePcm16Buffer(480, 1200));
      });
      const firstSource = audioEnv.bufferSources[beforePlay];
      const gainNode = getPlaybackGainNode();
      expect(gainNode).toBeTruthy();
      expect(gainNode!.gain.value).toBe(1.0);
      expect(firstSource.connect).toHaveBeenCalledWith(gainNode);

      // Hold Space while speaking -> ducks to 0.2, does NOT stop existing playback
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(gainNode!.gain.value).toBe(0.2);
      expect(firstSource.stop).not.toHaveBeenCalled();

      // Incoming chunks while holding still schedule and play through the same ducked GainNode
      const beforeMidHoldChunk = audioEnv.bufferSources.length;
      act(() => {
        ws.simulateBinary(makePcm16Buffer(480, 900));
      });
      expect(audioEnv.bufferSources.length).toBe(beforeMidHoldChunk + 1);
      expect(audioEnv.bufferSources[beforeMidHoldChunk].connect).toHaveBeenCalledWith(gainNode);
      expect(gainNode!.gain.value).toBe(0.2);

      // audio_abort while holding stops scheduled sources but stays ducked at 0.2 until release
      act(() => {
        ws.simulateJson({ type: "audio_abort" });
      });
      expect(firstSource.stop).toHaveBeenCalledTimes(1);
      expect(gainNode!.gain.value).toBe(0.2);

      // Release -> restores gain to 1.0
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      expect(gainNode!.gain.value).toBe(1.0);

      // Denied mic restores gain to 1.0 and shows error while keeping panel open
      getUserMediaMock.mockRejectedValueOnce(
        new DOMException("Permission denied", "NotAllowedError")
      );
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(gainNode!.gain.value).toBe(1.0);
      expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("true");
      expect(container.querySelector('[data-testid="voice-error"]')?.textContent).toContain(
        "запрещён"
      );
    } finally {
      cleanup();
    }
  });

  it("ducks a newly created GainNode to 0.2 when audio_start arrives mid-hold and restores to 1.0 on release", async () => {
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "thinking");

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();

      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
        ws.simulateBinary(makePcm16Buffer(320, 1000));
      });
      const gainNode = getPlaybackGainNode();
      expect(gainNode).toBeTruthy();
      expect(gainNode!.gain.value).toBe(0.2);

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      expect(gainNode!.gain.value).toBe(1.0);
    } finally {
      cleanup();
    }
  });

  it("recovers cleanly from anti-stuck releases: outside pointerup, window mouseup, pointercancel, touchcancel, blur, visibilitychange, Escape, and unmount", async () => {
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");
      const pttBtn = getPttButton(container);

      // 1) Release outside button via window pointerup
      act(() => {
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerdown", { pointerId: 10, pointerType: "mouse" })
        );
      });
      await flushMicrotasks();
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");
      act(() => {
        window.dispatchEvent(
          createPointerLikeEvent("pointerup", { pointerId: 10, pointerType: "mouse" })
        );
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);

      // 2) Fallback mousedown -> window mouseup (after >50ms from pointerdown)
      await new Promise((r) => setTimeout(r, 60));
      act(() => {
        pttBtn.dispatchEvent(
          new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0 })
        );
      });
      await flushMicrotasks();
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");
      act(() => {
        window.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[1].tracks[0].stop).toHaveBeenCalledTimes(1);

      // 3) pointercancel on window
      act(() => {
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerdown", { pointerId: 11, pointerType: "touch" })
        );
      });
      await flushMicrotasks();
      act(() => {
        window.dispatchEvent(
          createPointerLikeEvent("pointercancel", { pointerId: 11, pointerType: "touch" })
        );
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[2].tracks[0].stop).toHaveBeenCalledTimes(1);

      // 4) touchcancel on window
      act(() => {
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerdown", { pointerId: 12, pointerType: "touch" })
        );
      });
      await flushMicrotasks();
      act(() => {
        window.dispatchEvent(createTouchLikeEvent("touchcancel", [12]));
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[3].tracks[0].stop).toHaveBeenCalledTimes(1);

      // 5) Window blur
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      act(() => {
        window.dispatchEvent(new Event("blur"));
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[4].tracks[0].stop).toHaveBeenCalledTimes(1);

      // 6) Document visibilitychange -> hidden
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      Object.defineProperty(document, "hidden", { value: true, configurable: true });
      Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true });
      act(() => {
        document.dispatchEvent(new Event("visibilitychange"));
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[5].tracks[0].stop).toHaveBeenCalledTimes(1);
      Object.defineProperty(document, "hidden", { value: false, configurable: true });
      Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });

      // 7) Escape closes panel while holding -> stops tracks and closes WS
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { key: "Escape", code: "Escape", bubbles: true, cancelable: true })
        );
      });
      expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("false");
      expect(createdStreams[6].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(ws.closeCalls).toBe(1);
      // Every anti-stuck release (1..7) must balance ptt_hold active:true with active:false.
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
      ]);

      // 8) Re-open, hold, and unmount -> stops tracks, releases ptt_hold, and closes WS
      const openBtn = container.querySelector<HTMLButtonElement>('[data-testid="open-voice"]')!;
      act(() => {
        openBtn.click();
      });
      const ws2 = MockWebSocket.instances[1];
      act(() => {
        ws2.simulateOpen();
      });
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      cleanup();
      expect(createdStreams[7].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(ws2.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
      ]);
      expect(ws2.closeCalls).toBe(1);
    } catch (err) {
      cleanup();
      throw err;
    }
  });

  it("stops tracks and sends nothing on late getUserMedia resolution after release, blur, or close", async () => {
    vi.useFakeTimers();
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      let resolveGum!: (stream: MockStream) => void;
      getUserMediaMock.mockImplementationOnce(
        () =>
          new Promise<MockStream>((resolve) => {
            resolveGum = resolve;
          })
      );

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      expect(container.querySelector('[data-testid="voice-pressed"]')?.textContent).toBe("true");

      // Release before getUserMedia resolves
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });

      const lateStream = createMockStream();
      resolveGum(lateStream);
      await flushMicrotasks();

      expect(lateStream.tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      act(() => {
        vi.advanceTimersByTime(80);
      });
      expect(ws.sentBinary()).toHaveLength(0);
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
      ]);
    } finally {
      cleanup();
    }
  });

  it("handles simultaneous Space + pointer hold, ignores Space auto-repeat, and skips editable targets & closed panel", async () => {
    const { container, cleanup } = renderHarness();
    try {
      // Closed panel: Space is ignored
      const closedEv = new KeyboardEvent("keydown", {
        code: "Space",
        key: " ",
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        window.dispatchEvent(closedEv);
      });
      expect(closedEv.defaultPrevented).toBe(false);
      expect(getUserMediaMock).toHaveBeenCalledTimes(0);

      await openAndConnect(container, "listening");
      const pttBtn = getPttButton(container);

      // Focus inside <input> and <textarea>: Space is ignored
      const input = container.querySelector<HTMLInputElement>('[data-testid="chat-input"]')!;
      const textarea = container.querySelector<HTMLTextAreaElement>('[data-testid="chat-textarea"]')!;
      for (const field of [input, textarea]) {
        const ev = new KeyboardEvent("keydown", {
          code: "Space",
          key: " ",
          bubbles: true,
          cancelable: true,
        });
        act(() => {
          field.dispatchEvent(ev);
        });
        expect(ev.defaultPrevented).toBe(false);
        expect(getUserMediaMock).toHaveBeenCalledTimes(0);
      }

      // Simultaneous Space + pointer hold: stays active until BOTH release
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerdown", { pointerId: 3, pointerType: "mouse" })
        );
      });
      await flushMicrotasks();
      expect(getUserMediaMock).toHaveBeenCalledTimes(1);

      // Space auto-repeat is prevented without restarting capture
      const repeatEv = new KeyboardEvent("keydown", {
        code: "Space",
        key: " ",
        repeat: true,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        window.dispatchEvent(repeatEv);
      });
      expect(repeatEv.defaultPrevented).toBe(true);
      expect(getUserMediaMock).toHaveBeenCalledTimes(1);

      // Releasing only Space keeps transmitting because pointer is still held
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(0);

      // Releasing pointer stops transmission
      act(() => {
        pttBtn.dispatchEvent(
          createPointerLikeEvent("pointerup", { pointerId: 3, pointerType: "mouse" })
        );
      });
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("false");
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);
    } finally {
      cleanup();
    }
  });

  it("enforces capture-phase Space stopPropagation and modal dialog Escape/Space guards while releasing active holds", async () => {
    const onRoleButtonKeyDown = vi.fn();
    const { container, cleanup } = renderHarness({ onRoleButtonKeyDown });
    try {
      await openAndConnect(container, "listening");

      const roleBtn = container.querySelector<HTMLDivElement>('[data-testid="custom-role-button"]')!;
      roleBtn.focus();
      act(() => {
        roleBtn.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(onRoleButtonKeyDown).not.toHaveBeenCalled();
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");

      // Open a modal dialog while Space is held: Space keyup still releases hold, then modal owns Escape/Space
      const modal = document.createElement("div");
      modal.setAttribute("role", "dialog");
      modal.setAttribute("aria-modal", "true");
      document.body.appendChild(modal);
      try {
        act(() => {
          window.dispatchEvent(
            new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
          );
        });
        expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe(
          "false"
        );

        const escEv = new KeyboardEvent("keydown", {
          key: "Escape",
          code: "Escape",
          bubbles: true,
          cancelable: true,
        });
        act(() => {
          window.dispatchEvent(escEv);
        });
        expect(escEv.defaultPrevented).toBe(false);
        expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("true");
      } finally {
        modal.remove();
      }
    } finally {
      cleanup();
    }
  });

  it("handles rapid double-press during audioWorklet.addModule without duplicate module load, and cleans up on node construction failure", async () => {
    audioEnv.enableWorklet = true;
    (globalThis as Record<string, unknown>).AudioWorkletNode = MockAudioWorkletNode;

    let resolveAddModule!: () => void;
    audioEnv.addModuleImpl = () =>
      new Promise<void>((resolve) => {
        resolveAddModule = resolve;
      });

    const { container, cleanup } = renderHarness();
    try {
      await openAndConnect(container, "listening");

      // Press 1 -> release while addModule is in flight -> Press 2
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(audioEnv.addModuleCalls).toBe(1);

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(audioEnv.addModuleCalls).toBe(1);

      resolveAddModule();
      await flushMicrotasks();
      expect(audioEnv.addModuleCalls).toBe(1);
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });

      // Audio node construction failure cleans up tracks and shows error without closing panel
      audioEnv.throwOnCreateSource = new Error("broken audio graph");
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(createdStreams[createdStreams.length - 1].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("true");
      expect(container.querySelector('[data-testid="voice-error"]')?.textContent).toContain(
        "broken audio graph"
      );
    } finally {
      cleanup();
    }
  });

  it("stops active one-shot TTS cleanly when starting PTT without closing the voice panel", async () => {
    const fetchMock = vi.fn(async (url: string) => {
      if (String(url).includes("/api/dialogue/tts")) {
        return new Response(JSON.stringify({ ok: true, audio_url: "/api/tts/clip-1.wav" }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(new Uint8Array([1, 2, 3, 4]), {
        status: 200,
        headers: { "Content-Type": "audio/wav" },
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const { container, cleanup } = renderHarness();
    try {
      await openAndConnect(container, "listening");

      const speakBtn = container.querySelector<HTMLButtonElement>('[data-testid="speak-entry"]')!;
      act(() => {
        speakBtn.click();
      });
      await flushMicrotasks(10);
      expect(container.querySelector('[data-testid="voice-playing-entry"]')?.textContent).toBe(
        "entry-1"
      );
      const audioEl = audioEnv.audioElements[0];

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();

      expect(audioEl.pause).toHaveBeenCalled();
      expect(container.querySelector('[data-testid="voice-playing-entry"]')?.textContent).toBe("");
      expect(container.querySelector('[data-testid="voice-open"]')?.textContent).toBe("true");
      expect(container.querySelector('[data-testid="voice-transmitting"]')?.textContent).toBe("true");
    } finally {
      cleanup();
    }
  });

  it("does not interrupt during speaking on silent or single-click frames, keeps playback ducked at 0.2, and restores gain to 1.0 on release", async () => {
    vi.useFakeTimers();
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      const beforePlay = audioEnv.bufferSources.length;
      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
        ws.simulateBinary(makePcm16Buffer(480, 1200));
      });
      const playSource = audioEnv.bufferSources[beforePlay];
      const gainNode = getPlaybackGainNode()!;
      expect(gainNode.gain.value).toBe(1.0);

      // Hold PTT while speaking
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(gainNode.gain.value).toBe(0.2);

      // Single loud click (320 samples = 20 ms) followed by quiet/silent frames -> no interrupt
      const scriptNode = audioEnv.scriptNodes[0];
      act(() => {
        emitScriptFrame(scriptNode, 0.25); // peak ~8192, 1 frame only
        emitScriptFrame(scriptNode, 0.0);
        emitScriptFrame(scriptNode, 0.005); // peak ~164 < 500
        emitScriptFrame(scriptNode, 0.25); // another isolated click
        emitScriptFrame(scriptNode, 0.0);
      });

      expect(ws.sentBinary()).toHaveLength(0);
      expect(ws.sentJson()).toEqual([{ type: "ptt_hold", active: true }]);
      expect(gainNode.gain.value).toBe(0.2);
      expect(playSource.stop).not.toHaveBeenCalled();

      // Release -> restores gain to 1.0, AI audio keeps playing, releases ptt_hold with zero binary audio
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
        vi.advanceTimersByTime(80);
      });
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(gainNode.gain.value).toBe(1.0);
      expect(playSource.stop).not.toHaveBeenCalled();
      expect(ws.sentBinary()).toHaveLength(0);
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "ptt_hold", active: false },
      ]);
    } finally {
      cleanup();
    }
  });

  it("sends interrupt once on sustained speech during speaking, flushes pre-roll FIFO, streams live, handles audio_abort + listening, and finishes with silence on release", async () => {
    vi.useFakeTimers();
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      const beforePlay = audioEnv.bufferSources.length;
      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
        ws.simulateBinary(makePcm16Buffer(480, 1200));
      });
      const playSource = audioEnv.bufferSources[beforePlay];
      const gainNode = getPlaybackGainNode()!;

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();
      expect(gainNode.gain.value).toBe(0.2);

      // 1 quiet pre-roll frame + 3 consecutive loud 20 ms frames (960 samples >= 60 ms)
      const scriptNode = audioEnv.scriptNodes[0];
      act(() => {
        emitScriptFrame(scriptNode, 0.005); // pre-roll f0 (~164)
        emitScriptFrame(scriptNode, 0.05);  // loud f1 (~1638)
        emitScriptFrame(scriptNode, 0.10);  // loud f2 (~3277)
      });
      expect(ws.sentBinary()).toHaveLength(0);
      expect(ws.sentJson()).toEqual([{ type: "ptt_hold", active: true }]);

      act(() => {
        emitScriptFrame(scriptNode, 0.15);  // loud f3 (~4915) -> triggers interrupt + FIFO flush
      });

      expect(ws.sent).toHaveLength(6);
      expect(ws.sent[0]).toBe(JSON.stringify({ type: "ptt_hold", active: true }));
      expect(ws.sent[1]).toBe(JSON.stringify({ type: "interrupt" }));
      const flushedSamples = ws.sent
        .slice(2)
        .map((buf) => new Int16Array(buf as ArrayBuffer)[0]);
      expect(flushedSamples).toEqual([
        Math.round(0.005 * 32767),
        Math.round(0.05 * 32767),
        Math.round(0.10 * 32767),
        Math.round(0.15 * 32767),
      ]);

      // Subsequent frame before state:listening streams live without duplicate interrupt
      act(() => {
        emitScriptFrame(scriptNode, 0.20);
      });
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
      ]);
      expect(ws.sentBinary()).toHaveLength(5);

      // Server responds with audio_abort + state:listening
      act(() => {
        ws.simulateJson({ type: "audio_abort" });
        ws.simulateJson({ type: "state", state: "listening" });
      });
      expect(playSource.stop).toHaveBeenCalledTimes(1);
      expect(container.querySelector('[data-testid="voice-status"]')?.textContent).toBe("listening");

      // Continue streaming live while held
      act(() => {
        emitScriptFrame(scriptNode, 0.25);
      });
      expect(ws.sentBinary()).toHaveLength(6);

      // Release -> stops tracks, restores gain to 1.0, sends ptt_hold:false and 640-byte silence frames
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(gainNode.gain.value).toBe(1.0);

      act(() => {
        vi.advanceTimersByTime(65);
      });
      expect(ws.sentBinary()).toHaveLength(9);
      for (const frame of ws.sentBinary().slice(6)) {
        expect(isSilentPcm16Frame(frame)).toBe(true);
      }
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
        { type: "ptt_hold", active: false },
      ]);
    } finally {
      cleanup();
    }
  });

  it("triggers interrupt and FIFO pre-roll flush on sustained speech during thinking, including early release before state:listening", async () => {
    vi.useFakeTimers();
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "thinking");

      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();

      const scriptNode = audioEnv.scriptNodes[0];
      act(() => {
        emitScriptFrame(scriptNode, 0.002); // quiet pre-roll
        emitScriptFrame(scriptNode, 0.08);
        emitScriptFrame(scriptNode, 0.12);
        emitScriptFrame(scriptNode, 0.18);
      });

      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
      ]);
      expect(ws.sent[0]).toBe(JSON.stringify({ type: "ptt_hold", active: true }));
      expect(ws.sent[1]).toBe(JSON.stringify({ type: "interrupt" }));
      expect(ws.sentBinary()).toHaveLength(4);
      expect(
        ws.sentBinary().map((buf) => new Int16Array(buf)[0])
      ).toEqual([
        Math.round(0.002 * 32767),
        Math.round(0.08 * 32767),
        Math.round(0.12 * 32767),
        Math.round(0.18 * 32767),
      ]);

      // Release before server echoes state:listening -> releases ptt_hold and once listening arrives, silence frames start for VAD
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
        ws.simulateJson({ type: "state", state: "listening" });
        vi.advanceTimersByTime(45);
      });
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
        { type: "ptt_hold", active: false },
      ]);
      expect(ws.sentBinary()).toHaveLength(6);
      for (const frame of ws.sentBinary().slice(4)) {
        expect(isSilentPcm16Frame(frame)).toBe(true);
      }
    } finally {
      cleanup();
    }
  });

  it("does not send a duplicate interrupt when an in-flight audio_start arrives mid-hold after barge-in", async () => {
    vi.useFakeTimers();
    const { container, cleanup } = renderHarness();
    try {
      const ws = await openAndConnect(container, "listening");

      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
        ws.simulateBinary(makePcm16Buffer(480, 1200));
      });

      // Hold PTT while assistant is speaking
      act(() => {
        window.dispatchEvent(
          new KeyboardEvent("keydown", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
      });
      await flushMicrotasks();

      // Word 1 ("Я"): 3 loud 20 ms frames trigger interrupt #1 + FIFO pre-roll flush
      const scriptNode = audioEnv.scriptNodes[0];
      act(() => {
        emitScriptFrame(scriptNode, 0.12);
        emitScriptFrame(scriptNode, 0.15);
        emitScriptFrame(scriptNode, 0.18);
      });
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
      ]);
      expect(ws.sentBinary()).toHaveLength(3);

      // In-flight audio_start from the interrupted reply arrives while STILL holding
      act(() => {
        ws.simulateJson({ type: "audio_start", sample_rate: 24000 });
      });

      // Words 2 & 3 ("тебя", "понял"): sustained speech must stream continuously with no second interrupt
      act(() => {
        emitScriptFrame(scriptNode, 0.0);
        emitScriptFrame(scriptNode, 0.14);
        emitScriptFrame(scriptNode, 0.16);
        emitScriptFrame(scriptNode, 0.20);
        emitScriptFrame(scriptNode, 0.0);
        emitScriptFrame(scriptNode, 0.13);
        emitScriptFrame(scriptNode, 0.17);
        emitScriptFrame(scriptNode, 0.19);
      });
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
      ]);
      expect(ws.sentBinary()).toHaveLength(11);

      // Server finishes abort -> listening; releasing sends 640-byte silence frames normally
      act(() => {
        ws.simulateJson({ type: "audio_abort" });
        ws.simulateJson({ type: "state", state: "listening" });
        window.dispatchEvent(
          new KeyboardEvent("keyup", { code: "Space", key: " ", bubbles: true, cancelable: true })
        );
        vi.advanceTimersByTime(65);
      });
      expect(createdStreams[0].tracks[0].stop).toHaveBeenCalledTimes(1);
      expect(ws.sentJson()).toEqual([
        { type: "ptt_hold", active: true },
        { type: "interrupt" },
        { type: "ptt_hold", active: false },
      ]);
      expect(ws.sentBinary()).toHaveLength(14);
      for (const frame of ws.sentBinary().slice(11)) {
        expect(isSilentPcm16Frame(frame)).toBe(true);
      }
    } finally {
      cleanup();
    }
  });
});
