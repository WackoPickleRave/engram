({
  meta: {
    name: "Plasma",
    description: "Interfering sinusoidal color plasma mapped through a custom palette",
  },
  schema: {
    palette: {
      type: "palette",
      label: "Palette",
      default: ["#80ff00", "#00e5ff", "#6600ff", "#ff0088"],
    },
    scale: { type: "number", label: "Scale", min: 0.4, max: 2.5, step: 0.1, default: 1.0 },
    contrast: { type: "number", label: "Contrast", min: 0.5, max: 2.5, step: 0.1, default: 1.0 },
  },
  render(ctx, vars, state, LEDS, out) {
    const TAU = 6.283185307179586;
    const t = ctx.t;
    const t0 = t % TAU;
    const t1 = (t * 0.7) % TAU;
    const t2 = (t * 0.5) % TAU;
    const t3 = (t * 0.6) % TAU;
    const sc = vars.scale;
    const ct = vars.contrast;
    const pal = vars.palette;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const nx = m.nx * sc;
      const ny = m.ny * sc;
      const r = m.r * sc;
      const v =
        Math.sin(nx * 2.6 + t0) +
        Math.sin(ny * 2.2 + t1) +
        Math.sin((nx + ny) * 1.8 + t2) +
        Math.sin(r * 3.0 - t3);
      const k = ctx.clamp01(0.5 + (v * 0.125) * ct);
      ctx.paletteOut(pal, k, out, i);
    }
  },
})
