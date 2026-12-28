({
  meta: {
    name: "None",
    description: "Solid color (follows runtime RGB by default)",
  },
  schema: {
    color: { type: "color", label: "Color", default: "#ffffff" },
  },
  render(ctx, vars, state, LEDS, out) {
    const vc = vars.color;
    const isDefault = vc[0] >= 0.999 && vc[1] >= 0.999 && vc[2] >= 0.999;
    const c = isDefault ? ctx.rgb : vc;
    const r = c[0], g = c[1], b = c[2];
    for (let i = 0; i < 88; i++) {
      ctx.set(out, i, r, g, b);
    }
  },
})
