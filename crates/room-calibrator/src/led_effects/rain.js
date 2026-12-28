({
  meta: {
    name: "Rain",
    description: "Falling raindrop streaks with adjustable trail and tint",
  },
  schema: {
    drop_color: { type: "color", label: "Drop Color", default: "#1a5aff" },
    tip_color: { type: "color", label: "Tip Color", default: "#1a5aff" },
    bg_color: { type: "color", label: "Background", default: "#000000" },
    tail_len: { type: "number", label: "Tail Length", min: 0.1, max: 1.0, step: 0.05, default: 0.45 },
    decay: { type: "number", label: "Decay", min: 1.0, max: 12.0, step: 0.5, default: 5.0 },
    column_seed: { type: "number", label: "Column Seed", min: 0.5, max: 12.0, step: 0.1, default: 3.7 },
  },
  render(ctx, vars, state, LEDS, out) {
    const c = ctx.rgb;
    const plain = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) < 0.1;
    const dc = vars.drop_color;
    const tc = vars.tip_color;
    const bg = vars.bg_color;
    const dropDefault =
      Math.abs(dc[0] - 0.102) + Math.abs(dc[1] - 0.353) + Math.abs(dc[2] - 1.0) < 0.03;
    const tipDefault =
      Math.abs(tc[0] - 0.102) + Math.abs(tc[1] - 0.353) + Math.abs(tc[2] - 1.0) < 0.03;
    const dropCol = dropDefault && !plain ? c : dc;
    const tipCol = tipDefault && !plain ? c : tc;
    const tailLen = vars.tail_len;
    const decay = vars.decay;
    const seed = vars.column_seed;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const phase = Math.abs(Math.sin(m.nx * seed));
      const spd = 0.7 + 0.9 * phase;
      const head = (((ctx.t * spd) % 1.4 + phase) % 1.4) - 0.2;
      const behind = head - m.row / 12.0;
      const k = behind >= 0.0 && behind <= tailLen ? Math.exp(-behind * decay) : 0.0;
      const fg = behind >= 0.0 && behind < 0.06 ? tipCol : dropCol;
      ctx.set(
        out,
        i,
        bg[0] + (fg[0] - bg[0]) * k,
        bg[1] + (fg[1] - bg[1]) * k,
        bg[2] + (fg[2] - bg[2]) * k
      );
    }
  },
})
