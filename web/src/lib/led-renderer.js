// ENGRAM 88-LED Frosted Glass Renderer
// Verified against Morvex885/pulsar v0.7.0:
// - satellite/crates/pulsar-hw/src/led_fx.rs (PANEL_XY, panel_effect, hsv, stock, smoothstep)
// - satellite/crates/pulsar-hw/src/led_panel.rs (stadium contour, voice overlays, mute_logo)
// - satellite/crates/pulsar-hw/src/leds.rs (gamma-2 output, speed scaling, layer fade)

(function (global) {
  "use strict";

  const TAU = Math.PI * 2;
  const PANEL_LEDS = 84;
  const PANEL_LOGO_LEDS = 4;

  // Exact 88-LED physical coordinates on Yandex Station 2 (15x13 staggered grid):
  // indices 0..83 = panel, indices 84..87 = 4 center logo LEDs.
  const PANEL_XY = [
    [1, 0], [3, 0], [5, 0], [7, 0], [9, 0], [11, 0], [13, 0],
    [0, 1], [2, 1], [4, 1], [6, 1], [8, 1], [10, 1], [12, 1], [14, 1],
    [1, 2], [3, 2], [5, 2], [7, 2], [9, 2], [11, 2], [13, 2],
    [0, 3], [2, 3], [4, 3], [6, 3], [8, 3], [10, 3], [12, 3], [14, 3],
    [1, 4], [3, 4], [5, 4], [7, 4], [9, 4], [11, 4], [13, 4],
    [0, 5], [2, 5], [12, 5], [14, 5],
    [1, 6], [13, 6],
    [0, 7], [2, 7], [12, 7], [14, 7],
    [1, 8], [3, 8], [5, 8], [7, 8], [9, 8], [11, 8], [13, 8],
    [0, 9], [2, 9], [4, 9], [6, 9], [8, 9], [10, 9], [12, 9], [14, 9],
    [1, 10], [3, 10], [5, 10], [7, 10], [9, 10], [11, 10], [13, 10],
    [0, 11], [2, 11], [4, 11], [6, 11], [8, 11], [10, 11], [12, 11], [14, 11],
    [1, 12], [3, 12], [5, 12], [7, 12], [9, 12], [11, 12], [13, 12],
    [8, 7], [6, 7], [6, 5], [8, 5],
  ];

  // Effects that actually consume user RGB (Matrix and Plasma ignore user color).
  const RGB_SUPPORTED_EFFECTS = Object.freeze([
    "None",
    "Radar",
    "Ripple",
    "Rain",
    "Waves",
    "Spiral",
    "Heartbeat",
  ]);

  const CX = 7.0;
  const CY = 6.0;
  const HALF = 3.0;
  const RAD = 2.0;
  const PERIMETER = 4.0 * HALF + TAU * RAD;
  const VIOLET_HEX = 0x5a12ff;
  const MUTE_LOGO_HEX = 0x500000;

  function clamp01(v) {
    if (!Number.isFinite(v)) return 0;
    return v < 0 ? 0 : v > 1 ? 1 : v;
  }

  function smoothstep(e0, e1, x) {
    const t = clamp01((x - e0) / (e1 - e0));
    return t * t * (3.0 - 2.0 * t);
  }

  function hsv(h, s, v) {
    let hh = h % 1.0;
    if (hh < 0) hh += 1.0;
    const i = Math.floor(hh * 6.0);
    const f = hh * 6.0 - i;
    const p = v * (1.0 - s);
    const q = v * (1.0 - f * s);
    const t = v * (1.0 - (1.0 - f) * s);
    switch (i % 6) {
      case 0: return [v, t, p];
      case 1: return [q, v, p];
      case 2: return [p, v, t];
      case 3: return [p, q, v];
      case 4: return [t, p, v];
      default: return [v, p, q];
    }
  }

  function stock(rgbHex, k) {
    const kk = Math.max(0, k);
    return [
      Math.sqrt((((rgbHex >> 16) & 0xff) / 255.0) * kk),
      Math.sqrt((((rgbHex >> 8) & 0xff) / 255.0) * kk),
      Math.sqrt(((rgbHex & 0xff) / 255.0) * kk),
    ];
  }

  function contourPos(dx, dy) {
    if (Math.abs(dx) <= HALF) {
      if (dy < 0) {
        return dx >= 0 ? dx : PERIMETER + dx;
      }
      return HALF + Math.PI * RAD + (HALF - dx);
    }
    if (dx > 0) {
      const th = Math.atan2(dy, dx - HALF);
      return HALF + RAD * (th + Math.PI / 2.0);
    }
    let ph = Math.atan2(dy, dx + HALF);
    if (ph < Math.PI / 2.0) ph += TAU;
    return 3.0 * HALF + Math.PI * RAD + RAD * (ph - Math.PI / 2.0);
  }

  // Precompute normalized coordinates + stadium contour geometry for all 88 LEDs.
  const LED_META = PANEL_XY.map(([col, row], idx) => {
    const nx = (col - 7.0) / 7.0;
    const ny = (row - 6.0) / 6.0;
    const r = Math.hypot(nx, ny);
    const angle = Math.atan2(ny, nx);

    const dx = col - CX;
    const dy = row - CY;
    const sx = Math.max(Math.abs(dx) - HALF, 0.0);
    const sd = Math.hypot(sx, dy) - RAD;
    const s = contourPos(dx, dy) / PERIMETER;
    const contour = idx < PANEL_LEDS ? 1.0 - smoothstep(0.45, 0.95, Math.abs(sd)) : 0.0;
    const halo = idx < PANEL_LEDS && sd > 0.6 ? 1.0 - smoothstep(0.75, 2.4, sd) : 0.0;

    return { col, row, nx, ny, r, angle, dx, dy, s, contour, halo };
  });

  function evalPanelEffect(name, c, bri, t, out) {
    const sat = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]);
    const plain = sat < 0.1;

    for (let i = 0; i < PANEL_LEDS + PANEL_LOGO_LEDS; i++) {
      const m = LED_META[i];
      let rgb = [0, 0, 0];

      switch (name) {
        case "Radar": {
          const sweep = ((t * 0.5) % 1.0) * TAU;
          const d = (((sweep - m.angle) % TAU) + TAU) % TAU;
          const k = d < 1.2 ? Math.exp(-d * 1.8) : 0.0;
          const hub = m.r < 0.25 ? 0.6 : 0.0;
          const base = plain ? hsv((t / 8.0) % 1.0, 1.0, 1.0) : c;
          const amp = Math.max(k, hub);
          rgb = [base[0] * amp, base[1] * amp, base[2] * amp];
          break;
        }
        case "Ripple": {
          const k = 0.5 + 0.5 * Math.cos(TAU * (m.r * 1.6 - ((t * 0.55) % 1.0)));
          const base = plain ? hsv(((t / 14.0) % 1.0 + m.r * 0.15) % 1.0, 1.0, 1.0) : c;
          const amp = k * k * k;
          rgb = [base[0] * amp, base[1] * amp, base[2] * amp];
          break;
        }
        case "Rain":
        case "Matrix": {
          const phase = Math.abs(Math.sin(m.nx * 3.7));
          const speed = 0.7 + 0.9 * phase;
          const head = (((t * speed) % 1.4 + phase) % 1.4) - 0.2;
          const ry = m.row / 12.0;
          const behind = head - ry;
          const k = behind >= 0.0 && behind <= 0.45 ? Math.exp(-behind * 5.0) : 0.0;
          if (name === "Matrix") {
            rgb = behind < 0.06 ? stock(0xd8ffe0, k) : stock(0x00ff30, k * 0.85);
          } else {
            const base = plain ? hsv(0.62, 0.9, 1.0) : c;
            rgb = [base[0] * k, base[1] * k, base[2] * k];
          }
          break;
        }
        case "Plasma": {
          const v =
            Math.sin(m.nx * 2.6 + (t % TAU)) +
            Math.sin(m.ny * 2.2 + ((t * 0.7) % TAU)) +
            Math.sin((m.nx + m.ny) * 1.8 + ((t * 0.5) % TAU)) +
            Math.sin(m.r * 3.0 - ((t * 0.6) % TAU));
          rgb = hsv((((v / 4.0) * 0.35 + 0.55) % 1.0 + 1.0) % 1.0, 1.0, 1.0);
          break;
        }
        case "Waves": {
          const k = 0.5 + 0.5 * Math.sin(TAU * (m.ny * 0.9 - ((t * 0.35) % 1.0)) + m.nx * 1.4);
          const base = plain ? hsv(0.55, 0.9, 1.0) : c;
          const amp = 0.12 + 0.88 * k * k;
          rgb = [base[0] * amp, base[1] * amp, base[2] * amp];
          break;
        }
        case "Spiral": {
          const k = 0.5 + 0.5 * Math.cos(m.angle * 2.0 + m.r * 4.0 - ((t * 3.0) % TAU));
          const base = plain ? hsv(((t / 10.0) % 1.0 + m.r * 0.2) % 1.0, 1.0, 1.0) : c;
          const amp = k * k;
          rgb = [base[0] * amp, base[1] * amp, base[2] * amp];
          break;
        }
        case "Heartbeat": {
          const p = (t % 1.2) / 1.2;
          const pulse =
            Math.exp(-Math.pow((p - 0.15) / 0.09, 2)) +
            0.7 * Math.exp(-Math.pow((p - 0.42) / 0.09, 2));
          const base = plain ? stock(0xff1030, 1.0) : c;
          const amp = Math.exp(-m.r * m.r * 2.2) * Math.min(1.0, pulse);
          rgb = [base[0] * amp, base[1] * amp, base[2] * amp];
          break;
        }
        default: {
          // "None" or unknown -> solid user color
          rgb = [c[0], c[1], c[2]];
          break;
        }
      }

      out[i][0] = rgb[0] * bri;
      out[i][1] = rgb[1] * bri;
      out[i][2] = rgb[2] * bri;
    }
  }

  function evalVoiceOverlay(voiceState, elapsedMs, out) {
    if (voiceState === "listening") {
      const RISE = 450.0;
      if (elapsedMs < RISE) {
        const front = 4.8 - (9.8 * elapsedMs) / RISE;
        for (let i = 0; i < PANEL_LEDS; i++) {
          const m = LED_META[i];
          const k = smoothstep(front - 0.8, front + 0.8, m.dy);
          const col = stock(VIOLET_HEX, k * (m.contour + 0.35 * m.halo));
          out[i][0] = col[0];
          out[i][1] = col[1];
          out[i][2] = col[2];
        }
      } else {
        const b = 0.5 * Math.cos((TAU * ((elapsedMs - RISE) % 2200.0)) / 2200.0) + 0.5;
        const contourGain = 0.35 * b + 0.65;
        for (let i = 0; i < PANEL_LEDS; i++) {
          const m = LED_META[i];
          const col = stock(VIOLET_HEX, m.contour * contourGain + m.halo * 0.35 * b);
          out[i][0] = col[0];
          out[i][1] = col[1];
          out[i][2] = col[2];
        }
      }
      for (let i = PANEL_LEDS; i < PANEL_LEDS + PANEL_LOGO_LEDS; i++) {
        out[i][0] = 0;
        out[i][1] = 0;
        out[i][2] = 0;
      }
      return true;
    }

    if (voiceState === "thinking") {
      const head = (elapsedMs % 1500.0) / 1500.0;
      for (let i = 0; i < PANEL_LEDS; i++) {
        const m = LED_META[i];
        if (m.contour <= 0) {
          out[i][0] = 0;
          out[i][1] = 0;
          out[i][2] = 0;
          continue;
        }
        const behind = ((((head - m.s) % 1.0) + 1.0) % 1.0) * PERIMETER;
        const ahead = ((((m.s - head) % 1.0) + 1.0) % 1.0) * PERIMETER;
        const k =
          behind <= 8.5
            ? 1.0 - smoothstep(4.5, 8.5, behind)
            : 1.0 - smoothstep(0.0, 1.4, ahead);
        const col = stock(VIOLET_HEX, m.contour * k);
        out[i][0] = col[0];
        out[i][1] = col[1];
        out[i][2] = col[2];
      }
      for (let i = PANEL_LEDS; i < PANEL_LEDS + PANEL_LOGO_LEDS; i++) {
        out[i][0] = 0;
        out[i][1] = 0;
        out[i][2] = 0;
      }
      return true;
    }

    if (voiceState === "speaking") {
      const base = 0.12 * Math.sin((TAU * elapsedMs) / 1300.0) + 0.88;
      for (let i = 0; i < PANEL_LEDS; i++) {
        const m = LED_META[i];
        const w = 0.5 * Math.sin(TAU * (m.s * 2.0 - elapsedMs / 1800.0)) + 0.5;
        const col = stock(VIOLET_HEX, m.contour * base + m.halo * 0.45 * w * w);
        out[i][0] = col[0];
        out[i][1] = col[1];
        out[i][2] = col[2];
      }
      for (let i = PANEL_LEDS; i < PANEL_LEDS + PANEL_LOGO_LEDS; i++) {
        out[i][0] = 0;
        out[i][1] = 0;
        out[i][2] = 0;
      }
      return true;
    }

    return false;
  }

  // Precompute normalized 2D Gaussian diffusion kernel for the 84 panel LEDs
  // onto a compact 28x22 milk-glass texture (upscaled bilinearly by the GPU).
  // Inset pad ensures all corner/edge LEDs ([0,1], [1,0], [14,1], [13,12], etc.)
  // sit comfortably inside the rounded-rectangle panel with zero clipping.
  const PANEL_BUF_W = 28;
  const PANEL_BUF_H = 22;

  function buildPanelKernel(bw, bh, sigma) {
    const pixelCount = bw * bh;
    const invTwoSigmaSq = 1.0 / (2.0 * sigma * sigma);
    const offsets = new Uint32Array(pixelCount + 1);
    const idxList = [];
    const weightList = [];
    const padX = 0.9;
    const padY = 0.9;

    for (let y = 0; y < bh; y++) {
      const v = -padY + (y / (bh - 1)) * (12.0 + padY * 2);
      for (let x = 0; x < bw; x++) {
        const u = -padX + (x / (bw - 1)) * (14.0 + padX * 2);
        const p = y * bw + x;
        offsets[p] = idxList.length;

        let sum = 0;
        const start = idxList.length;
        for (let i = 0; i < PANEL_LEDS; i++) {
          const m = LED_META[i];
          const dx = m.col - u;
          const dy = m.row - v;
          const w = Math.exp(-(dx * dx + dy * dy) * invTwoSigmaSq);
          if (w > 0.008) {
            idxList.push(i);
            weightList.push(w);
            sum += w;
          }
        }
        const invSum = sum > 0 ? 1.0 / sum : 0;
        for (let k = start; k < weightList.length; k++) {
          weightList[k] *= invSum;
        }
      }
    }
    offsets[pixelCount] = idxList.length;

    return {
      offsets,
      indices: new Uint8Array(idxList),
      weights: new Float32Array(weightList),
    };
  }

  const PANEL_KERNEL = buildPanelKernel(PANEL_BUF_W, PANEL_BUF_H, 1.85);

  function createGrainPattern(ctx) {
    const tile = document.createElement("canvas");
    tile.width = 96;
    tile.height = 96;
    const gctx = tile.getContext("2d");
    const img = gctx.createImageData(96, 96);
    const data = img.data;
    let seed = 0x12345678;
    for (let i = 0; i < data.length; i += 4) {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      const v = (seed >>> 24) & 0xff;
      data[i] = v;
      data[i + 1] = v;
      data[i + 2] = v;
      data[i + 3] = 9; // ~3.5% subtle frosted glass grain
    }
    gctx.putImageData(img, 0, 0);
    return ctx.createPattern(tile, "repeat");
  }

  class FrostedLedRenderer {
    constructor(bgCanvas, opts) {
      this.bgCanvas = bgCanvas;
      this.bgCtx = bgCanvas.getContext("2d", { alpha: false });
      this.previewCanvases = new Set();
      this.onVisibilityResume = (opts && opts.onVisibilityResume) || null;

      this.offscreen = document.createElement("canvas");
      this.offscreen.width = 160;
      this.offscreen.height = 96;
      this.offCtx = this.offscreen.getContext("2d", { alpha: false });

      // Compact milk-glass diffusion buffer for 84 panel LEDs (zero per-frame blur/gradients)
      this.panelBuf = document.createElement("canvas");
      this.panelBuf.width = PANEL_BUF_W;
      this.panelBuf.height = PANEL_BUF_H;
      this.panelCtx = this.panelBuf.getContext("2d", { alpha: false });
      this.panelImgData = this.panelCtx.createImageData(PANEL_BUF_W, PANEL_BUF_H);
      this._ledR = new Float32Array(PANEL_LEDS);
      this._ledG = new Float32Array(PANEL_LEDS);
      this._ledB = new Float32Array(PANEL_LEDS);

      // 2x2 bilinear buffer for the 4 center logo LEDs (indices 84..87)
      this.logoBuf = document.createElement("canvas");
      this.logoBuf.width = 2;
      this.logoBuf.height = 2;
      this.logoCtx = this.logoBuf.getContext("2d", { alpha: false });
      this.logoImgData = this.logoCtx.createImageData(2, 2);

      // Per-canvas cached static housing + glass rim + stadium bezel + Path2D geometry
      this._previewCache = new WeakMap();

      this.grainPattern = createGrainPattern(this.bgCtx);
      this.reducedMotion =
        typeof window !== "undefined" &&
        window.matchMedia &&
        window.matchMedia("(prefers-reduced-motion: reduce)").matches;

      this.state = {
        synced: false,
        source: "offline",
        on: true,
        brightness: 0.75,
        color_brightness: 1.0,
        rgb: [1.0, 1.0, 1.0],
        effect: "None",
        led_speed: 1.0,
        voice_indication: true,
        voice_state: "idle",
        mic_muted: false,
      };

      this.shown = Array.from({ length: 88 }, () => [0, 0, 0]);
      this.target = Array.from({ length: 88 }, () => [0, 0, 0]);
      this.liveTarget = Array.from({ length: 88 }, () => [0, 0, 0]);
      this.liveActive = false;
      this.hasLiveFrame = false;
      this.phase = 0;
      this.lastTs = 0;
      this.voiceStartTs = performance.now();
      this.lastVoiceState = "idle";
      this.rafId = 0;
      this.running = false;
      this.staticDirty = true;

      this._boundLoop = this._loop.bind(this);
      this._boundResize = this.resize.bind(this);
      this._boundVis = this._handleVisibility.bind(this);

      window.addEventListener("resize", this._boundResize, { passive: true });
      document.addEventListener("visibilitychange", this._boundVis);
      this.resize();
    }

    attachPreview(canvas) {
      if (!canvas) return;
      this.previewCanvases.add(canvas);
      this._updatePreviewBuffers();
      this._renderPreviewCanvas(canvas);
    }

    detachPreview(canvas) {
      if (canvas) this.previewCanvases.delete(canvas);
    }

    setState(next) {
      if (!next) return;
      const prevVoice = this.state.voice_state;
      Object.assign(this.state, next);
      if (this.state.voice_state !== prevVoice) {
        this.voiceStartTs = performance.now();
        this.lastVoiceState = this.state.voice_state;
      }
      this.staticDirty = true;
      if (this.reducedMotion && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
    }

    setLiveFrame(bytes264) {
      if (!bytes264 || bytes264.length !== 264) return;
      for (let i = 0; i < 88; i++) {
        const base = i * 3;
        this.liveTarget[i][0] = Math.sqrt(clamp01(bytes264[base] / 255.0));
        this.liveTarget[i][1] = Math.sqrt(clamp01(bytes264[base + 1] / 255.0));
        this.liveTarget[i][2] = Math.sqrt(clamp01(bytes264[base + 2] / 255.0));
      }
      this.hasLiveFrame = true;
      this.staticDirty = true;
      if (this.reducedMotion && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
    }

    setLiveActive(active) {
      const next = Boolean(active);
      if (this.liveActive === next) return;
      this.liveActive = next;
      if (!next) {
        this.hasLiveFrame = false;
      }
      this.staticDirty = true;
      if (this.reducedMotion && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
    }

    clearLiveFrame() {
      this.liveActive = false;
      this.hasLiveFrame = false;
      this.staticDirty = true;
      if (this.reducedMotion && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
    }

    resize() {
      const w = Math.max(320, window.innerWidth);
      const h = Math.max(240, window.innerHeight);
      // 0.5x viewport buffer (capped at 720x450): crisp enough for frosted grain, light for low-power servers.
      this.bgCanvas.width = Math.round(Math.min(720, Math.max(320, w * 0.50)));
      this.bgCanvas.height = Math.round(Math.min(450, Math.max(200, h * 0.50)));
      this.staticDirty = true;
      if (this.reducedMotion && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
    }

    start() {
      if (this.running) return;
      this.running = true;
      this.lastTs = performance.now();
      if (this.reducedMotion) {
        this._renderFrame(this.lastTs, 0);
      } else if (!document.hidden) {
        this.rafId = requestAnimationFrame(this._boundLoop);
      }
    }

    stop() {
      this.running = false;
      if (this.rafId) {
        cancelAnimationFrame(this.rafId);
        this.rafId = 0;
      }
      window.removeEventListener("resize", this._boundResize);
      document.removeEventListener("visibilitychange", this._boundVis);
    }

    _handleVisibility() {
      if (document.hidden) {
        if (this.rafId) {
          cancelAnimationFrame(this.rafId);
          this.rafId = 0;
        }
      } else if (this.running) {
        if (this.onVisibilityResume) this.onVisibilityResume();
        this.lastTs = performance.now();
        if (this.reducedMotion) {
          this._renderFrame(this.lastTs, 0);
        } else {
          this.rafId = requestAnimationFrame(this._boundLoop);
        }
      }
    }

    _loop(now) {
      if (!this.running || document.hidden) return;
      const dtMs = Math.min(100, Math.max(0, now - this.lastTs));
      this.lastTs = now;
      this._renderFrame(now, dtMs);
      this.rafId = requestAnimationFrame(this._boundLoop);
    }

    _computeTargetLeds(now, dtMs) {
      const st = this.state;
      const isOffline = st.source === "offline";
      const usingLive = this.liveActive && this.hasLiveFrame;

      if (usingLive) {
        for (let i = 0; i < 88; i++) {
          this.target[i][0] = this.liveTarget[i][0];
          this.target[i][1] = this.liveTarget[i][1];
          this.target[i][2] = this.liveTarget[i][2];
        }
      } else {
        const speed = isOffline ? 0 : Math.max(0.25, Math.min(4.0, st.led_speed || 1.0));
        if (!this.reducedMotion && !isOffline) {
          this.phase += (dtMs / 1000.0) * speed;
        }

        const activeVoice =
          st.voice_indication &&
          (st.voice_state === "listening" ||
            st.voice_state === "thinking" ||
            st.voice_state === "speaking");

        if (activeVoice) {
          evalVoiceOverlay(st.voice_state, now - this.voiceStartTs, this.target);
        } else if (!st.on) {
          for (let i = 0; i < 88; i++) {
            this.target[i][0] = 0;
            this.target[i][1] = 0;
            this.target[i][2] = 0;
          }
        } else {
          const rgb = Array.isArray(st.rgb) && st.rgb.length === 3 ? st.rgb : [1, 1, 1];
          const bri = clamp01(st.brightness ?? 0.75);
          evalPanelEffect(st.effect || "None", rgb, bri, this.phase, this.target);
        }

        if (st.mic_muted || st.voice_state === "red_muted") {
          const muteCol = stock(MUTE_LOGO_HEX, 1.0);
          for (let i = PANEL_LEDS; i < PANEL_LEDS + PANEL_LOGO_LEDS; i++) {
            this.target[i][0] = muteCol[0];
            this.target[i][1] = muteCol[1];
            this.target[i][2] = muteCol[2];
          }
        }
      }

      const dim = !usingLive && isOffline ? 0.35 : 1.0;
      const blend = this.reducedMotion ? 1.0 : Math.min(1.0, (dtMs / 180.0) + 0.14);
      for (let i = 0; i < 88; i++) {
        for (let ch = 0; ch < 3; ch++) {
          const goal = this.target[i][ch] * dim;
          this.shown[i][ch] += (goal - this.shown[i][ch]) * blend;
        }
      }
    }

    _renderFrame(now, dtMs) {
      const hasPreviews = this.previewCanvases.size > 0;
      const bgVisible =
        typeof document !== "undefined" &&
        document.body &&
        document.body.classList.contains("ambient-focus");

      this._computeTargetLeds(now, dtMs);

      if (!hasPreviews && !bgVisible) return;

      // 1. Full-viewport ambient background (only rendered in Focus mode)
      if (bgVisible) {
        const ow = this.offscreen.width;
        const oh = this.offscreen.height;
        const octx = this.offCtx;
        octx.fillStyle = "#0B1018";
        octx.fillRect(0, 0, ow, oh);

        const padX = ow * 0.08;
        const padY = oh * 0.10;
        const spanX = ow - padX * 2;
        const spanY = oh - padY * 2;
        const radius = Math.max(18, Math.min(ow, oh) * 0.26);

        octx.globalCompositeOperation = "lighter";
        for (let i = 0; i < 88; i++) {
          const led = this.shown[i];
          const r = Math.round(clamp01(led[0]) * clamp01(led[0]) * 255);
          const g = Math.round(clamp01(led[1]) * clamp01(led[1]) * 255);
          const b = Math.round(clamp01(led[2]) * clamp01(led[2]) * 255);
          if (r + g + b < 3) continue;

          const m = LED_META[i];
          const px = padX + (m.col / 14.0) * spanX;
          const py = padY + (m.row / 12.0) * spanY;
          const grad = octx.createRadialGradient(px, py, 0, px, py, radius);
          grad.addColorStop(0, `rgba(${r},${g},${b},0.45)`);
          grad.addColorStop(0.42, `rgba(${r},${g},${b},0.20)`);
          grad.addColorStop(0.75, `rgba(${r},${g},${b},0.06)`);
          grad.addColorStop(1, "rgba(0,0,0,0)");
          octx.fillStyle = grad;
          octx.fillRect(px - radius, py - radius, radius * 2, radius * 2);
        }
        octx.globalCompositeOperation = "source-over";

        const bw = this.bgCanvas.width;
        const bh = this.bgCanvas.height;
        const bctx = this.bgCtx;
        bctx.fillStyle = "#0B1018";
        bctx.fillRect(0, 0, bw, bh);

        bctx.save();
        bctx.filter = "blur(28px)";
        bctx.globalAlpha = 0.92;
        bctx.drawImage(this.offscreen, -bw * 0.08, -bh * 0.08, bw * 1.16, bh * 1.16);
        bctx.restore();

        if (this.grainPattern) {
          bctx.fillStyle = this.grainPattern;
          bctx.fillRect(0, 0, bw, bh);
        }
        const vig = bctx.createRadialGradient(
          bw * 0.5,
          bh * 0.45,
          Math.min(bw, bh) * 0.25,
          bw * 0.5,
          bh * 0.5,
          Math.max(bw, bh) * 0.78
        );
        vig.addColorStop(0, "rgba(11, 16, 24, 0.11)");
        vig.addColorStop(1, "rgba(11, 16, 24, 0.62)");
        bctx.fillStyle = vig;
        bctx.fillRect(0, 0, bw, bh);
      }

      // 2. Station 2 frosted-glass previews (Station card & Light settings dialog)
      if (hasPreviews) {
        this._updatePreviewBuffers();
        this._renderPreviews();
      }
    }

    _updatePreviewBuffers() {
      // Gamma-2 convert 84 panel LEDs with mild vibrancy gain for thick milk-glass look
      const ledR = this._ledR;
      const ledG = this._ledG;
      const ledB = this._ledB;
      for (let i = 0; i < PANEL_LEDS; i++) {
        const led = this.shown[i];
        const r = clamp01(led[0]);
        const g = clamp01(led[1]);
        const b = clamp01(led[2]);
        ledR[i] = r * r * 276;
        ledG[i] = g * g * 276;
        ledB[i] = b * b * 276;
      }

      // Sparse normalized Gaussian convolution onto 24x20 buffer (0 allocations)
      const data = this.panelImgData.data;
      const { offsets, indices, weights } = PANEL_KERNEL;
      const pixelCount = PANEL_BUF_W * PANEL_BUF_H;
      for (let p = 0; p < pixelCount; p++) {
        let r = 0;
        let g = 0;
        let b = 0;
        const end = offsets[p + 1];
        for (let k = offsets[p]; k < end; k++) {
          const idx = indices[k];
          const w = weights[k];
          r += ledR[idx] * w;
          g += ledG[idx] * w;
          b += ledB[idx] * w;
        }
        const di = p << 2;
        data[di] = r > 255 ? 255 : r < 9 ? 9 : r;
        data[di + 1] = g > 255 ? 255 : g < 11 ? 11 : g;
        data[di + 2] = b > 255 ? 255 : b < 16 ? 16 : b;
        data[di + 3] = 255;
      }
      this.panelCtx.putImageData(this.panelImgData, 0, 0);

      // Update 2x2 center logo buffer from LEDs 84..87:
      // [86: top-left, 87: top-right, 85: bottom-left, 84: bottom-right]
      const logoOrder = [86, 87, 85, 84];
      const ldata = this.logoImgData.data;
      let sum = 0;
      for (let q = 0; q < 4; q++) {
        const led = this.shown[logoOrder[q]];
        const r = clamp01(led[0]);
        const g = clamp01(led[1]);
        const b = clamp01(led[2]);
        const rr = Math.min(255, Math.round(r * r * 285));
        const gg = Math.min(255, Math.round(g * g * 285));
        const bb = Math.min(255, Math.round(b * b * 285));
        sum += rr + gg + bb;
        const qi = q << 2;
        ldata[qi] = rr;
        ldata[qi + 1] = gg;
        ldata[qi + 2] = bb;
        ldata[qi + 3] = 255;
      }
      // Subtle resting silhouette when all 4 logo LEDs are off
      if (sum < 16) {
        for (let q = 0; q < 4; q++) {
          const qi = q << 2;
          ldata[qi] = 26;
          ldata[qi + 1] = 29;
          ldata[qi + 2] = 36;
          ldata[qi + 3] = 255;
        }
      }
      this.logoCtx.putImageData(this.logoImgData, 0, 0);
    }

    _buildRoundedRectPath(x, y, w, h, r) {
      const rr = Math.min(r, w * 0.5, h * 0.5);
      const path = new Path2D();
      path.moveTo(x + rr, y);
      path.lineTo(x + w - rr, y);
      path.arcTo(x + w, y, x + w, y + rr, rr);
      path.lineTo(x + w, y + h - rr);
      path.arcTo(x + w, y + h, x + w - rr, y + h, rr);
      path.lineTo(x + rr, y + h);
      path.arcTo(x, y + h, x, y + h - rr, rr);
      path.lineTo(x, y + rr);
      path.arcTo(x, y, x + rr, y, rr);
      path.closePath();
      return path;
    }

    _buildStadiumPath(x, y, w, h) {
      // True semicircular pill/stadium path (perfectly smooth ends)
      const r = Math.min(w, h) * 0.5;
      const cy = y + h * 0.5;
      const leftCx = x + r;
      const rightCx = x + w - r;
      const path = new Path2D();
      path.arc(leftCx, cy, r, Math.PI * 0.5, Math.PI * 1.5, false);
      path.arc(rightCx, cy, r, -Math.PI * 0.5, Math.PI * 0.5, false);
      path.closePath();
      return path;
    }

    _buildRoundedTrianglePath(cx, cy, logoR) {
      // Optically centered rounded equilateral triangle pointing up
      const yTop = cy - logoR * 0.60;
      const yBot = cy + logoR * 0.40;
      const halfW = logoR * 0.56;
      const pts = [
        { x: cx, y: yTop },
        { x: cx + halfW, y: yBot },
        { x: cx - halfW, y: yBot },
      ];
      const round = 0.34;
      const path = new Path2D();
      for (let i = 0; i < 3; i++) {
        const prev = pts[(i + 2) % 3];
        const curr = pts[i];
        const next = pts[(i + 1) % 3];
        const p1x = curr.x + (prev.x - curr.x) * round;
        const p1y = curr.y + (prev.y - curr.y) * round;
        const p2x = curr.x + (next.x - curr.x) * round;
        const p2y = curr.y + (next.y - curr.y) * round;
        if (i === 0) path.moveTo(p1x, p1y);
        else path.lineTo(p1x, p1y);
        path.quadraticCurveTo(curr.x, curr.y, p2x, p2y);
      }
      path.closePath();
      return path;
    }

    _getPreviewCache(canvas) {
      const w = canvas.width;
      const h = canvas.height;
      const existing = this._previewCache.get(canvas);
      if (existing && existing.w === w && existing.h === h) {
        return existing;
      }

      // Fit rectangular Station 2 top panel (123x99mm ≈ 1.25:1) cleanly across the canvas
      const margin = 2;
      const maxW = w - margin * 2;
      const maxH = h - margin * 2;
      const aspect = 1.25;
      let pw = maxW;
      let ph = pw / aspect;
      if (ph > maxH) {
        ph = maxH;
        pw = ph * aspect;
      }
      const px = (w - pw) * 0.5;
      const py = (h - ph) * 0.5;
      const panelR = Math.min(pw, ph) * 0.14;

      const panelPath = this._buildRoundedRectPath(px, py, pw, ph, panelR);

      // Center opaque matte-black stadium bezel (true semicircular pill)
      const capW = pw * 0.585;
      const capH = ph * 0.255;
      const capX = (w - capW) * 0.5;
      const capY = (h - capH) * 0.5;
      const stadiumPath = this._buildStadiumPath(capX, capY, capW, capH);

      // Center logo circle & optically centered dark rounded triangle cutout
      const cx = w * 0.5;
      const cy = h * 0.5;
      const logoR = capH * 0.295;
      const logoPath = new Path2D();
      logoPath.arc(cx, cy, logoR, 0, TAU);
      const trianglePath = this._buildRoundedTrianglePath(cx, cy, logoR);

      const entry = {
        w,
        h,
        px,
        py,
        pw,
        ph,
        cx,
        cy,
        logoR,
        panelPath,
        stadiumPath,
        logoPath,
        trianglePath,
      };
      this._previewCache.set(canvas, entry);
      return entry;
    }

    _renderPreviewCanvas(canvas) {
      const ctx = canvas.getContext("2d");
      if (!ctx) return;
      const c = this._getPreviewCache(canvas);

      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = "high";

      // Transparent outside the rounded frosted panel
      ctx.clearRect(0, 0, c.w, c.h);

      // 1. Clipped frosted milk-glass panel (uniform edge-to-edge, no inner darkening)
      ctx.save();
      ctx.clip(c.panelPath);
      ctx.drawImage(this.panelBuf, c.px, c.py, c.pw, c.ph);
      ctx.restore();

      // 2. Crisp vector matte-black center stadium bezel
      ctx.fillStyle = "#050507";
      ctx.fill(c.stadiumPath);

      // 3. Center illuminated logo circle (4 center LEDs, bilinear 2x2 blit)
      ctx.save();
      ctx.clip(c.logoPath);
      ctx.drawImage(
        this.logoBuf,
        c.cx - c.logoR,
        c.cy - c.logoR,
        c.logoR * 2,
        c.logoR * 2
      );
      ctx.restore();

      // 4. Crisp optically centered dark rounded triangle cutout
      ctx.fillStyle = "#050507";
      ctx.fill(c.trianglePath);
    }

    _renderPreviews() {
      for (const canvas of this.previewCanvases) {
        this._renderPreviewCanvas(canvas);
      }
    }
  }

  global.EngramLedRenderer = {
    PANEL_XY,
    RGB_SUPPORTED_EFFECTS,
    FrostedLedRenderer,
  };
})(typeof window !== "undefined" ? window : globalThis);
