// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import "@/lib/led-renderer.js";
import ledRendererSource from "@/lib/led-renderer.js?raw";
import noneSource from "../../../../crates/room-calibrator/src/led_effects/none.js?raw";
import radarSource from "../../../../crates/room-calibrator/src/led_effects/radar.js?raw";
import rippleSource from "../../../../crates/room-calibrator/src/led_effects/ripple.js?raw";
import rainSource from "../../../../crates/room-calibrator/src/led_effects/rain.js?raw";
import matrixSource from "../../../../crates/room-calibrator/src/led_effects/matrix.js?raw";
import plasmaSource from "../../../../crates/room-calibrator/src/led_effects/plasma.js?raw";
import wavesSource from "../../../../crates/room-calibrator/src/led_effects/waves.js?raw";
import spiralSource from "../../../../crates/room-calibrator/src/led_effects/spiral.js?raw";
import heartbeatSource from "../../../../crates/room-calibrator/src/led_effects/heartbeat.js?raw";
import candleSource from "../../../../crates/room-calibrator/src/led_effects/candle.js?raw";
import fireSource from "../../../../crates/room-calibrator/src/led_effects/fire.js?raw";
import {
  buildCustomEffectTemplate,
  formatStepNumber,
  makeCopiedEffectId,
  makeUniqueEffectId,
  normalizeEffectVars,
  resolvePaletteBounds,
  validateEffectId,
} from "@/lib/led-schema";
import type { LedEffectCatalogEntry, LedEffectSchemaControl } from "@/types/engram";

const EFFECT_SOURCES: Record<string, string> = {
  "none.js": noneSource,
  "radar.js": radarSource,
  "ripple.js": rippleSource,
  "rain.js": rainSource,
  "matrix.js": matrixSource,
  "plasma.js": plasmaSource,
  "waves.js": wavesSource,
  "spiral.js": spiralSource,
  "heartbeat.js": heartbeatSource,
  "candle.js": candleSource,
  "fire.js": fireSource,
};

function loadEffectSource(fileName: string): string {
  const src = EFFECT_SOURCES[fileName];
  if (!src) throw new Error(`Missing effect fixture: ${fileName}`);
  return src;
}

interface SandboxMessage {
  type: string;
  id?: string;
  version?: number;
  out?: Float32Array;
  error?: string;
}

// Runs the exact production sandbox worker script inside a synthetic isolated iframe-like
// harness (separate window/document bindings, test-only) to verify parity with led_effects/*.js.
function createIsolatedSandboxHarness() {
  const api = window.EngramLedRenderer!;
  const messages: SandboxMessage[] = [];
  const listeners: Record<string, Array<(ev: unknown) => void>> = { message: [], error: [] };

  const parentWin = {
    postMessage(payload: SandboxMessage) {
      messages.push(payload);
    },
  };

  const sandboxWindow: Record<string, unknown> = {
    parent: parentWin,
    addEventListener(type: string, fn: (ev: unknown) => void) {
      if (!listeners[type]) listeners[type] = [];
      listeners[type].push(fn);
    },
    removeEventListener(type: string, fn: (ev: unknown) => void) {
      const list = listeners[type];
      if (!list) return;
      const idx = list.indexOf(fn);
      if (idx >= 0) list.splice(idx, 1);
    },
  };

  const sandboxDocument = {
    createElement(tag: string) {
      return { tagName: tag.toUpperCase(), textContent: "", parentNode: null as unknown };
    },
    head: {
      appendChild(node: { textContent: string; parentNode: unknown }) {
        node.parentNode = sandboxDocument.head;
        try {
          const exec = new Function("window", "self", "document", node.textContent);
          exec(sandboxWindow, sandboxWindow, sandboxDocument);
        } catch (err) {
          for (const fn of [...(listeners.error || [])]) {
            fn({
              error: err,
              message: err instanceof Error ? err.message : String(err),
              preventDefault() {},
            });
          }
        }
        return node;
      },
      removeChild(node: { parentNode: unknown }) {
        node.parentNode = null;
        return node;
      },
    },
    documentElement: null as unknown,
  };
  sandboxDocument.documentElement = sandboxDocument.head;

  const boot = new Function("window", "self", "document", api.createSandboxWorkerSource!());
  boot(sandboxWindow, sandboxWindow, sandboxDocument);

  function send(data: Record<string, unknown>) {
    messages.length = 0;
    for (const fn of [...(listeners.message || [])]) {
      fn({ source: parentWin, data });
    }
    return [...messages];
  }

  let currentId = "";
  let currentVersion = 0;
  let currentRawVars: Record<string, unknown> = {};

  return {
    send,
    load(id: string, source: string, rawVars: Record<string, unknown> = {}) {
      currentId = id;
      currentVersion += 1;
      currentRawVars = { ...rawVars };
      const replies = send({ type: "load", id, version: currentVersion, source });
      const errMsg = replies.find((m) => m.type === "error");
      return { ok: !errMsg, error: errMsg?.error ?? null };
    },
    setVars(vars: Record<string, unknown>) {
      currentRawVars = { ...currentRawVars, ...vars };
    },
    reset() {
      send({ type: "reset", id: currentId, version: currentVersion });
    },
    step(t: number, dt: number, speed: number, rgb: [number, number, number]) {
      const replies = send({
        type: "step",
        id: currentId,
        version: currentVersion,
        vars: null,
        rawVars: currentRawVars,
        t,
        dt,
        speed,
        rgb,
      });
      const frameMsg = replies.find((m) => m.type === "frame");
      const errMsg = replies.find((m) => m.type === "error");
      return {
        out: frameMsg?.out ?? null,
        error: errMsg?.error ?? null,
      };
    },
  };
}

function makeMockCanvas(): HTMLCanvasElement {
  const ctx2d = {
    createImageData: (w: number, h: number) => ({
      width: w,
      height: h,
      data: new Uint8ClampedArray(w * h * 4),
    }),
    putImageData: vi.fn(),
    createPattern: vi.fn(() => null),
    fillRect: vi.fn(),
    clearRect: vi.fn(),
    save: vi.fn(),
    restore: vi.fn(),
    clip: vi.fn(),
    fill: vi.fn(),
    drawImage: vi.fn(),
    createRadialGradient: vi.fn(() => ({ addColorStop: vi.fn() })),
    fillStyle: "",
    globalCompositeOperation: "source-over",
    globalAlpha: 1,
    filter: "none",
    imageSmoothingEnabled: true,
    imageSmoothingQuality: "high",
  };
  return {
    width: 320,
    height: 200,
    getContext: vi.fn(() => ctx2d),
  } as unknown as HTMLCanvasElement;
}

describe("led-renderer sandbox security & isolation", () => {
  afterEach(() => {
    window.EngramLedRenderer?.clearCatalogEffects?.();
    delete (globalThis as Record<string, unknown>).__xss;
    sessionStorage.clear();
    document.querySelectorAll("iframe").forEach((el) => el.remove());
  });

  it("contains zero new Function / eval calls in led-renderer.js and never evaluates catalog scripts in window origin", () => {
    expect(ledRendererSource).not.toMatch(/\bnew\s+Function\b/);
    expect(ledRendererSource).not.toMatch(/\beval\s*\(/);

    const api = window.EngramLedRenderer! as Record<string, unknown>;
    expect(api.compileEffectSource).toBeUndefined();
    expect(api.EffectScriptRunner).toBeUndefined();

    sessionStorage.setItem("engram_admin_token", "secret-admin-token");

    const maliciousSource = `({
      render() {
        globalThis.__xss = true;
        if (typeof sessionStorage !== "undefined") {
          sessionStorage.setItem("exfiltrated", sessionStorage.getItem("engram_admin_token") || "");
        }
      }
    })`;

    const errors = window.EngramLedRenderer!.registerCatalogEffects!([
      {
        id: "MaliciousInactive",
        builtin: false,
        meta: { name: "Malicious", description: "" },
        schema: {},
        vars: {},
        has_override: false,
        source: maliciousSource,
      },
      {
        id: "SafeActive",
        builtin: true,
        meta: { name: "Safe", description: "" },
        schema: {},
        vars: {},
        has_override: false,
        source: loadEffectSource("none.js"),
      },
    ]);

    expect(errors).toEqual({});
    expect((globalThis as Record<string, unknown>).__xss).toBeUndefined();
    expect(sessionStorage.getItem("exfiltrated")).toBeNull();
    // No sandbox iframe should be created merely by registering catalog entries
    expect(document.querySelectorAll("iframe")).toHaveLength(0);
  });

  it("builds a strict opaque-origin sandbox iframe (allow-scripts only + strict CSP) only for the active effect", () => {
    const api = window.EngramLedRenderer!;
    const srcdoc = api.createSandboxSrcdoc!();
    expect(srcdoc).toContain(
      "default-src 'none'; script-src 'unsafe-inline'; connect-src 'none'; img-src 'none'; style-src 'none';"
    );
    expect(srcdoc).not.toContain("unsafe-eval");

    const origCreateElement = document.createElement.bind(document);
    const createElementSpy = vi
      .spyOn(document, "createElement")
      .mockImplementation(((tag: string) =>
        tag === "canvas" ? makeMockCanvas() : origCreateElement(tag)
      ) as typeof document.createElement);

    try {
      api.registerCatalogEffects!([
        {
          id: "InactiveEvil",
          builtin: false,
          meta: { name: "InactiveEvil", description: "" },
          schema: {},
          vars: {},
          has_override: false,
          source: "({ render() { globalThis.__xss = true; } })",
        },
        {
          id: "SolidHalf",
          builtin: false,
          meta: { name: "SolidHalf", description: "" },
          schema: {},
          vars: {},
          has_override: false,
          source: `({
            meta: { name: "SolidHalf", description: "" },
            schema: {},
            render(ctx, vars, state, LEDS, out) {
              for (let i = 0; i < 88; i++) ctx.set(out, i, 0.8, 0.4, 0.2);
            }
          })`,
        },
      ]);

      const renderer = new api.FrostedLedRenderer(makeMockCanvas()) as unknown as {
        state: Record<string, unknown>;
        target: number[][];
        _sandbox: { iframe: HTMLIFrameElement | null; hasFrame: boolean };
        _computeTargetLeds: (now: number, dtMs: number) => void;
        setState: (p: Record<string, unknown>) => void;
        setLiveActive: (a: boolean) => void;
        setLiveFrame: (b: Uint8Array) => void;
        getEffectError: (id?: string) => string | null;
        stop: () => void;
      };

      renderer.setState({
        source: "mock",
        on: true,
        effect: "SolidHalf",
        brightness: 0.5,
        voice_indication: false,
      });

      renderer._computeTargetLeds(1000, 16);

      const iframe = renderer._sandbox.iframe;
      expect(iframe).not.toBeNull();
      expect(iframe!.getAttribute("sandbox")).toBe("allow-scripts");
      expect(iframe!.getAttribute("sandbox")).not.toContain("allow-same-origin");
      expect(iframe!.srcdoc).toContain(
        "default-src 'none'; script-src 'unsafe-inline'; connect-src 'none'"
      );

      const postedToSandbox: unknown[] = [];
      const fakeContentWindow = {
        postMessage: vi.fn((msg: unknown) => {
          postedToSandbox.push(msg);
        }),
      };
      Object.defineProperty(iframe!, "contentWindow", {
        value: fakeContentWindow,
        configurable: true,
      });

      // Spoofed message from a different source must be ignored
      window.dispatchEvent(
        new MessageEvent("message", {
          source: window,
          data: { type: "frame", id: "SolidHalf", version: 1, out: new Float32Array(264).fill(0.2) },
        })
      );
      expect(renderer._sandbox.hasFrame).toBe(false);
      renderer._computeTargetLeds(1008, 16);
      expect(renderer.target[0][0]).toBeCloseTo(0.5, 4);

      // Handshake: ready -> parent loads ONLY the active effect ("SolidHalf"), never "InactiveEvil"
      window.dispatchEvent(
        new MessageEvent("message", {
          source: fakeContentWindow as unknown as Window,
          data: { type: "ready" },
        })
      );
      expect(postedToSandbox).toHaveLength(1);
      expect(postedToSandbox[0]).toMatchObject({ type: "load", id: "SolidHalf", version: 1 });

      // Loaded -> parent immediately flushes the pending step
      window.dispatchEvent(
        new MessageEvent("message", {
          source: fakeContentWindow as unknown as Window,
          data: { type: "loaded", id: "SolidHalf", version: 1 },
        })
      );
      expect(postedToSandbox).toHaveLength(2);
      expect(postedToSandbox[1]).toMatchObject({ type: "step", id: "SolidHalf", version: 1 });

      // Valid sandbox frame (including out-of-range/NaN values clamped safely to [0..1])
      const rawOut = new Float32Array(264);
      rawOut[0] = 0.8;
      rawOut[1] = 0.4;
      rawOut[2] = 0.2;
      rawOut[3] = 5.0; // clamped to 1.0
      rawOut[4] = Number.NaN; // clamped to 0.0
      rawOut[5] = -2.0; // clamped to 0.0
      window.dispatchEvent(
        new MessageEvent("message", {
          source: fakeContentWindow as unknown as Window,
          data: { type: "frame", id: "SolidHalf", version: 1, out: rawOut },
        })
      );

      // Next render applies brightness (0.5) ONCE to the sandboxed unscaled frame
      renderer._computeTargetLeds(1016, 16);
      expect(renderer.target[0][0]).toBeCloseTo(0.4, 5);
      expect(renderer.target[0][1]).toBeCloseTo(0.2, 5);
      expect(renderer.target[0][2]).toBeCloseTo(0.1, 5);
      expect(renderer.target[1][0]).toBeCloseTo(0.5, 5);
      expect(renderer.target[1][1]).toBeCloseTo(0.0, 5);
      expect(renderer.target[1][2]).toBeCloseTo(0.0, 5);

      // Hardware live stream frame must always win AND stop sending frames to the sandbox
      const callsBeforeLive = fakeContentWindow.postMessage.mock.calls.length;
      const liveBytes = new Uint8Array(264);
      liveBytes[0] = 255;
      liveBytes[1] = 0;
      liveBytes[2] = 0;
      renderer.setLiveActive(true);
      renderer.setLiveFrame(liveBytes);
      renderer._computeTargetLeds(1032, 16);
      expect(renderer.target[0][0]).toBeCloseTo(1.0, 5);
      expect(renderer.target[0][1]).toBeCloseTo(0.0, 5);
      expect(renderer.target[0][2]).toBeCloseTo(0.0, 5);
      expect(fakeContentWindow.postMessage.mock.calls.length).toBe(callsBeforeLive);

      // Stopping renderer cleans up the sandbox iframe
      renderer.stop();
      expect(document.querySelectorAll("iframe")).toHaveLength(0);
    } finally {
      createElementSpy.mockRestore();
    }
  });
});

describe("led-renderer shared-JS execution parity (via isolated sandbox runtime)", () => {
  afterEach(() => {
    window.EngramLedRenderer?.clearCatalogEffects?.();
  });

  it("exposes exact 88-LED frozen geometry table matching led_engine.rs", () => {
    const leds = window.EngramLedRenderer?.LEDS;
    expect(leds).toBeDefined();
    expect(leds).toHaveLength(88);
    expect(Object.isFrozen(leds)).toBe(true);
    expect(Object.isFrozen(leds![0])).toBe(true);
    expect(leds![0]).toMatchObject({ i: 0, col: 1, row: 0, isLogo: false });
    expect(leds![83].isLogo).toBe(false);
    expect(leds![84]).toMatchObject({ i: 84, col: 8, row: 7, isLogo: true, contour: 0, halo: 0 });
    expect(leds![87]).toMatchObject({ i: 87, col: 8, row: 5, isLogo: true });
  });

  it("executes actual matrix.js, plasma.js, candle.js, and fire.js with finite [0..1] outputs", () => {
    const specs: Array<{ id: string; file: string }> = [
      { id: "Matrix", file: "matrix.js" },
      { id: "Plasma", file: "plasma.js" },
      { id: "Candle", file: "candle.js" },
      { id: "Fire", file: "fire.js" },
    ];

    const sandbox = createIsolatedSandboxHarness();
    for (const { id, file } of specs) {
      const loaded = sandbox.load(id, loadEffectSource(file));
      expect(loaded).toEqual({ ok: true, error: null });
      const { out, error } = sandbox.step(0.75, 0.02, 1.0, [1, 1, 1]);
      expect(error).toBeNull();
      expect(out).not.toBeNull();
      expect(out!.length).toBe(264);
      let maxVal = 0;
      for (let i = 0; i < out!.length; i++) {
        expect(Number.isFinite(out![i])).toBe(true);
        expect(out![i]).toBeGreaterThanOrEqual(0);
        expect(out![i]).toBeLessThanOrEqual(1.0001);
        if (out![i] > maxVal) maxVal = out![i];
      }
      expect(maxVal).toBeGreaterThan(0.05);
    }
  });

  it("applies Matrix and Plasma vars recoloring cleanly with exact RGB conversion", () => {
    const sandbox = createIsolatedSandboxHarness();

    // Matrix default: green dominates over blue
    expect(sandbox.load("Matrix", loadEffectSource("matrix.js")).ok).toBe(true);
    const defaultMatrix = Float32Array.from(sandbox.step(0.6, 0.02, 1.0, [1, 1, 1]).out!);
    let defGreen = 0;
    let defBlue = 0;
    for (let i = 0; i < 88; i++) {
      defGreen += defaultMatrix[i * 3 + 1];
      defBlue += defaultMatrix[i * 3 + 2];
    }
    expect(defGreen).toBeGreaterThan(defBlue * 1.5);

    // Recolor Matrix to blue
    sandbox.setVars({ head_color: "#c0e8ff", trail_color: "#0030ff" });
    const blueMatrix = Float32Array.from(sandbox.step(0.6, 0.02, 1.0, [1, 1, 1]).out!);
    let newGreen = 0;
    let newBlue = 0;
    for (let i = 0; i < 88; i++) {
      newGreen += blueMatrix[i * 3 + 1];
      newBlue += blueMatrix[i * 3 + 2];
    }
    expect(newBlue).toBeGreaterThan(newGreen * 1.5);

    // Recolor Plasma palette to pure red shades
    expect(
      sandbox.load("Plasma", loadEffectSource("plasma.js"), {
        palette: ["#300000", "#ff0000"],
      }).ok
    ).toBe(true);
    const redPlasma = Float32Array.from(sandbox.step(1.2, 0.02, 1.0, [1, 1, 1]).out!);
    let redSum = 0;
    let gbSum = 0;
    for (let i = 0; i < 88; i++) {
      redSum += redPlasma[i * 3];
      gbSum += redPlasma[i * 3 + 1] + redPlasma[i * 3 + 2];
    }
    expect(redSum).toBeGreaterThan(10);
    expect(gbSum).toBeCloseTo(0, 5);
  });

  it("runs Fire stateful heat simulation across frames and honors include_logo", () => {
    const sandbox = createIsolatedSandboxHarness();
    expect(sandbox.load("Fire", loadEffectSource("fire.js")).ok).toBe(true);

    const frame0 = Float32Array.from(sandbox.step(0.0, 0.0, 1.0, [1, 1, 1]).out!);
    let frameN = frame0;
    for (let f = 1; f <= 12; f++) {
      frameN = Float32Array.from(sandbox.step(f * 0.02, 0.02, 1.0, [1, 1, 1]).out!);
    }

    let diff = 0;
    for (let i = 0; i < 264; i++) {
      diff += Math.abs(frameN[i] - frame0[i]);
    }
    expect(diff).toBeGreaterThan(1.0);

    // Disabling include_logo must extinguish LEDs 84..87
    sandbox.setVars({ include_logo: false });
    const noLogo = sandbox.step(0.3, 0.02, 1.0, [1, 1, 1]).out!;
    let logoSum = 0;
    for (let i = 84; i < 88; i++) {
      logoSum += noLogo[i * 3] + noLogo[i * 3 + 1] + noLogo[i * 3 + 2];
    }
    expect(logoSum).toBeCloseTo(0, 5);
  });

  it("catches broken syntax and runtime-throwing scripts safely inside the sandbox", () => {
    const sandbox = createIsolatedSandboxHarness();

    const syntaxRes = sandbox.load("BrokenSyntax", "({ render( { invalid syntax");
    expect(syntaxRes.ok).toBe(false);
    expect(syntaxRes.error).toBeTruthy();

    const runtimeLoaded = sandbox.load(
      "ThrowsAtRuntime",
      `({
        meta: { name: "ThrowsAtRuntime", description: "" },
        schema: {},
        render() { throw new Error("boom in render"); }
      })`
    );
    expect(runtimeLoaded.ok).toBe(true);

    const stepRes = sandbox.step(0, 0.02, 1, [1, 1, 1]);
    expect(stepRes.out).toBeNull();
    expect(stepRes.error).toContain("boom in render");
  });

  it("starter custom effect template compiles and renders finite values", () => {
    const sandbox = createIsolatedSandboxHarness();
    const source = buildCustomEffectTemplate("aurora_test");
    expect(sandbox.load("aurora_test", source)).toEqual({ ok: true, error: null });

    const { out, error } = sandbox.step(0.5, 0.02, 1.0, [1, 1, 1]);
    expect(error).toBeNull();
    expect(out).not.toBeNull();
    for (let i = 0; i < 264; i++) {
      expect(Number.isFinite(out![i])).toBe(true);
      expect(out![i]).toBeGreaterThanOrEqual(0);
      expect(out![i]).toBeLessThanOrEqual(1);
    }
  });

  it("all 11 built-in effects compile, render finite outputs, and recolor via vars", () => {
    const allSpecs: Array<{
      id: string;
      file: string;
      overrideVars: Record<string, string | string[] | number | boolean>;
      t: number;
    }> = [
      { id: "None", file: "none.js", overrideVars: { color: "#00ff00" }, t: 0.2 },
      { id: "Radar", file: "radar.js", overrideVars: { beam_color: "#00ff00", hub_color: "#00ff00" }, t: 0.4 },
      { id: "Ripple", file: "ripple.js", overrideVars: { inner_color: "#00ff00", outer_color: "#00ff00" }, t: 0.4 },
      { id: "Rain", file: "rain.js", overrideVars: { drop_color: "#00ff00", tip_color: "#00ff00" }, t: 0.6 },
      { id: "Matrix", file: "matrix.js", overrideVars: { head_color: "#ff0000", trail_color: "#ff0000" }, t: 0.6 },
      { id: "Plasma", file: "plasma.js", overrideVars: { palette: ["#000022", "#0000ff"] }, t: 0.5 },
      { id: "Waves", file: "waves.js", overrideVars: { crest_color: "#ff0000", trough_color: "#220000" }, t: 0.5 },
      { id: "Spiral", file: "spiral.js", overrideVars: { primary_color: "#00ff00", secondary_color: "#00ff00" }, t: 0.5 },
      { id: "Heartbeat", file: "heartbeat.js", overrideVars: { core_color: "#00ff00", halo_color: "#00ff00" }, t: 0.18 },
      { id: "Candle", file: "candle.js", overrideVars: { flame_color: "#0022ff", tip_color: "#88ccff" }, t: 0.5 },
      { id: "Fire", file: "fire.js", overrideVars: { palette: ["#000000", "#0000aa", "#0088ff"] }, t: 0.5 },
    ];

    const sandbox = createIsolatedSandboxHarness();
    for (const spec of allSpecs) {
      expect(sandbox.load(spec.id, loadEffectSource(spec.file))).toEqual({ ok: true, error: null });

      let before = Float32Array.from(sandbox.step(spec.t, 0.02, 1.0, [1, 1, 1]).out!);
      if (spec.id === "Fire") {
        for (let f = 1; f <= 8; f++) {
          before = Float32Array.from(sandbox.step(f * 0.02, 0.02, 1.0, [1, 1, 1]).out!);
        }
      }
      for (let i = 0; i < 264; i++) {
        expect(Number.isFinite(before[i])).toBe(true);
        expect(before[i]).toBeGreaterThanOrEqual(0);
        expect(before[i]).toBeLessThanOrEqual(1.0001);
      }

      sandbox.setVars(spec.overrideVars);
      sandbox.reset();
      let after = Float32Array.from(sandbox.step(spec.t, 0.02, 1.0, [1, 1, 1]).out!);
      if (spec.id === "Fire") {
        for (let f = 1; f <= 8; f++) {
          after = Float32Array.from(sandbox.step(f * 0.02, 0.02, 1.0, [1, 1, 1]).out!);
        }
      }

      let totalDiff = 0;
      for (let i = 0; i < 264; i++) {
        totalDiff += Math.abs(after[i] - before[i]);
      }
      expect(totalDiff, `effect ${spec.id} did not change when recolored via vars`).toBeGreaterThan(0.5);
    }
  });

  it("matches led_engine.rs exact math for stock(), noise2(), paletteOut(), and unscaled ctx.prev", () => {
    const sandbox = createIsolatedSandboxHarness();
    expect(
      sandbox.load(
        "HelperProbe",
        `({
          meta: { name: "HelperProbe", description: "" },
          schema: {},
          render(ctx, vars, state, LEDS, out) {
            const st = ctx.stock(0xff1030, 0.5);
            ctx.set(out, 0, st[0], st[1], st[2]);
            const n = ctx.noise2(1.25, 2.75);
            ctx.set(out, 1, n, n, n);
            ctx.paletteOut([[1, 0, 0], [0, 1, 0], [0, 0, 1]], 0.25, out, 2);
            ctx.paletteOut([[0.2, 0.4, 0.6]], 0.9, out, 3);
            ctx.paletteOut([[1, 0, 0], [0, 0, 1]], 1.5, out, 4);
            // Echo previous frame LED 0 into LED 5 to verify ctx.prev stays unscaled
            ctx.set(out, 5, ctx.prev[0], ctx.prev[1], ctx.prev[2]);
          }
        })`
      ).ok
    ).toBe(true);

    const f0 = Float32Array.from(sandbox.step(0, 0, 1, [1, 1, 1]).out!);
    expect(f0[0]).toBeCloseTo(Math.sqrt(1.0 * 0.5), 5);
    expect(f0[1]).toBeCloseTo(Math.sqrt((0x10 / 255) * 0.5), 5);
    expect(f0[2]).toBeCloseTo(Math.sqrt((0x30 / 255) * 0.5), 5);
    expect(f0[3]).toBeGreaterThanOrEqual(0);
    expect(f0[3]).toBeLessThanOrEqual(1);
    // paletteOut at k=0.25 across 3 stops -> halfway between [1,0,0] and [0,1,0]
    expect(f0[6]).toBeCloseTo(0.5, 5);
    expect(f0[7]).toBeCloseTo(0.5, 5);
    expect(f0[8]).toBeCloseTo(0.0, 5);
    // 1-stop palette returns stop 0
    expect(f0[9]).toBeCloseTo(0.2, 5);
    expect(f0[10]).toBeCloseTo(0.4, 5);
    expect(f0[11]).toBeCloseTo(0.6, 5);
    // k > 1 clamps to last stop
    expect(f0[12]).toBeCloseTo(0.0, 5);
    expect(f0[14]).toBeCloseTo(1.0, 5);
    // Frame 0 prev is zero; frame 1 prev matches frame 0 unscaled output
    expect(f0[15]).toBeCloseTo(0.0, 5);
    const f1 = Float32Array.from(sandbox.step(0.02, 0.02, 1, [1, 1, 1]).out!);
    expect(f1[15]).toBeCloseTo(f0[0], 5);
    expect(f1[16]).toBeCloseTo(f0[1], 5);
    expect(f1[17]).toBeCloseTo(f0[2], 5);
  });
});

describe("led-schema helpers & vars conversion", () => {
  it("validates custom effect IDs against [A-Za-z0-9_-]{1,32}", () => {
    expect(validateEffectId("aurora_1-test")).toBeNull();
    expect(validateEffectId("A".repeat(32))).toBeNull();
    expect(validateEffectId("")).not.toBeNull();
    expect(validateEffectId("   ")).not.toBeNull();
    expect(validateEffectId("A".repeat(33))).not.toBeNull();
    expect(validateEffectId("bad id")).not.toBeNull();
    expect(validateEffectId("эффект")).not.toBeNull();
  });

  it("converts color, palette, number, and boolean schema vars cleanly", () => {
    const schema: Record<string, LedEffectSchemaControl> = {
      tint: { type: "color", default: "#ff8000" },
      palette: { type: "palette", default: ["#000000", "#ffffff"], min_stops: 2, max_stops: 4 },
      decay: { type: "number", min: 1, max: 10, step: 0.5, default: 5 },
      logo: { type: "boolean", default: true },
    };

    const converted = window.EngramLedRenderer!.convertEffectVars!(schema, {
      tint: "#00ff80",
      palette: ["#ff0000", "#0000ff"],
      decay: 99,
      logo: false,
    });

    expect(converted.tint).toEqual([0, 1, 128 / 255]);
    expect(converted.palette).toEqual([
      [1, 0, 0],
      [0, 0, 1],
    ]);
    expect(converted.decay).toBe(10);
    expect(converted.logo).toBe(false);

    const normalized = normalizeEffectVars(schema, {
      tint: "not-a-hex",
      palette: ["#112233"],
      decay: -5,
    });
    expect(normalized).toEqual({
      tint: "#ff8000",
      palette: ["#000000", "#ffffff"],
      decay: 1,
      logo: true,
    });
  });

  it("clamps palette bounds into backend 2..=4 range and generates unique effect & copy IDs", () => {
    expect(resolvePaletteBounds({ type: "palette", default: ["#000000", "#ffffff"] })).toEqual({
      minStops: 2,
      maxStops: 4,
    });
    expect(
      resolvePaletteBounds({
        type: "palette",
        default: ["#000000", "#ffffff", "#ff0000"],
        min_stops: 3,
        max_stops: 3,
      })
    ).toEqual({ minStops: 3, maxStops: 3 });

    expect(makeUniqueEffectId("custom", ["Fire"])).toBe("custom");
    expect(makeUniqueEffectId("custom", ["Fire", "custom"])).toBe("custom_2");
    expect(makeUniqueEffectId("custom", ["Fire", "CUSTOM", "custom_2"])).toBe("custom_3");
    expect(makeUniqueEffectId("a".repeat(32), ["a".repeat(32)]).length).toBeLessThanOrEqual(32);

    expect(makeCopiedEffectId("Matrix", ["Matrix"])).toBe("Matrix_copy");
    expect(makeCopiedEffectId("Matrix", ["Matrix", "Matrix_copy"])).toBe("Matrix_copy_2");
    expect(makeCopiedEffectId("a".repeat(32), []).length).toBeLessThanOrEqual(32);
    expect(formatStepNumber(0.5, 0.05)).toBe("0.50");
    expect(formatStepNumber(5, 1)).toBe("5");
  });
});

describe("led-renderer color pipeline (Pulsar MAX_SCALE, single-gamma, zero blue floor)", () => {
  it("compensates Pulsar MAX_SCALE=0.8 and preserves sRGB midtones without double-gamma or blue tint", () => {
    const api = window.EngramLedRenderer!;
    const origCreateElement = document.createElement.bind(document);
    const createElementSpy = vi
      .spyOn(document, "createElement")
      .mockImplementation(((tag: string) =>
        tag === "canvas" ? makeMockCanvas() : origCreateElement(tag)
      ) as typeof document.createElement);

    try {
      const renderer = new api.FrostedLedRenderer(makeMockCanvas()) as unknown as {
        liveTarget: number[][];
        shown: number[][];
        panelImgData: { data: Uint8ClampedArray };
        logoImgData: { data: Uint8ClampedArray };
        setLiveFrame: (b: Uint8Array) => void;
        _updatePreviewBuffers: () => void;
        stop: () => void;
      };

      // 1. Pure white at Pulsar MAX_SCALE=0.8 (byte 204) reaches perceptual 1.0 and sRGB 255
      const whiteBytes = new Uint8Array(264).fill(204);
      renderer.setLiveFrame(whiteBytes);
      expect(renderer.liveTarget[0][0]).toBeCloseTo(1.0, 5);
      expect(renderer.liveTarget[0][1]).toBeCloseTo(1.0, 5);
      expect(renderer.liveTarget[0][2]).toBeCloseTo(1.0, 5);

      for (let i = 0; i < 88; i++) {
        renderer.shown[i][0] = renderer.liveTarget[i][0];
        renderer.shown[i][1] = renderer.liveTarget[i][1];
        renderer.shown[i][2] = renderer.liveTarget[i][2];
      }
      renderer._updatePreviewBuffers();
      expect(renderer.panelImgData.data[0]).toBe(255);
      expect(renderer.panelImgData.data[1]).toBe(255);
      expect(renderer.panelImgData.data[2]).toBe(255);
      expect(renderer.logoImgData.data[0]).toBe(255);
      expect(renderer.logoImgData.data[1]).toBe(255);
      expect(renderer.logoImgData.data[2]).toBe(255);

      // 2. Live Station Plasma midtone orange [162, 36, 0] stays bright orange with B=0
      const orangeBytes = new Uint8Array(264);
      for (let i = 0; i < 88; i++) {
        orangeBytes[i * 3] = 162;
        orangeBytes[i * 3 + 1] = 36;
        orangeBytes[i * 3 + 2] = 0;
      }
      renderer.setLiveFrame(orangeBytes);
      expect(renderer.liveTarget[0][0]).toBeCloseTo(Math.sqrt(162 / 204), 5);
      expect(renderer.liveTarget[0][1]).toBeCloseTo(Math.sqrt(36 / 204), 5);
      expect(renderer.liveTarget[0][2]).toBe(0);

      for (let i = 0; i < 88; i++) {
        renderer.shown[i][0] = renderer.liveTarget[i][0];
        renderer.shown[i][1] = renderer.liveTarget[i][1];
        renderer.shown[i][2] = renderer.liveTarget[i][2];
      }
      renderer._updatePreviewBuffers();
      expect(renderer.panelImgData.data[0]).toBe(227);
      expect(renderer.panelImgData.data[1]).toBe(107);
      expect(renderer.panelImgData.data[2]).toBe(0);
      expect(renderer.logoImgData.data[0]).toBe(227);
      expect(renderer.logoImgData.data[1]).toBe(107);
      expect(renderer.logoImgData.data[2]).toBe(0);

      renderer.stop();
    } finally {
      createElementSpy.mockRestore();
    }
  });
});
