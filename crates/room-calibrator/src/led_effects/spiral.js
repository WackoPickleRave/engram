({
  meta: {
    name: "Spiral",
    description: "Twisting multi-arm spiral vortex",
  },
  schema: {
    primary_color: { type: "color", label: "Primary Color", default: "#ffffff" },
    secondary_color: { type: "color", label: "Secondary Color", default: "#ffffff" },
    bg_color: { type: "color", label: "Background", default: "#000000" },
    rainbow_cycle: { type: "boolean", label: "Rainbow Cycle", default: true },
    arms: { type: "number", label: "Arms", min: 1, max: 6, step: 1, default: 2 },
    twist: { type: "number", label: "Twist", min: -10.0, max: 10.0, step: 0.5, default: 4.0 },
  },
  render(ctx, vars, state, LEDS, out) {
    const TAU = 6.283185307179586;
    const c = ctx.rgb;
    const plain = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) < 0.1;
    const pc = vars.primary_color;
    const sc = vars.secondary_color;
    const bg = vars.bg_color;
    const colorsDefault =
      pc[0] >= 0.999 && pc[1] >= 0.999 && pc[2] >= 0.999 &&
      sc[0] >= 0.999 && sc[1] >= 0.999 && sc[2] >= 0.999;
    const spin = (ctx.t * 3.0) % TAU;
    const arms = vars.arms;
    const twist = vars.twist;
    const baseHue = (ctx.t / 10.0) % 1.0;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const k = 0.5 + 0.5 * Math.cos(m.angle * arms + m.r * twist - spin);
      const amp = k * k;
      let fr, fg, fb;
      if (colorsDefault) {
        if (!plain) {
          fr = c[0]; fg = c[1]; fb = c[2];
        } else if (vars.rainbow_cycle) {
          const h = ctx.hsv((baseHue + m.r * 0.2) % 1.0, 1.0, 1.0);
          fr = h[0]; fg = h[1]; fb = h[2];
        } else {
          fr = 1.0; fg = 1.0; fb = 1.0;
        }
      } else {
        const blend = ctx.clamp01(m.r * 0.72);
        fr = pc[0] + (sc[0] - pc[0]) * blend;
        fg = pc[1] + (sc[1] - pc[1]) * blend;
        fb = pc[2] + (sc[2] - pc[2]) * blend;
      }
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
