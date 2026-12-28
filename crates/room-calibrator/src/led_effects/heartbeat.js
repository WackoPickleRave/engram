({
  meta: {
    name: "Heartbeat",
    description: "Double-beat organic radial pulse",
  },
  schema: {
    core_color: { type: "color", label: "Core Color", default: "#ff1030" },
    halo_color: { type: "color", label: "Halo Color", default: "#ff1030" },
    bg_color: { type: "color", label: "Background", default: "#000000" },
    period: { type: "number", label: "Period (s)", min: 0.4, max: 3.0, step: 0.05, default: 1.2 },
    falloff: { type: "number", label: "Falloff", min: 0.5, max: 6.0, step: 0.1, default: 2.2 },
  },
  render(ctx, vars, state, LEDS, out) {
    const c = ctx.rgb;
    const plain = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) < 0.1;
    const cc = vars.core_color;
    const hc = vars.halo_color;
    const bg = vars.bg_color;
    const coreDefault =
      Math.abs(cc[0] - 1.0) + Math.abs(cc[1] - 0.063) + Math.abs(cc[2] - 0.188) < 0.03;
    const haloDefault =
      Math.abs(hc[0] - 1.0) + Math.abs(hc[1] - 0.063) + Math.abs(hc[2] - 0.188) < 0.03;
    const coreCol = coreDefault
      ? (plain ? ctx.stock(0xff1030, 1.0) : c)
      : cc;
    const haloCol = haloDefault
      ? (plain ? ctx.stock(0xff1030, 1.0) : c)
      : hc;

    const p = (ctx.t % vars.period) / vars.period;
    const d1 = (p - 0.15) / 0.09;
    const d2 = (p - 0.42) / 0.09;
    const pulse = Math.min(1.0, Math.exp(-(d1 * d1)) + 0.7 * Math.exp(-(d2 * d2)));
    const falloff = vars.falloff;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const amp = Math.exp(-m.r * m.r * falloff) * pulse;
      const blend = ctx.clamp01(m.r * 0.85);
      const fr = coreCol[0] + (haloCol[0] - coreCol[0]) * blend;
      const fg = coreCol[1] + (haloCol[1] - coreCol[1]) * blend;
      const fb = coreCol[2] + (haloCol[2] - coreCol[2]) * blend;
      ctx.set(
        out,
        i,
        bg[0] + (fr - bg[0]) * amp,
        bg[1] + (fg - bg[1]) * amp,
        bg[2] + (fb - bg[2]) * amp
      );
    }
  },
})
