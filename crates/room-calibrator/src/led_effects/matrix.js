({
  meta: {
    name: "Matrix",
    description: "Cascading digital rain with glowing leading heads",
  },
  schema: {
    head_color: { type: "color", label: "Head Color", default: "#d8ffe0" },
    trail_color: { type: "color", label: "Trail Color", default: "#00ff30" },
    bg_color: { type: "color", label: "Background", default: "#000000" },
    head_len: { type: "number", label: "Head Length", min: 0.02, max: 0.25, step: 0.01, default: 0.06 },
    tail_len: { type: "number", label: "Tail Length", min: 0.1, max: 1.0, step: 0.05, default: 0.45 },
    decay: { type: "number", label: "Decay", min: 1.0, max: 12.0, step: 0.5, default: 5.0 },
  },
  render(ctx, vars, state, LEDS, out) {
    const hc = vars.head_color;
    const tc = vars.trail_color;
    const bg = vars.bg_color;
    const headLen = vars.head_len;
    const tailLen = vars.tail_len;
    const decay = vars.decay;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const phase = Math.abs(Math.sin(m.nx * 3.7));
      const spd = 0.7 + 0.9 * phase;
      const head = (((ctx.t * spd) % 1.4 + phase) % 1.4) - 0.2;
      const behind = head - m.row / 12.0;
      const k = behind >= 0.0 && behind <= tailLen ? Math.exp(-behind * decay) : 0.0;
      if (k <= 0.0) {
        ctx.set(out, i, bg[0], bg[1], bg[2]);
      } else {
        const isHead = behind < headLen;
        const src = isHead ? hc : tc;
        const gain = isHead ? k : k * 0.85;
        const fr = Math.sqrt(src[0] * gain);
        const fg = Math.sqrt(src[1] * gain);
        const fb = Math.sqrt(src[2] * gain);
        ctx.set(
          out,
          i,
          bg[0] > fr ? bg[0] : fr,
          bg[1] > fg ? bg[1] : fg,
          bg[2] > fb ? bg[2] : fb
        );
      }
    }
  },
})
