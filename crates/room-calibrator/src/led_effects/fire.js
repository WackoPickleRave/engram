({
  meta: {
    name: "Fire",
    description: "Stateful rising flame heat simulation across all LEDs",
  },
  schema: {
    palette: {
      type: "palette",
      label: "Fire Palette",
      default: ["#000000", "#a81200", "#ff6a00", "#fff4b0"],
    },
    cooling: { type: "number", label: "Cooling", min: 0.05, max: 0.8, step: 0.02, default: 0.28 },
    spark_rate: { type: "number", label: "Spark Rate", min: 0.05, max: 1.0, step: 0.05, default: 0.55 },
    include_logo: { type: "boolean", label: "Include Logo", default: true },
  },
  setup(LEDS) {
    // O(N) 15x13 grid lookup so setup finishes well under 1 ms on ARMv7.
    const grid = new Int16Array(15 * 13);
    grid.fill(-1);
    for (let i = 0; i < 84; i++) {
      grid[LEDS[i].row * 15 + LEDS[i].col] = i;
    }

    const below = new Int16Array(84 * 3);
    const counts = new Uint8Array(84);
    const offsets = [
      [1, -1], [1, 1], [1, 0], [2, 0], [1, -2], [1, 2], [2, -1], [2, 1],
    ];
    for (let i = 0; i < 84; i++) {
      const a = LEDS[i];
      let c = 0;
      for (let k = 0; k < offsets.length && c < 3; k++) {
        const nr = a.row + offsets[k][0];
        const nc = a.col + offsets[k][1];
        if (nr >= 0 && nr < 13 && nc >= 0 && nc < 15) {
          const j = grid[nr * 15 + nc];
          if (j >= 0) {
            below[i * 3 + c] = j;
            c++;
          }
        }
      }
      counts[i] = c;
    }

    // Nearest panel LEDs around the 4 center logo LEDs (84..87: [8,7],[6,7],[6,5],[8,5]).
    const logoSrc = new Int16Array(4);
    for (let q = 0; q < 4; q++) {
      const l = LEDS[84 + q];
      let best = 48;
      let bestD = 999;
      for (let nr = Math.max(0, l.row - 2); nr <= Math.min(12, l.row + 2); nr++) {
        for (let nc = Math.max(0, l.col - 2); nc <= Math.min(14, l.col + 2); nc++) {
          const j = grid[nr * 15 + nc];
          if (j >= 0) {
            const dr = nr - l.row;
            const dc = nc - l.col;
            const d = dr * dr + dc * dc;
            if (d < bestD) {
              bestD = d;
              best = j;
            }
          }
        }
      }
      logoSrc[q] = best;
    }

    return {
      heat: new Float32Array(88),
      next: new Float32Array(88),
      below,
      counts,
      logoSrc,
    };
  },
  render(ctx, vars, state, LEDS, out) {
    const heat = state.heat;
    const next = state.next;
    const below = state.below;
    const counts = state.counts;
    const dt = ctx.dt > 0 ? ctx.dt : 0.02;
    const stepScale = Math.min(2.5, dt * 50.0 * Math.max(0.25, ctx.speed));
    const cool = vars.cooling * 0.14 * stepScale;
    const spark = vars.spark_rate;
    const pal = vars.palette;
    const seedBase = ctx.frame * 97.3 + ctx.t * 13.7;

    // 1. Advect heat upward from lower-row neighbors and apply stochastic cooling.
    for (let i = 0; i < 84; i++) {
      const cnt = counts[i];
      let sum = heat[i] * 0.35;
      let w = 0.35;
      const base = i * 3;
      for (let k = 0; k < cnt; k++) {
        sum += heat[below[base + k]];
        w += 1.0;
      }
      const avg = sum / w;
      const rnd = ctx.hash(seedBase + i * 1.91);
      const cooled = avg - cool * (0.4 + 1.2 * rnd);
      next[i] = cooled > 0.0 ? (cooled < 1.0 ? cooled : 1.0) : 0.0;
    }

    // 2. Ignite embers along the bottom two rows (row >= 11).
    for (let i = 0; i < 84; i++) {
      const m = LEDS[i];
      if (m.row >= 11) {
        const r = ctx.hash(seedBase + i * 7.37 + 19.0);
        if (r < spark * 0.55) {
          const boost = 0.55 + 0.45 * ctx.hash(seedBase + i * 11.13 + 3.0);
          next[i] = Math.min(1.0, Math.max(next[i], boost));
        } else if (m.row === 12) {
          next[i] = Math.max(next[i], 0.25 * spark);
        }
      }
      heat[i] = next[i];
    }

    // 3. Center logo LEDs (84..87).
    for (let q = 0; q < 4; q++) {
      heat[84 + q] = vars.include_logo ? heat[state.logoSrc[q]] * 0.9 : 0.0;
    }

    // 4. Map heat -> palette RGB.
    for (let i = 0; i < 88; i++) {
      ctx.paletteOut(pal, heat[i], out, i);
    }
  },
})
