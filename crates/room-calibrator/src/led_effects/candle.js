({
  meta: {
    name: "Candle",
    description: "Warm 2D flickering candle flame with gentle draft sway",
  },
  schema: {
    flame_color: { type: "color", label: "Flame Color", default: "#ff7a14" },
    tip_color: { type: "color", label: "Core Tip", default: "#fff0a8" },
    bg_color: { type: "color", label: "Background", default: "#140400" },
    flicker: { type: "number", label: "Flicker", min: 0.0, max: 1.0, step: 0.05, default: 0.55 },
    sway: { type: "number", label: "Sway", min: 0.0, max: 1.0, step: 0.05, default: 0.45 },
  },
  render(ctx, vars, state, LEDS, out) {
    const t = ctx.t;
    const fc = vars.flame_color;
    const tc = vars.tip_color;
    const bg = vars.bg_color;
    const flickAmt = vars.flicker;
    const swayAmt = vars.sway;

    const slowSway = (ctx.noise2(t * 1.4, 2.3) - 0.5) * 0.9 * swayAmt;
    const fastSway = (ctx.noise2(t * 5.2, 7.1) - 0.5) * 0.25 * swayAmt;
    const swayX = slowSway + fastSway;

    const flick =
      1.0 -
      flickAmt * (
        0.28 * (1.0 - ctx.noise2(t * 4.3, 1.1)) +
        0.22 * (1.0 - ctx.noise2(t * 11.7, 5.9))
      );

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      // Vertical progress from bottom (+1) to top (-1): taller flame bends more with sway
      const rise = ctx.clamp01((1.0 - m.ny) * 0.5);
      const dx = m.nx - swayX * (0.25 + rise * 0.95);
      const dy = (m.ny - 0.12) * 0.85;
      const taper = 1.0 + rise * 0.65;
      const dist = Math.hypot(dx * taper, dy);
      const n = (ctx.noise2(m.nx * 2.2 + t * 0.8, m.ny * 2.2 + t * 3.6) - 0.5) * 0.35 * flickAmt;
      const body = ctx.clamp01((1.0 - ctx.smoothstep(0.18, 1.08, dist + n)) * flick);
      const core = ctx.clamp01((1.0 - ctx.smoothstep(0.05, 0.52, dist + n * 0.5)) * flick);

      const fr = fc[0] + (tc[0] - fc[0]) * core;
      const fg = fc[1] + (tc[1] - fc[1]) * core;
      const fb = fc[2] + (tc[2] - fc[2]) * core;
      ctx.set(
        out,
        i,
        bg[0] + (fr - bg[0]) * body,
        bg[1] + (fg - bg[1]) * body,
        bg[2] + (fb - bg[2]) * body
      );
    }
  },
})
