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
    return v > 0 ? (v < 1 ? v : 1) : 0;
  }

  function safeClamp01(v) {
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
    const kk = k > 0 ? k : 0;
    return [
      Math.sqrt((((rgbHex >> 16) & 0xff) / 255.0) * kk),
      Math.sqrt((((rgbHex >> 8) & 0xff) / 255.0) * kk),
      Math.sqrt(((rgbHex & 0xff) / 255.0) * kk),
    ];
  }

  function hash(n) {
    const s = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
    return s - Math.floor(s);
  }

  function hash2(ix, iy) {
    const s = Math.sin(ix * 127.1 + iy * 311.7) * 43758.5453123;
    return s - Math.floor(s);
  }

  function noise2(x, y) {
    const ix = Math.floor(x);
    const iy = Math.floor(y);
    const fx = x - ix;
    const fy = y - iy;
    const u = fx * fx * (3.0 - 2.0 * fx);
    const v = fy * fy * (3.0 - 2.0 * fy);
    const a = hash2(ix, iy);
    const b = hash2(ix + 1, iy);
    const c = hash2(ix, iy + 1);
    const d = hash2(ix + 1, iy + 1);
    return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
  }

  function mix(a, b, k) {
    if (typeof a === "number") return a + (b - a) * k;
    return [
      a[0] + (b[0] - a[0]) * k,
      a[1] + (b[1] - a[1]) * k,
      a[2] + (b[2] - a[2]) * k,
    ];
  }

  function set(out, i, r, g, b) {
    if (i >= 0 && i < 88) {
      const o = i * 3;
      out[o] = r;
      out[o + 1] = g;
      out[o + 2] = b;
    }
  }

  function paletteOut(pal, k, out, idx) {
    const n = pal ? pal.length : 0;
    if (n === 0 || idx < 0 || idx >= 88) return;
    const o = idx * 3;
    if (n === 1) {
      out[o] = pal[0][0];
      out[o + 1] = pal[0][1];
      out[o + 2] = pal[0][2];
      return;
    }
    const u = clamp01(k) * (n - 1);
    const seg = Math.min(n - 2, Math.floor(u));
    const f = u - seg;
    const c0 = pal[seg];
    const c1 = pal[seg + 1];
    out[o] = c0[0] + (c1[0] - c0[0]) * f;
    out[o + 1] = c0[1] + (c1[1] - c0[1]) * f;
    out[o + 2] = c0[2] + (c1[2] - c0[2]) * f;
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

  // Exact frozen 88-LED geometry table matching crates/room-calibrator/src/led_engine.rs.
  const LEDS = Object.freeze(PANEL_XY.map(([col, row], i) => {
    const nx = (col - 7.0) / 7.0;
    const ny = (row - 6.0) / 6.0;
    const r = Math.hypot(nx, ny);
    const angle = Math.atan2(ny, nx);

    const dx = col - CX;
    const dy = row - CY;
    const sx = Math.max(Math.abs(dx) - HALF, 0.0);
    const sd = Math.hypot(sx, dy) - RAD;
    const s = contourPos(dx, dy) / PERIMETER;
    const contour = i < PANEL_LEDS ? 1.0 - smoothstep(0.45, 0.95, Math.abs(sd)) : 0.0;
    const halo = i < PANEL_LEDS && sd > 0.6 ? 1.0 - smoothstep(0.75, 2.4, sd) : 0.0;

    return Object.freeze({
      i, col, row, nx, ny, r, angle, s, contour, halo,
      isLogo: i >= PANEL_LEDS,
    });
  }));

  // Internal metadata extending LEDS with unnormalized dx/dy for legacy voice overlays.
  const LED_META = LEDS.map((m) => ({
    col: m.col,
    row: m.row,
    nx: m.nx,
    ny: m.ny,
    r: m.r,
    angle: m.angle,
    dx: m.col - CX,
    dy: m.row - CY,
    s: m.s,
    contour: m.contour,
    halo: m.halo,
  }));

  function parseHexColor(str) {
    if (typeof str !== "string" || str.length !== 7 || str.charCodeAt(0) !== 35) {
      return null;
    }
    const r = parseInt(str.slice(1, 3), 16);
    const g = parseInt(str.slice(3, 5), 16);
    const b = parseInt(str.slice(5, 7), 16);
    if (!Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b)) {
      return null;
    }
    if (!/^#[0-9a-fA-F]{6}$/.test(str)) return null;
    return [r / 255.0, g / 255.0, b / 255.0];
  }

  // Convert schema vars (#RRGGBB, palettes) into pre-parsed float arrays matching led_engine.rs.
  function convertEffectVars(schema, rawVars) {
    const out = {};
    if (!schema || typeof schema !== "object") return out;
    const src = rawVars && typeof rawVars === "object" ? rawVars : {};
    for (const [k, field] of Object.entries(schema)) {
      if (!field || typeof field !== "object") continue;
      const raw = Object.prototype.hasOwnProperty.call(src, k) ? src[k] : field.default;
      switch (field.type) {
        case "color": {
          out[k] =
            parseHexColor(raw) ||
            parseHexColor(field.default) ||
            [1.0, 1.0, 1.0];
          break;
        }
        case "palette": {
          let stops = [];
          if (Array.isArray(raw)) {
            for (let i = 0; i < raw.length; i++) {
              const parsed = parseHexColor(raw[i]);
              if (parsed) stops.push(parsed);
            }
          }
          if (stops.length === 0 && Array.isArray(field.default)) {
            for (let i = 0; i < field.default.length; i++) {
              const parsed = parseHexColor(field.default[i]);
              if (parsed) stops.push(parsed);
            }
          }
          out[k] = stops;
          break;
        }
        case "number": {
          const min = Number.isFinite(field.min) ? field.min : 0;
          const max = Number.isFinite(field.max) ? field.max : 1;
          const def = Number.isFinite(field.default) ? field.default : min;
          const n = typeof raw === "number" && Number.isFinite(raw) ? raw : def;
          out[k] = Math.min(max, Math.max(min, n));
          break;
        }
        case "boolean": {
          out[k] = typeof raw === "boolean" ? raw : Boolean(field.default);
          break;
        }
        default:
          break;
      }
    }
    return out;
  }

  const SANDBOX_CSP =
    "default-src 'none'; script-src 'unsafe-inline'; connect-src 'none'; img-src 'none'; style-src 'none';";

  // Self-contained runtime executed ONLY inside an opaque-origin <iframe sandbox="allow-scripts">.
  // Loads effect source via an inline <script> node so strict CSP (without 'unsafe-eval') works
  // and the admin window origin never dynamically executes catalog scripts.
  function createSandboxWorkerSource() {
    return `(function () {
  "use strict";
  const parentWin = window.parent;
  const parentPost = parentWin ? parentWin.postMessage.bind(parentWin) : function () {};

  const TAU = Math.PI * 2;
  const PANEL_LEDS = 84;
  const PANEL_XY = ${JSON.stringify(PANEL_XY)};
  const CX = 7.0;
  const CY = 6.0;
  const HALF = 3.0;
  const RAD = 2.0;
  const PERIMETER = 4.0 * HALF + TAU * RAD;

  function clamp01(v) {
    return v > 0 ? (v < 1 ? v : 1) : 0;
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
    const kk = k > 0 ? k : 0;
    return [
      Math.sqrt((((rgbHex >> 16) & 0xff) / 255.0) * kk),
      Math.sqrt((((rgbHex >> 8) & 0xff) / 255.0) * kk),
      Math.sqrt(((rgbHex & 0xff) / 255.0) * kk),
    ];
  }

  function hash(n) {
    const s = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
    return s - Math.floor(s);
  }

  function hash2(ix, iy) {
    const s = Math.sin(ix * 127.1 + iy * 311.7) * 43758.5453123;
    return s - Math.floor(s);
  }

  function noise2(x, y) {
    const ix = Math.floor(x);
    const iy = Math.floor(y);
    const fx = x - ix;
    const fy = y - iy;
    const u = fx * fx * (3.0 - 2.0 * fx);
    const v = fy * fy * (3.0 - 2.0 * fy);
    const a = hash2(ix, iy);
    const b = hash2(ix + 1, iy);
    const c = hash2(ix, iy + 1);
    const d = hash2(ix + 1, iy + 1);
    return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
  }

  function mix(a, b, k) {
    if (typeof a === "number") return a + (b - a) * k;
    return [
      a[0] + (b[0] - a[0]) * k,
      a[1] + (b[1] - a[1]) * k,
      a[2] + (b[2] - a[2]) * k,
    ];
  }

  function set(out, i, r, g, b) {
    if (i >= 0 && i < 88) {
      const o = i * 3;
      out[o] = r;
      out[o + 1] = g;
      out[o + 2] = b;
    }
  }

  function paletteOut(pal, k, out, idx) {
    const n = pal ? pal.length : 0;
    if (n === 0 || idx < 0 || idx >= 88) return;
    const o = idx * 3;
    if (n === 1) {
      out[o] = pal[0][0];
      out[o + 1] = pal[0][1];
      out[o + 2] = pal[0][2];
      return;
    }
    const u = clamp01(k) * (n - 1);
    const seg = Math.min(n - 2, Math.floor(u));
    const f = u - seg;
    const c0 = pal[seg];
    const c1 = pal[seg + 1];
    out[o] = c0[0] + (c1[0] - c0[0]) * f;
    out[o + 1] = c0[1] + (c1[1] - c0[1]) * f;
    out[o + 2] = c0[2] + (c1[2] - c0[2]) * f;
  }

  function contourPos(dx, dy) {
    if (Math.abs(dx) <= HALF) {
      if (dy < 0) return dx >= 0 ? dx : PERIMETER + dx;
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

  const LEDS = Object.freeze(PANEL_XY.map(function (pt, i) {
    const col = pt[0];
    const row = pt[1];
    const nx = (col - 7.0) / 7.0;
    const ny = (row - 6.0) / 6.0;
    const r = Math.hypot(nx, ny);
    const angle = Math.atan2(ny, nx);
    const dx = col - CX;
    const dy = row - CY;
    const sx = Math.max(Math.abs(dx) - HALF, 0.0);
    const sd = Math.hypot(sx, dy) - RAD;
    const s = contourPos(dx, dy) / PERIMETER;
    const contour = i < PANEL_LEDS ? 1.0 - smoothstep(0.45, 0.95, Math.abs(sd)) : 0.0;
    const halo = i < PANEL_LEDS && sd > 0.6 ? 1.0 - smoothstep(0.75, 2.4, sd) : 0.0;
    return Object.freeze({ i, col, row, nx, ny, r, angle, s, contour, halo, isLogo: i >= PANEL_LEDS });
  }));

  function parseHexColor(str) {
    if (typeof str !== "string" || str.length !== 7 || str.charCodeAt(0) !== 35) return null;
    if (!/^#[0-9a-fA-F]{6}$/.test(str)) return null;
    return [
      parseInt(str.slice(1, 3), 16) / 255.0,
      parseInt(str.slice(3, 5), 16) / 255.0,
      parseInt(str.slice(5, 7), 16) / 255.0,
    ];
  }

  function convertVars(schema, rawVars) {
    const res = {};
    if (!schema || typeof schema !== "object") return res;
    const src = rawVars && typeof rawVars === "object" ? rawVars : {};
    const entries = Object.entries(schema);
    for (let e = 0; e < entries.length; e++) {
      const k = entries[e][0];
      const field = entries[e][1];
      if (!field || typeof field !== "object") continue;
      const raw = Object.prototype.hasOwnProperty.call(src, k) ? src[k] : field.default;
      if (field.type === "color") {
        res[k] = parseHexColor(raw) || parseHexColor(field.default) || [1.0, 1.0, 1.0];
      } else if (field.type === "palette") {
        const stops = [];
        if (Array.isArray(raw)) {
          for (let i = 0; i < raw.length; i++) {
            const p = parseHexColor(raw[i]);
            if (p) stops.push(p);
          }
        }
        if (stops.length === 0 && Array.isArray(field.default)) {
          for (let i = 0; i < field.default.length; i++) {
            const p = parseHexColor(field.default[i]);
            if (p) stops.push(p);
          }
        }
        res[k] = stops;
      } else if (field.type === "number") {
        const min = Number.isFinite(field.min) ? field.min : 0;
        const max = Number.isFinite(field.max) ? field.max : 1;
        const def = Number.isFinite(field.default) ? field.default : min;
        const n = typeof raw === "number" && Number.isFinite(raw) ? raw : def;
        res[k] = Math.min(max, Math.max(min, n));
      } else if (field.type === "boolean") {
        res[k] = typeof raw === "boolean" ? raw : Boolean(field.default);
      }
    }
    return res;
  }

  function formatErr(err) {
    if (err && typeof err === "object" && "message" in err) {
      return (err.name || "Error") + ": " + err.message;
    }
    return String(err);
  }

  function postSafe(payload, transfer) {
    if (transfer) {
      try {
        parentPost(payload, "*", transfer);
        return;
      } catch (_err) {}
    }
    parentPost(payload, "*");
  }

  const out = new Float32Array(264);
  const prev = new Float32Array(264);
  let state = {};
  let frame = 0;
  let activeEffect = null;
  let activeId = null;
  let activeVersion = -1;

  const ctx = {
    t: 0,
    dt: 0,
    frame: 0,
    speed: 1,
    rgb: [1, 1, 1],
    prev: prev,
    set: set,
    mix: mix,
    clamp01: clamp01,
    smoothstep: smoothstep,
    hsv: hsv,
    stock: stock,
    hash: hash,
    noise2: noise2,
    paletteOut: paletteOut,
  };

  function runSetup() {
    prev.fill(0);
    out.fill(0);
    frame = 0;
    state = {};
    if (!activeEffect) return true;
    try {
      state = activeEffect.setup ? (activeEffect.setup(LEDS) ?? {}) : {};
      return true;
    } catch (err) {
      activeEffect = null;
      postSafe({ type: "error", id: activeId, version: activeVersion, error: formatErr(err) });
      return false;
    }
  }

  function loadSource(id, version, source) {
    prev.fill(0);
    out.fill(0);
    state = {};
    frame = 0;
    activeEffect = null;
    activeId = id;
    activeVersion = version;

    if (typeof source !== "string" || !source.trim()) {
      postSafe({ type: "error", id: id, version: version, error: "Effect source is empty" });
      return;
    }

    let loaded;
    let loadErr = null;
    let hasLoadErr = false;
    const onWinError = function (ev) {
      hasLoadErr = true;
      loadErr = (ev && (ev.error || ev.message)) || "SyntaxError";
      if (ev && typeof ev.preventDefault === "function") ev.preventDefault();
    };
    window.__engramEffectLoad = function (v) { loaded = v; };
    window.__engramEffectErr = function (e) { hasLoadErr = true; loadErr = e; };
    window.addEventListener("error", onWinError);

    const scriptEl = document.createElement("script");
    scriptEl.textContent =
      '"use strict";\\ntry {\\n  window.__engramEffectLoad((\\n' +
      source +
      '\\n  ));\\n} catch (e) {\\n  window.__engramEffectErr(e);\\n}';
    try {
      (document.head || document.documentElement).appendChild(scriptEl);
    } catch (err) {
      hasLoadErr = true;
      loadErr = err;
    } finally {
      window.removeEventListener("error", onWinError);
      if (scriptEl.parentNode) scriptEl.parentNode.removeChild(scriptEl);
      delete window.__engramEffectLoad;
      delete window.__engramEffectErr;
    }

    if (hasLoadErr) {
      postSafe({ type: "error", id: id, version: version, error: formatErr(loadErr) });
      return;
    }
    if (!loaded || typeof loaded !== "object" || typeof loaded.render !== "function") {
      postSafe({
        type: "error",
        id: id,
        version: version,
        error: "effect must evaluate to an object with a render(ctx, vars, state, LEDS, out) function",
      });
      return;
    }
    if (loaded.setup !== undefined && typeof loaded.setup !== "function") {
      postSafe({
        type: "error",
        id: id,
        version: version,
        error: "effect.setup must be a function when provided",
      });
      return;
    }

    activeEffect = loaded;
    if (runSetup()) {
      postSafe({ type: "loaded", id: id, version: version });
    }
  }

  function stepFrame(msg) {
    if (!activeEffect || msg.id !== activeId || msg.version !== activeVersion) return;
    const vars =
      msg.vars && typeof msg.vars === "object"
        ? msg.vars
        : activeEffect.schema && typeof activeEffect.schema === "object"
          ? convertVars(activeEffect.schema, msg.rawVars)
          : {};

    ctx.t = Number.isFinite(msg.t) ? msg.t : 0;
    ctx.dt = Number.isFinite(msg.dt) ? msg.dt : 0;
    ctx.frame = frame;
    ctx.speed = Number.isFinite(msg.speed) ? msg.speed : 1;
    const rgb = msg.rgb;
    ctx.rgb[0] = rgb && Number.isFinite(rgb[0]) ? rgb[0] : 1;
    ctx.rgb[1] = rgb && Number.isFinite(rgb[1]) ? rgb[1] : 1;
    ctx.rgb[2] = rgb && Number.isFinite(rgb[2]) ? rgb[2] : 1;

    out.fill(0);
    try {
      activeEffect.render(ctx, vars, state, LEDS, out);
    } catch (err) {
      postSafe({ type: "error", id: activeId, version: activeVersion, error: formatErr(err) });
      return;
    }

    prev.set(out);
    frame = (frame + 1) >>> 0;
    const frameOut = new Float32Array(out);
    postSafe(
      { type: "frame", id: activeId, version: activeVersion, out: frameOut },
      [frameOut.buffer]
    );
  }

  window.addEventListener("message", function (ev) {
    if (ev.source !== parentWin) return;
    const msg = ev.data;
    if (!msg || typeof msg !== "object") return;
    if (msg.type === "load") {
      loadSource(msg.id, msg.version, msg.source);
    } else if (msg.type === "step") {
      stepFrame(msg);
    } else if (msg.type === "reset") {
      if (msg.id === activeId && msg.version === activeVersion) runSetup();
    }
  });

  postSafe({ type: "ready" });
})();`;
  }

  function createSandboxSrcdoc() {
    return (
      '<!doctype html><html><head><meta charset="utf-8">' +
      '<meta http-equiv="Content-Security-Policy" content="' +
      SANDBOX_CSP +
      '"></head><body><script>\n' +
      createSandboxWorkerSource() +
      "\n</" +
      "script></body></html>"
    );
  }

  const catalogEffects = new Map();
  const pendingEffectVars = new Map();
  const activeRenderers = new Set();

  function notifyCatalogChange() {
    for (const inst of activeRenderers) {
      if (typeof inst._onCatalogUpdated === "function") {
        inst._onCatalogUpdated();
      }
    }
  }

  // Stores catalog metadata only; never evaluates untrusted effect JS in the admin window origin.
  function registerCatalogEffects(effects) {
    const list = Array.isArray(effects) ? effects : effects ? [effects] : [];
    for (const item of list) {
      if (!item || typeof item.id !== "string" || !item.id) continue;
      const prev = catalogEffects.get(item.id);
      let source = prev ? prev.source : null;
      let error = prev ? prev.error : null;
      let version = prev ? prev.version : 0;

      if (typeof item.source === "string" && item.source.length > 0) {
        if (!prev || prev.source !== item.source) {
          source = item.source;
          error = null;
          version += 1;
        }
      }

      const schema =
        item.schema && typeof item.schema === "object" && Object.keys(item.schema).length > 0
          ? item.schema
          : prev
            ? prev.schema
            : {};

      const pending = pendingEffectVars.get(item.id);
      let rawVars;
      if (item.vars && typeof item.vars === "object") {
        rawVars = pending ? Object.assign({}, item.vars, pending) : Object.assign({}, item.vars);
      } else if (prev && prev.rawVars) {
        rawVars = pending ? Object.assign({}, prev.rawVars, pending) : prev.rawVars;
      } else {
        rawVars = pending ? Object.assign({}, pending) : {};
      }
      pendingEffectVars.delete(item.id);

      const jsVars = convertEffectVars(schema, rawVars);
      catalogEffects.set(item.id, {
        id: item.id,
        source,
        schema,
        rawVars,
        jsVars,
        error,
        version,
      });
    }
    notifyCatalogChange();
    return {};
  }

  function unregisterCatalogEffect(effectId) {
    if (!effectId) return;
    catalogEffects.delete(effectId);
    pendingEffectVars.delete(effectId);
    notifyCatalogChange();
  }

  function clearCatalogEffects() {
    catalogEffects.clear();
    pendingEffectVars.clear();
    notifyCatalogChange();
  }

  function setActiveEffectVars(effectId, vars) {
    if (!effectId || !vars || typeof vars !== "object") return;
    const entry = catalogEffects.get(effectId);
    if (!entry) {
      pendingEffectVars.set(effectId, Object.assign({}, pendingEffectVars.get(effectId), vars));
      return;
    }
    entry.rawVars = Object.assign({}, entry.rawVars, vars);
    entry.jsVars = convertEffectVars(entry.schema, entry.rawVars);
    notifyCatalogChange();
  }

  function getEffectError(effectId) {
    if (!effectId) return null;
    const entry = catalogEffects.get(effectId);
    return entry ? entry.error || null : null;
  }

  // Isolates active catalog effect execution inside an opaque-origin <iframe sandbox="allow-scripts">
  // with strict CSP (no allow-same-origin, no network). Only the active effect is ever loaded.
  class EffectSandboxClient {
    constructor(opts) {
      this.onFrame = (opts && opts.onFrame) || null;
      this.onError = (opts && opts.onError) || null;
      this.iframe = null;
      this.ready = false;
      this.loaded = false;
      this.inFlight = false;
      this.inFlightSince = 0;
      this.effectId = null;
      this.effectVersion = -1;
      this.pendingSource = null;
      this.pendingStep = null;
      this.latestFrame = new Float32Array(264);
      this.hasFrame = false;
      this.lastError = null;
      this._boundMessage = this._handleMessage.bind(this);
      if (typeof window !== "undefined") {
        window.addEventListener("message", this._boundMessage);
      }
    }

    _teardownIframe() {
      if (this.iframe) {
        if (this.iframe.parentNode) {
          this.iframe.parentNode.removeChild(this.iframe);
        }
        this.iframe = null;
      }
      this.ready = false;
      this.loaded = false;
      this.inFlight = false;
      this.inFlightSince = 0;
    }

    _ensureIframe() {
      if (this.iframe) return this.iframe;
      if (typeof document === "undefined" || !document.body) return null;
      const iframe = document.createElement("iframe");
      iframe.setAttribute("sandbox", "allow-scripts");
      iframe.setAttribute("aria-hidden", "true");
      iframe.tabIndex = -1;
      iframe.style.display = "none";
      iframe.style.width = "0";
      iframe.style.height = "0";
      iframe.style.border = "0";
      iframe.style.position = "fixed";
      iframe.style.pointerEvents = "none";
      iframe.srcdoc = createSandboxSrcdoc();
      document.body.appendChild(iframe);
      this.iframe = iframe;
      return iframe;
    }

    reset() {
      this._teardownIframe();
      this.effectId = null;
      this.effectVersion = -1;
      this.pendingSource = null;
      this.pendingStep = null;
      this.hasFrame = false;
      this.lastError = null;
    }

    destroy() {
      this.reset();
      if (typeof window !== "undefined") {
        window.removeEventListener("message", this._boundMessage);
      }
    }

    _postLoad() {
      if (!this.iframe || !this.iframe.contentWindow || !this.ready || this.pendingSource === null) {
        return;
      }
      this.iframe.contentWindow.postMessage(
        {
          type: "load",
          id: this.effectId,
          version: this.effectVersion,
          source: this.pendingSource,
        },
        "*"
      );
      this.pendingSource = null;
    }

    _postStep(stepMsg) {
      if (!this.iframe || !this.iframe.contentWindow || !this.ready || !this.loaded) {
        return;
      }
      this.inFlight = true;
      this.inFlightSince = typeof performance !== "undefined" ? performance.now() : Date.now();
      this.iframe.contentWindow.postMessage(stepMsg, "*");
    }

    step(entry, t, dt, speed, rgb) {
      if (!entry || typeof entry.source !== "string" || !entry.source.trim()) {
        return null;
      }

      if (this.effectId !== entry.id || this.effectVersion !== entry.version) {
        this._teardownIframe();
        this.effectId = entry.id;
        this.effectVersion = entry.version;
        this.pendingSource = entry.source;
        this.pendingStep = null;
        this.hasFrame = false;
        this.lastError = null;
        this._ensureIframe();
      }

      if (this.lastError) return null;

      const hasSchema = entry.schema && Object.keys(entry.schema).length > 0;
      const stepMsg = {
        type: "step",
        id: entry.id,
        version: entry.version,
        vars: hasSchema ? entry.jsVars : null,
        rawVars: hasSchema ? null : entry.rawVars,
        t,
        dt,
        speed,
        rgb: [
          rgb && Number.isFinite(rgb[0]) ? rgb[0] : 1,
          rgb && Number.isFinite(rgb[1]) ? rgb[1] : 1,
          rgb && Number.isFinite(rgb[2]) ? rgb[2] : 1,
        ],
      };

      if (!this.ready || !this.loaded) {
        this.pendingStep = stepMsg;
      } else if (!this.inFlight) {
        this._postStep(stepMsg);
      } else {
        const now = typeof performance !== "undefined" ? performance.now() : Date.now();
        // shortcut: 1.5s watchdog tears down a hung iframe; upgrade to a dedicated Worker inside the sandbox if tighter CPU budgets are needed
        if (now - this.inFlightSince > 1500) {
          this.lastError = "Effect sandbox timed out";
          entry.error = this.lastError;
          this.hasFrame = false;
          this._teardownIframe();
          if (this.onError) this.onError(this.lastError);
          return null;
        }
      }

      return this.hasFrame ? this.latestFrame : null;
    }

    _handleMessage(event) {
      if (!this.iframe || !this.iframe.contentWindow || event.source !== this.iframe.contentWindow) {
        return;
      }
      const msg = event.data;
      if (!msg || typeof msg !== "object") return;

      if (msg.type === "ready") {
        this.ready = true;
        this._postLoad();
        return;
      }

      if (msg.id !== this.effectId || msg.version !== this.effectVersion) return;

      if (msg.type === "loaded") {
        this.loaded = true;
        if (this.pendingStep) {
          const pending = this.pendingStep;
          this.pendingStep = null;
          this._postStep(pending);
        }
        return;
      }

      if (msg.type === "frame") {
        const raw = msg.out;
        if (!(raw instanceof Float32Array || Array.isArray(raw)) || raw.length !== 264) {
          return;
        }
        for (let i = 0; i < 264; i++) {
          this.latestFrame[i] = safeClamp01(Number(raw[i]));
        }
        this.hasFrame = true;
        this.inFlight = false;
        this.lastError = null;
        const entry = catalogEffects.get(this.effectId);
        if (entry) entry.error = null;
        if (this.onFrame) this.onFrame();
        return;
      }

      if (msg.type === "error") {
        const errText =
          typeof msg.error === "string" && msg.error.trim()
            ? msg.error.slice(0, 512)
            : "Effect sandbox error";
        this.lastError = errText;
        this.hasFrame = false;
        this.inFlight = false;
        const entry = catalogEffects.get(this.effectId);
        if (entry) entry.error = errText;
        if (this.onError) this.onError(errText);
      }
    }
  }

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

  const PANEL_KERNEL = buildPanelKernel(PANEL_BUF_W, PANEL_BUF_H, 1.05);
  // shortcut: assumes Pulsar hardware MAX_SCALE=0.8; pass actual scale in frame metadata if firmware cap becomes configurable
  const PULSAR_MAX_SCALE = 0.8;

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
      this._sandbox = new EffectSandboxClient({
        onFrame: () => {
          this.staticDirty = true;
          if (this.reducedMotion && typeof document !== "undefined" && !document.hidden) {
            this._renderFrame(performance.now(), 0);
          }
        },
      });

      this._boundLoop = this._loop.bind(this);
      this._boundResize = this.resize.bind(this);
      this._boundVis = this._handleVisibility.bind(this);

      activeRenderers.add(this);
      window.addEventListener("resize", this._boundResize, { passive: true });
      document.addEventListener("visibilitychange", this._boundVis);
      this.resize();
    }

    registerCatalogEffects(effects) {
      return registerCatalogEffects(effects);
    }

    unregisterCatalogEffect(effectId) {
      unregisterCatalogEffect(effectId);
    }

    setActiveEffectVars(effectId, vars) {
      setActiveEffectVars(effectId, vars);
    }

    getEffectError(effectId) {
      const targetId = effectId || this.state.effect;
      if (targetId === this.state.effect && this._sandbox.lastError) {
        return this._sandbox.lastError;
      }
      return getEffectError(targetId);
    }

    _onCatalogUpdated() {
      this.staticDirty = true;
      if (this.reducedMotion && typeof document !== "undefined" && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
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
      const prevEffect = this.state.effect;
      Object.assign(this.state, next);
      if (this.state.voice_state !== prevVoice) {
        this.voiceStartTs = performance.now();
        this.lastVoiceState = this.state.voice_state;
      }
      if (this.state.effect !== prevEffect) {
        this.phase = 0;
        this._sandbox.reset();
      }
      this.staticDirty = true;
      if (this.reducedMotion && !document.hidden) {
        this._renderFrame(performance.now(), 0);
      }
    }

    setLiveFrame(bytes264) {
      if (!bytes264 || bytes264.length !== 264) return;
      const invMax = 1.0 / (255.0 * PULSAR_MAX_SCALE);
      for (let i = 0; i < 88; i++) {
        const base = i * 3;
        this.liveTarget[i][0] = Math.sqrt(clamp01(bytes264[base] * invMax));
        this.liveTarget[i][1] = Math.sqrt(clamp01(bytes264[base + 1] * invMax));
        this.liveTarget[i][2] = Math.sqrt(clamp01(bytes264[base + 2] * invMax));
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
      activeRenderers.delete(this);
      this._sandbox.destroy();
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
          const bri = safeClamp01(st.brightness ?? 0.75);
          const fxName = st.effect || "None";
          const catEntry = catalogEffects.get(fxName);
          const dtSec = this.reducedMotion || isOffline ? 0 : dtMs / 1000.0;
          let floats = null;
          if (catEntry && catEntry.source) {
            floats = this._sandbox.step(catEntry, this.phase, dtSec, speed, rgb);
          } else if (this._sandbox.iframe) {
            this._sandbox.reset();
          }
          if (floats) {
            // Brightness invariant: script render() outputs unscaled perceptual [0..1];
            // apply st.brightness once here so ctx.prev stays unscaled and never double-dims.
            for (let i = 0; i < 88; i++) {
              const o = i * 3;
              this.target[i][0] = safeClamp01(floats[o]) * bri;
              this.target[i][1] = safeClamp01(floats[o + 1]) * bri;
              this.target[i][2] = safeClamp01(floats[o + 2]) * bri;
            }
          } else {
            evalPanelEffect(fxName, rgb, bri, this.phase, this.target);
          }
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
          const r = Math.round(clamp01(led[0]) * 255);
          const g = Math.round(clamp01(led[1]) * 255);
          const b = Math.round(clamp01(led[2]) * 255);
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
      // Map perceptual [0..1] panel LEDs directly to sRGB [0..255] (no double-gamma)
      const ledR = this._ledR;
      const ledG = this._ledG;
      const ledB = this._ledB;
      for (let i = 0; i < PANEL_LEDS; i++) {
        const led = this.shown[i];
        ledR[i] = clamp01(led[0]) * 255;
        ledG[i] = clamp01(led[1]) * 255;
        ledB[i] = clamp01(led[2]) * 255;
      }

      // Sparse normalized Gaussian convolution onto 28x22 buffer (0 allocations)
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
        data[di] = r > 255 ? 255 : r < 0 ? 0 : r;
        data[di + 1] = g > 255 ? 255 : g < 0 ? 0 : g;
        data[di + 2] = b > 255 ? 255 : b < 0 ? 0 : b;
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
        const rr = Math.round(clamp01(led[0]) * 255);
        const gg = Math.round(clamp01(led[1]) * 255);
        const bb = Math.round(clamp01(led[2]) * 255);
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
    LEDS,
    RGB_SUPPORTED_EFFECTS,
    FrostedLedRenderer,
    createSandboxWorkerSource,
    createSandboxSrcdoc,
    convertEffectVars,
    registerCatalogEffects,
    unregisterCatalogEffect,
    clearCatalogEffects,
    setActiveEffectVars,
    getEffectError,
  };
})(typeof window !== "undefined" ? window : globalThis);
