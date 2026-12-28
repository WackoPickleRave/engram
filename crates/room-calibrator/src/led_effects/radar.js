({
  meta: {
    name: "Radar",
    description: "Rotating radar beam with trailing fade and central hub",
  },
  schema: {
    beam_color: { type: "color", label: "Beam Color", default: "#ffffff" },
    hub_color: { type: "color", label: "Hub Color", default: "#ffffff" },
    bg_color: { type: "color", label: "Background", default: "#000000" },
    rainbow_cycle: { type: "boolean", label: "Rainbow Cycle", default: true },
    tail_angle: { type: "number", label: "Tail Angle", min: 0.2, max: 6.28, step: 0.05, default: 1.2 },
    decay: { type: "number", label: "Trail Decay", min: 0.2, max: 6.0, step: 0.1, default: 1.8 },
    hub_radius: { type: "number", label: "Hub Radius", min: 0.0, max: 0.6, step: 0.02, default: 0.25 },
  },
  render(ctx, vars, state, LEDS, out) {
    const TAU = 6.283185307179586;
    const c = ctx.rgb;
    const plain = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) < 0.1;
    const bc = vars.beam_color;
    const beamDefault = bc[0] >= 0.999 && bc[1] >= 0.999 && bc[2] >= 0.999;
    const beam = !beamDefault
      ? bc
      : !plain
        ? c
        : vars.rainbow_cycle
          ? ctx.hsv((ctx.t / 8.0) % 1.0, 1.0, 1.0)
          : bc;

    const hc = vars.hub_color;
    const hubDefault = hc[0] >= 0.999 && hc[1] >= 0.999 && hc[2] >= 0.999;
    const hubCol = hubDefault ? beam : hc;
    const bg = vars.bg_color;
    const sweep = ((ctx.t * 0.5) % 1.0) * TAU;
    const tail = vars.tail_angle;
    const decay = vars.decay;
    const hubRad = vars.hub_radius;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const d = (((sweep - m.angle) % TAU) + TAU) % TAU;
      const k = d < tail ? Math.exp(-d * decay) : 0.0;
      const hub = m.r < hubRad ? 0.6 : 0.0;
      const useHub = hub > k;
      const amp = useHub ? hub : k;
      const fg = useHub ? hubCol : beam;
      ctx.set(
        out,
        i,
        bg[0] + (fg[0] - bg[0]) * amp,
        bg[1] + (fg[1] - bg[1]) * amp,
        bg[2] + (fg[2] - bg[2]) * amp
      );
    }
  },
})
