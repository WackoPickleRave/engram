({
  meta: {
    name: "Ripple",
    description: "Concentric radial waves expanding or contracting across the panel",
  },
  schema: {
    inner_color: { type: "color", label: "Inner Color", default: "#ffffff" },
    outer_color: { type: "color", label: "Outer Color", default: "#ffffff" },
    bg_color: { type: "color", label: "Background", default: "#000000" },
    rainbow_cycle: { type: "boolean", label: "Rainbow Cycle", default: true },
    spatial_freq: { type: "number", label: "Spatial Freq", min: 0.4, max: 4.0, step: 0.1, default: 1.6 },
    sharpness: { type: "number", label: "Sharpness", min: 1.0, max: 6.0, step: 0.5, default: 3.0 },
    inward: { type: "boolean", label: "Inward", default: false },
  },
  render(ctx, vars, state, LEDS, out) {
    const TAU = 6.283185307179586;
    const c = ctx.rgb;
    const plain = Math.max(c[0], c[1], c[2]) - Math.min(c[0], c[1], c[2]) < 0.1;
    const ic = vars.inner_color;
    const oc = vars.outer_color;
    const bg = vars.bg_color;
    const colorsDefault =
      ic[0] >= 0.999 && ic[1] >= 0.999 && ic[2] >= 0.999 &&
      oc[0] >= 0.999 && oc[1] >= 0.999 && oc[2] >= 0.999;
    const phase = (ctx.t * 0.55) % 1.0;
    const dir = vars.inward ? 1.0 : -1.0;
    const freq = vars.spatial_freq;
    const sharp = vars.sharpness;
    const baseHue = (ctx.t / 14.0) % 1.0;

    for (let i = 0; i < 88; i++) {
      const m = LEDS[i];
      const k = 0.5 + 0.5 * Math.cos(TAU * (m.r * freq + dir * phase));
      const amp = Math.pow(k, sharp);
      let fr, fg, fb;
      if (colorsDefault) {
        if (!plain) {
          fr = c[0]; fg = c[1]; fb = c[2];
        } else if (vars.rainbow_cycle) {
          const h = ctx.hsv((baseHue + m.r * 0.15) % 1.0, 1.0, 1.0);
          fr = h[0]; fg = h[1]; fb = h[2];
        } else {
          fr = 1.0; fg = 1.0; fb = 1.0;
        }
      } else {
        const blend = ctx.clamp01(m.r * 0.72);
        fr = ic[0] + (oc[0] - ic[0]) * blend;
        fg = ic[1] + (oc[1] - ic[1]) * blend;
        fb = ic[2] + (oc[2] - ic[2]) * blend;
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
