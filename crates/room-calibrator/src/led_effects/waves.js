({
  meta: {
    name: "Waves",
    description: "Directional rolling sine waves across the LED panel",
  },
  schema: {
    crest_color: { type: "color", label: "Crest Color", default: "#1abaff" },
    trough_color: { type: "color", label: "Trough Color", default: "#000000" },
    freq_x: { type: "number", label: "Freq X", min: 0.0, max: 4.0, step: 0.1, default: 1.4 },
    freq_y: { type: "number", label: "Freq Y", min: 0.1, max: 3.0, step: 0.1, default: 0.9 },
    angle_deg: { type: "number", label: "Angle (deg)", min: -180, max: 180, step: 5, default: 0 },
  },
  render(ctx, vars, state, LEDS, out) {
    const TAU = 6.283185307179586;
    const c = ctx.rgb;
    const plain = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) < 0.1;
    const cc = vars.crest_color;
    const tc = vars.trough_color;
    const crestDefault =
      Math.abs(cc[0] - 0.102) + Math.abs(cc[1] - 0.729) + Math.abs(cc[2] - 1.0) < 0.03;
    const troughBlack = tc[0] < 0.004 && tc[1] < 0.004 && tc[2] < 0.004;
    const crest = crestDefault && !plain ? c : cc;
    const tr0 = troughBlack ? crest[0] * 0.12 : tc[0];
    const tr1 = troughBlack ? crest[1] * 0.12 : tc[1];
    const tr2 = troughBlack ? crest[2] * 0.12 : tc[2];

    const rad = vars.angle_deg * 0.017453292519943295;
    const ca = Math.cos(rad);
    const sa = Math.sin(rad);
    const fx = vars.freq_x;
    const fy = vars.freq_y;
    const phase = (ctx.t * 0.35) % 1.0;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const rx = m.nx * ca - m.ny * sa;
      const ry = m.nx * sa + m.ny * ca;
      const k = 0.5 + 0.5 * Math.sin(TAU * (ry * fy - phase) + rx * fx);
      const w = k * k;
      ctx.set(
        out,
        i,
        tr0 + (crest[0] - tr0) * w,
        tr1 + (crest[1] - tr1) * w,
        tr2 + (crest[2] - tr2) * w
      );
    }
  },
})
